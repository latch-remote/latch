//! Decoded NV12/P010 frames (Y and interleaved half-resolution UV planes)
//! and the platform decoders that make them.

#[cfg(windows)]
pub mod mediafoundation;
#[cfg(any(windows, test))]
mod mf_output;
use anyhow::Result;
use latch_proto::control::Codec;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(target_os = "macos", test))]
mod av1;
mod software;
#[cfg(any(target_os = "linux", test))]
mod vaapi;
#[cfg(target_os = "macos")]
mod videotoolbox;
#[cfg(any(windows, test))]
mod worker_deadline;

#[cfg(target_os = "linux")]
pub use vaapi::dmabuf::{render_on_dmabuf, NativeFrame, Plane as DmaBufPlane};

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct NativeFrame {
    pixel_buffer: *const std::ffi::c_void,
}

#[cfg(target_os = "macos")]
unsafe impl Send for NativeFrame {}
#[cfg(target_os = "macos")]
unsafe impl Sync for NativeFrame {}

#[cfg(target_os = "macos")]
impl Drop for NativeFrame {
    fn drop(&mut self) {
        if !self.pixel_buffer.is_null() {
            unsafe {
                videotoolbox::cf_release(self.pixel_buffer);
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Clone for NativeFrame {
    fn clone(&self) -> Self {
        if !self.pixel_buffer.is_null() {
            unsafe {
                videotoolbox::cf_retain(self.pixel_buffer);
            }
        }
        Self {
            pixel_buffer: self.pixel_buffer,
        }
    }
}

#[cfg(target_os = "macos")]
impl NativeFrame {
    pub fn new(pixel_buffer: *const std::ffi::c_void) -> Self {
        Self { pixel_buffer }
    }

    pub fn pixel_buffer(&self) -> *const std::ffi::c_void {
        self.pixel_buffer
    }
}

/// A decoded picture that stays on the GPU: a shareable D3D11 NV12 texture
/// the renderer opens on its own D3D12 device (see
/// [`render_on_d3d12`]). The decoder reuses the texture once every clone
/// of this frame is gone, so a renderer keeps one until the GPU work that
/// reads it has finished.
#[cfg(windows)]
#[derive(Clone, Debug)]
pub struct NativeFrame {
    surface: std::sync::Arc<mediafoundation::SharedSurface>,
    black: bool,
}

#[cfg(windows)]
impl NativeFrame {
    pub fn surface(&self) -> &mediafoundation::SharedSurface {
        &self.surface
    }
}

/// The adapter a Windows renderer draws with, when it can open shared
/// D3D11 textures on D3D12. Decoders created afterwards run on that adapter
/// and hand their pictures over without leaving the GPU; until then (and in
/// the headless tools) they copy each picture to the CPU.
/// `None` stops it again, for decoders already running too.
#[cfg(windows)]
pub fn render_on_d3d12(adapter: Option<windows::Win32::Foundation::LUID>) {
    *mediafoundation::RENDER_ADAPTER.lock() = adapter;
}

/// Decoder output precision. P010 retains Main10 samples; a negotiated
/// ten-bit stream (see [`new_decoder_for_color`]) decodes to it. Choosing
/// it alone does not negotiate HDR or change transfer functions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PixelFormat {
    #[default]
    Nv12,
    P010,
}
impl PixelFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }
}

#[derive(Default)]
pub struct Frame {
    pub color: latch_proto::color::ColorDescription,
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: usize,
    pub uv: Vec<u8>,
    pub uv_stride: usize,
    pub full_range: bool,
    pub format: PixelFormat,
    /// Viewer clock, immediately after decode, before health checks or rendering.
    pub decoded_at: Option<std::time::Instant>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub native: Option<NativeFrame>,
}

/// Drawn frames whose buffers are kept for the decoder to fill again.
const SPARES: usize = 3;

impl Frame {
    /// Fill this frame's buffers from raw planes, keeping the allocations
    /// when they are large enough already. A 3024×1964 frame is nine
    /// megabytes; taking fresh pages for each one at 60 fps costs the
    /// decoder thread milliseconds it does not have.
    /// `y` and `uv` are each a plane and its stride.
    pub fn fill(
        &mut self,
        (width, height): (u32, u32),
        (y, y_stride): (&[u8], usize),
        (uv, uv_stride): (&[u8], usize),
        full_range: bool,
    ) {
        self.width = width;
        self.height = height;
        self.y_stride = y_stride;
        self.uv_stride = uv_stride;
        self.full_range = full_range;
        self.color = Default::default();
        self.format = PixelFormat::Nv12;
        self.y.clear();
        self.y.extend_from_slice(y);
        self.uv.clear();
        self.uv.extend_from_slice(uv);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        {
            self.native = None;
        }
    }

    /// Run a closure with the Y and UV plane byte slices and strides.
    /// If this frame holds a native CVPixelBuffer, locks it read-only for the
    /// duration of the closure. Otherwise uses the CPU vectors.
    pub fn with_planes<R>(&self, f: impl FnOnce(&[u8], usize, &[u8], usize) -> R) -> R {
        #[cfg(target_os = "macos")]
        if let Some(native) = &self.native {
            let pb = native.pixel_buffer();
            if !pb.is_null()
                && unsafe {
                    videotoolbox::cv_pixel_buffer_lock_base_address(
                        pb,
                        videotoolbox::K_CV_LOCK_READ_ONLY,
                    )
                } == 0
            {
                let h = unsafe { videotoolbox::cv_pixel_buffer_get_height_of_plane(pb, 0) };
                let ys = unsafe { videotoolbox::cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0) };
                let uvh = unsafe { videotoolbox::cv_pixel_buffer_get_height_of_plane(pb, 1) };
                let uvs =
                    unsafe { videotoolbox::cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1) };
                let yp = unsafe { videotoolbox::cv_pixel_buffer_get_base_address_of_plane(pb, 0) };
                let uvp = unsafe { videotoolbox::cv_pixel_buffer_get_base_address_of_plane(pb, 1) };
                let res = if !yp.is_null() && !uvp.is_null() {
                    let y_slice = unsafe { std::slice::from_raw_parts(yp, ys * h) };
                    let uv_slice = unsafe { std::slice::from_raw_parts(uvp, uvs * uvh) };
                    f(y_slice, ys, uv_slice, uvs)
                } else {
                    f(&self.y, self.y_stride, &self.uv, self.uv_stride)
                };
                unsafe {
                    videotoolbox::cv_pixel_buffer_unlock_base_address(
                        pb,
                        videotoolbox::K_CV_LOCK_READ_ONLY,
                    )
                };
                return res;
            }
        }
        f(&self.y, self.y_stride, &self.uv, self.uv_stride)
    }

    /// Populates CPU plane vectors from native storage if they are not already populated.
    pub fn ensure_cpu_planes(&mut self) {
        #[cfg(target_os = "macos")]
        if self.y.is_empty() {
            if let Some(native) = &self.native {
                let pb = native.pixel_buffer();
                if !pb.is_null()
                    && unsafe {
                        videotoolbox::cv_pixel_buffer_lock_base_address(
                            pb,
                            videotoolbox::K_CV_LOCK_READ_ONLY,
                        )
                    } == 0
                {
                    let h = unsafe { videotoolbox::cv_pixel_buffer_get_height_of_plane(pb, 0) };
                    let ys =
                        unsafe { videotoolbox::cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0) };
                    let uvh = unsafe { videotoolbox::cv_pixel_buffer_get_height_of_plane(pb, 1) };
                    let uvs =
                        unsafe { videotoolbox::cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1) };
                    let yp =
                        unsafe { videotoolbox::cv_pixel_buffer_get_base_address_of_plane(pb, 0) };
                    let uvp =
                        unsafe { videotoolbox::cv_pixel_buffer_get_base_address_of_plane(pb, 1) };
                    if !yp.is_null() && !uvp.is_null() {
                        self.y.clear();
                        self.y
                            .extend_from_slice(unsafe { std::slice::from_raw_parts(yp, ys * h) });
                        self.uv.clear();
                        self.uv.extend_from_slice(unsafe {
                            std::slice::from_raw_parts(uvp, uvs * uvh)
                        });
                    }
                    unsafe {
                        videotoolbox::cv_pixel_buffer_unlock_base_address(
                            pb,
                            videotoolbox::K_CV_LOCK_READ_ONLY,
                        )
                    };
                }
            }
        }
    }

    /// Check visible NV12 pixels, excluding row padding. A completely black
    /// capture can still be a valid, successfully decoded video stream.
    pub fn is_black(&self) -> bool {
        // A picture on the GPU was sampled by its decoder (see
        // `mediafoundation::Shared`); reading it back here would undo the
        // point of keeping it there.
        #[cfg(windows)]
        if let Some(native) = &self.native {
            return native.black;
        }
        self.with_planes(|y, y_stride, uv, uv_stride| {
            planes_black(
                (y, y_stride),
                (uv, uv_stride),
                (self.width, self.height),
                self.format,
                self.full_range,
            )
        })
    }
}

/// [`Frame::is_black`] over borrowed planes.
pub(crate) fn planes_black(
    (y, y_stride): (&[u8], usize),
    (uv, uv_stride): (&[u8], usize),
    (width, height): (u32, u32),
    format: PixelFormat,
    full_range: bool,
) -> bool {
    let bytes = format.bytes_per_sample();
    let chroma_width = (width as usize).div_ceil(2) * 2 * bytes;
    let width = width as usize * bytes;
    let height = height as usize;
    let chroma_height = height.div_ceil(2);
    if width == 0
        || height == 0
        || y_stride < width
        || uv_stride < chroma_width
        || y.len() < y_stride.saturating_mul(height)
        || uv.len() < uv_stride.saturating_mul(chroma_height)
    {
        return false;
    }
    let black = if full_range { 1 } else { 17 };
    // Whole-row reductions rather than a short-circuiting `all`: the
    // compiler turns a max or min over a row into vector instructions,
    // and the scan still stops at the first row with a visible pixel.
    // A black frame is every row, sixty times a second.
    let max = |row: &[u8]| {
        row.iter()
            .skip(bytes - 1)
            .step_by(bytes)
            .fold(0, |m, &v| m.max(v))
    };
    let min = |row: &[u8]| {
        row.iter()
            .skip(bytes - 1)
            .step_by(bytes)
            .fold(u8::MAX, |m, &v| m.min(v))
    };
    y.chunks(y_stride)
        .take(height)
        .all(|row| max(&row[..width]) <= black)
        && uv.chunks(uv_stride).take(chroma_height).all(|row| {
            let row = &row[..chroma_width];
            min(row) >= 127 && max(row) <= 129
        })
}

/// The newest decoded frame, replaced rather than queued: a renderer that
/// falls behind shows the latest picture instead of catching up on old ones.
/// Frames the renderer has drawn come back through [`FrameSlot::recycle`]
/// and go out again through [`FrameSlot::spare`], so the decoder fills the
/// same few buffers over and over.
#[derive(Default)]
pub struct FrameSlot {
    latest: Mutex<Option<Frame>>,
    seq: AtomicU64,
    spare: Mutex<Vec<Frame>>,
    render_times: Mutex<Option<Vec<std::time::Duration>>>,
}

impl FrameSlot {
    /// Enable bounded decode-to-render timing for the measurement viewer.
    pub fn measure_render(&self) {
        *self.render_times.lock() = Some(Vec::new());
    }

    pub fn render_times(&self) -> Vec<std::time::Duration> {
        self.render_times
            .lock()
            .as_deref()
            .unwrap_or_default()
            .to_vec()
    }

    /// Record CPU render preparation, not GPU completion or physical scanout.
    pub fn rendered(&self, decoded_at: Option<std::time::Instant>) {
        if let Some(at) = decoded_at {
            if let Some(times) = self.render_times.lock().as_mut() {
                if times.len() < 16384 {
                    times.push(at.elapsed());
                }
            }
        }
    }

    pub fn publish(&self, frame: Frame) {
        if let Some(undrawn) = self.latest.lock().replace(frame) {
            self.recycle(undrawn);
        }
        self.seq.fetch_add(1, Ordering::Release);
    }

    pub fn take(&self) -> Option<Frame> {
        self.latest.lock().take()
    }

    /// Increments on every published frame; cheap to poll.
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// A drawn frame's buffers, for the decoder to fill again.
    pub fn recycle(&self, frame: Frame) {
        // A spare is for its CPU buffers; a GPU picture held here would keep
        // the decoder from reusing it.
        #[cfg(any(target_os = "macos", windows))]
        let frame = Frame {
            native: None,
            ..frame
        };
        let mut spare = self.spare.lock();
        if spare.len() < SPARES {
            spare.push(frame);
        }
    }

    /// Buffers that have come back from the renderer, if any.
    pub fn spare(&self) -> Option<Frame> {
        self.spare.lock().pop()
    }

    pub fn clear(&self) {
        *self.latest.lock() = None;
        self.spare.lock().clear();
    }
}

#[cfg(any(windows, test))]
pub type InputPending = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

pub trait Decoder: Send {
    /// A live session can offer a further input while the worker polls for
    /// its first picture. Synchronous callers have no independent queue.
    #[cfg(windows)]
    fn set_input_pending(&mut self, _pending: InputPending) {}

    /// One access unit: Annex B for H.264/HEVC, sized low-overhead OBUs for AV1.
    /// `None` when the decoder needs more data.
    /// `spare` is a drawn frame whose buffers may be filled instead of
    /// allocating new ones.
    fn decode(&mut self, annexb: &[u8], idr: bool, spare: Option<Frame>) -> Result<Option<Frame>>;
    /// Timestamped session interface. Synchronous backends complete the
    /// current input before returning. Buffered backends override this and
    /// return every picture with the identity supplied for its input.
    fn decode_frames(
        &mut self,
        annexb: &[u8],
        idr: bool,
        time: i64,
        spare: Option<Frame>,
    ) -> Result<Vec<(i64, Frame)>> {
        Ok(self
            .decode(annexb, idr, spare)?
            .into_iter()
            .map(|frame| (time, frame))
            .collect())
    }
    /// Changes whenever outstanding inputs are lost to a reset or backend switch.
    fn generation(&self) -> u64 {
        0
    }
    fn name(&self) -> &'static str;
}

/// Test-only strict decoder selection. A native-cell failure cannot fall back.
#[cfg(test)]
pub(crate) fn pair_decoder(native: bool, _width: u32, _height: u32) -> Result<Box<dyn Decoder>> {
    if !native {
        return Ok(Box::new(software::Software::new()));
    }
    #[cfg(target_os = "macos")]
    return Ok(Box::new(videotoolbox::VideoToolbox::new(
        Codec::H264Baseline,
    )?));
    #[cfg(windows)]
    return Ok(Box::new(MediaFoundation(
        mediafoundation::MfDecoder::with_stream(Codec::H264Baseline, _width, _height, 8)?,
    )));
    #[cfg(not(any(target_os = "macos", windows)))]
    anyhow::bail!("no native decoder on this runner OS")
}

/// Startup failures (e.g. unavailable OS extensions) retry less often than
/// transient decode failures. Each host has an independent circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Open,
    Decode,
}
impl FailureKind {
    fn cooldown(self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            Self::Open => 300,
            Self::Decode => 15,
        })
    }
}
struct Failure {
    host: std::net::SocketAddr,
    codec: Codec,
    kind: FailureKind,
    at: std::time::Instant,
}
static FAILED: Mutex<Vec<Failure>> = Mutex::new(Vec::new());

pub fn decoder_failed_for(host: std::net::SocketAddr, codec: Codec, kind: FailureKind) {
    if codec == Codec::H264Baseline {
        return;
    }
    let mut failed = FAILED.lock();
    failed.retain(|f| {
        f.at.elapsed() < f.kind.cooldown()
            && !(f.host == host && f.codec == codec && f.kind == kind)
    });
    failed.push(Failure {
        host,
        codec,
        kind,
        at: std::time::Instant::now(),
    });
}

/// Stream settings can retry immediately, without restarting the app.
pub fn retry_decoders() {
    FAILED.lock().clear();
}

pub fn decoder_available_for(host: std::net::SocketAddr, codec: Codec) -> bool {
    let mut failed = FAILED.lock();
    failed.retain(|f| f.at.elapsed() < f.kind.cooldown());
    !failed.iter().any(|f| f.host == host && f.codec == codec)
}

/// Hardware-probed codecs. Session failures are scoped to the remote host.
pub fn decodable() -> Vec<Codec> {
    probed()
}

fn probed() -> Vec<Codec> {
    #[cfg(target_os = "macos")]
    {
        [
            Codec::Av1,
            Codec::Hevc,
            Codec::H264High,
            Codec::H264Baseline,
        ]
        .into_iter()
        .filter(|&codec| codec == Codec::H264Baseline || videotoolbox::supported(codec))
        .collect()
    }
    #[cfg(windows)]
    {
        static CODECS: std::sync::OnceLock<Vec<Codec>> = std::sync::OnceLock::new();
        CODECS
            .get_or_init(|| {
                let mut codecs = mediafoundation::supported();
                codecs.push(Codec::H264Baseline);
                codecs
            })
            .clone()
    }
    #[cfg(target_os = "linux")]
    {
        vaapi::codecs(&vaapi::capabilities())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        vec![Codec::H264Baseline]
    }
}

/// A decoder for `codec`: the platform's where there is one, else
/// `latch-codec`'s for Constrained Baseline.
pub fn new_decoder(codec: Codec) -> Result<Box<dyn Decoder>> {
    new_decoder_with_format(codec, PixelFormat::Nv12)
}

/// Negotiated dimensions are hints for MFTs that need them before parsing SPS/OBUs.
pub fn new_decoder_for_stream(codec: Codec, width: u32, height: u32) -> Result<Box<dyn Decoder>> {
    new_decoder_for_color(codec, width, height, Default::default())
}

/// A decoder for a negotiated colour description, without dimension hints.
pub fn new_decoder_color(
    codec: Codec,
    color: latch_proto::color::ColorDescription,
) -> Result<Box<dyn Decoder>> {
    new_decoder_for_color(codec, 0, 0, color)
}

/// [`new_decoder_for_stream`] for a negotiated colour description: a
/// ten-bit stream decodes to P010 and keeps its precision.
pub fn new_decoder_for_color(
    codec: Codec,
    width: u32,
    height: u32,
    color: latch_proto::color::ColorDescription,
) -> Result<Box<dyn Decoder>> {
    anyhow::ensure!(
        color.supported() && (color.bit_depth == 8 || codec == Codec::Hevc),
        "unsupported stream colour"
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    anyhow::ensure!(color.bit_depth == 8, "10-bit decoding is unavailable");
    let decoder = platform_decoder_for_stream(codec, width, height, color.bit_depth)?;
    Ok(match Broken::wanted(codec) {
        Some(silent) => Box::new(Broken { decoder, silent }),
        None => decoder,
    })
}

fn platform_decoder_for_stream(
    codec: Codec,
    _width: u32,
    _height: u32,
    depth: u8,
) -> Result<Box<dyn Decoder>> {
    #[cfg(windows)]
    match mediafoundation::MfDecoder::with_stream(codec, _width, _height, depth) {
        Ok(d) if codec == Codec::H264Baseline => {
            Ok(Box::new(Fallback::new(Box::new(MediaFoundation(d)))))
        }
        Ok(d) => Ok(Box::new(MediaFoundation(d))),
        Err(e) if codec == Codec::H264Baseline => {
            tracing::warn!("Media Foundation: {e:#}; decoding in software");
            Ok(Box::new(software::Software::new()))
        }
        Err(e) => Err(e),
    }
    #[cfg(target_os = "linux")]
    return match vaapi::open(codec, _width, _height, depth == 10) {
        Ok(d) if codec == Codec::H264Baseline => Ok(Box::new(Fallback::new(Box::new(d)))),
        Ok(d) => Ok(Box::new(d)),
        Err(e) if codec == Codec::H264Baseline => {
            tracing::info!("VA-API: {e:#}; decoding in software");
            Ok(Box::new(software::Software::new()))
        }
        Err(e) => Err(e),
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    new_decoder_with_format(
        codec,
        if depth == 10 {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        },
    )
}

pub fn new_decoder_with_format(codec: Codec, format: PixelFormat) -> Result<Box<dyn Decoder>> {
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        format == PixelFormat::Nv12 || codec == Codec::Hevc,
        "P010 decoding requires HEVC"
    );
    #[cfg(target_os = "linux")]
    return platform_decoder_for_stream(
        codec,
        0,
        0,
        if format == PixelFormat::P010 { 10 } else { 8 },
    );
    #[cfg(not(target_os = "linux"))]
    new_platform_decoder_with_format(codec, format)
}

#[cfg(not(target_os = "linux"))]
fn new_platform_decoder_with_format(codec: Codec, format: PixelFormat) -> Result<Box<dyn Decoder>> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::ensure!(
        format == PixelFormat::Nv12,
        "P010 output is available on macOS only"
    );
    #[cfg(target_os = "macos")]
    {
        match videotoolbox::VideoToolbox::with_format(codec, format) {
            Ok(d) if codec == Codec::H264Baseline && format == PixelFormat::Nv12 => {
                return Ok(Box::new(Fallback::new(Box::new(d))));
            }
            Ok(d) => return Ok(Box::new(d)),
            Err(e) if codec == Codec::H264Baseline => {
                tracing::warn!("VideoToolbox: {e:#}; decoding in software");
            }
            Err(e) => return Err(e),
        }
    }
    #[cfg(windows)]
    {
        match mediafoundation::MfDecoder::with_codec(codec) {
            Ok(d) if codec == Codec::H264Baseline => {
                return Ok(Box::new(Fallback::new(Box::new(MediaFoundation(d)))))
            }
            Ok(d) => return Ok(Box::new(MediaFoundation(d))),
            Err(e) if codec == Codec::H264Baseline => {
                tracing::warn!("Media Foundation: {e:#}; decoding in software")
            }
            Err(e) => return Err(e),
        }
    }
    match codec {
        Codec::H264Baseline => Ok(Box::new(software::Software::new())),
        other => anyhow::bail!("this machine cannot decode {}", other.name()),
    }
}

/// A platform failure that prevents further use of this decoder. Baseline
/// can switch locally to software, other codecs use session renegotiation.
#[derive(Debug)]
pub struct HardwareFailed(pub String);

impl std::fmt::Display for HardwareFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HardwareFailed {}

/// Whether a codec can take the requested geometry. Unknown dimensions are
/// checked again when the host accepts and when parameter sets arrive.
pub fn decodable_at(codec: Codec, _width: u32, _height: u32) -> bool {
    #[cfg(target_os = "linux")]
    return vaapi::fits(&vaapi::capabilities(), codec, _width, _height);
    #[cfg(not(target_os = "linux"))]
    decodable().contains(&codec)
}

/// Retain display colour support only where a decoder can produce it.
pub fn decoder_color(
    color: latch_proto::color::ColorCapabilities,
    _width: u32,
    _height: u32,
) -> latch_proto::color::ColorCapabilities {
    #[cfg(target_os = "linux")]
    return vaapi::color(&vaapi::capabilities(), color, _width, _height);
    #[cfg(not(target_os = "linux"))]
    color
}

/// Access units a platform decoder may take without giving a picture or
/// while failing before the stream moves to `latch-codec`. A hardware
/// decoder holds a frame or two at most; ten is a decoder that does not
/// work here.
const PROBATION: u32 = 10;

/// A platform decoder for a Constrained Baseline stream, with `latch-codec`
/// behind it: if the platform's decoder gives no picture for its first
/// [`PROBATION`] access units, or fails on them, every access unit from the
/// next keyframe on goes to `latch-codec` instead. Once the platform's
/// decoder has given a picture, stream errors pass through for keyframe
/// recovery. A terminal hardware failure still switches to software.
pub struct Fallback {
    platform: Option<Box<dyn Decoder>>,
    software: Option<software::Software>,
    proven: bool,
    tries: u32,
    next_time: i64,
    generation: u64,
}

impl Fallback {
    pub fn new(platform: Box<dyn Decoder>) -> Self {
        Self {
            platform: Some(platform),
            software: None,
            proven: false,
            tries: 0,
            next_time: 0,
            generation: 0,
        }
    }
}

impl Decoder for Fallback {
    #[cfg(windows)]
    fn set_input_pending(&mut self, pending: InputPending) {
        if let Some(platform) = &mut self.platform {
            platform.set_input_pending(pending);
        }
    }

    fn decode(&mut self, annexb: &[u8], idr: bool, spare: Option<Frame>) -> Result<Option<Frame>> {
        let time = self.next_time;
        self.next_time = self
            .next_time
            .checked_add(166667)
            .ok_or_else(|| anyhow::anyhow!("sample time overflow"))?;
        let mut pictures = self.decode_frames(annexb, idr, time, spare)?;
        anyhow::ensure!(
            pictures.len() <= 1 && pictures.first().is_none_or(|p| p.0 == time),
            "decoder buffered pictures; use timestamped decode_frames"
        );
        Ok(pictures.pop().map(|(_, frame)| frame))
    }
    fn decode_frames(
        &mut self,
        annexb: &[u8],
        idr: bool,
        time: i64,
        mut spare: Option<Frame>,
    ) -> Result<Vec<(i64, Frame)>> {
        if let Some(platform) = self.platform.as_mut() {
            let result = platform.decode_frames(annexb, idr, time, spare.take());
            #[cfg(windows)]
            if result
                .as_ref()
                .is_err_and(|e| e.is::<worker_deadline::ReopenFailed>())
            {
                self.proven = false;
                self.tries = PROBATION - 1;
            }
            #[cfg(any(target_os = "linux", test))]
            if result.as_ref().is_err_and(|e| e.is::<HardwareFailed>()) {
                self.proven = false;
                self.tries = PROBATION - 1;
            }
            if self.proven {
                return result;
            }
            match result {
                Ok(ref pictures) if !pictures.is_empty() => {
                    self.proven = true;
                    return result;
                }
                Ok(_) | Err(_) => {
                    self.tries += 1;
                    if self.tries < PROBATION {
                        return result;
                    }
                    tracing::warn!(
                        "{} gave no picture for {} access units; decoding in software",
                        platform.name(),
                        self.tries
                    );
                    self.generation += platform.generation() + 1;
                    self.platform = None;
                    self.software = Some(software::Software::new());
                    if !idr {
                        // Software needs a keyframe to start from; the
                        // session asks for one when this fails.
                        anyhow::bail!("switching to software decoding; waiting for a keyframe");
                    }
                }
            }
        }
        // Software fills the renderer's spare, once the platform has not
        // taken it on the way here.
        match self.software.as_mut() {
            Some(software) => software.decode_frames(annexb, idr, time, spare),
            None => Ok(Vec::new()),
        }
    }

    fn generation(&self) -> u64 {
        self.generation + self.platform.as_ref().map_or(0, |p| p.generation())
    }
    fn name(&self) -> &'static str {
        match &self.platform {
            Some(platform) => platform.name(),
            None => "Latch H.264 (software)",
        }
    }
}

/// A decoder broken on purpose, to test what a session does when a
/// hardware decoder fails: `LATCH_TEST_BREAK_DECODER` names the codecs
/// (`av1,hevc,h264-high`, or `all` for every one but Baseline), each
/// failing every access unit, or giving no picture with `=silent`
/// (`hevc=silent`).
struct Broken {
    decoder: Box<dyn Decoder>,
    silent: bool,
}

impl Broken {
    /// Whether to break `codec`'s decoder, and whether silently.
    fn wanted(codec: Codec) -> Option<bool> {
        if codec == Codec::H264Baseline {
            return None;
        }
        let spec = std::env::var("LATCH_TEST_BREAK_DECODER").ok()?;
        spec.split(',').find_map(|entry| {
            let (name, mode) = entry.trim().split_once('=').unwrap_or((entry.trim(), ""));
            let named = name == "all"
                || serde_json::from_value::<Codec>(serde_json::Value::String(name.into()))
                    .is_ok_and(|c| c == codec);
            named.then_some(mode == "silent")
        })
    }
}

impl Decoder for Broken {
    fn decode(&mut self, annexb: &[u8], idr: bool, spare: Option<Frame>) -> Result<Option<Frame>> {
        // The real decoder still runs, so the test costs what a failing
        // one would.
        let _ = self.decoder.decode(annexb, idr, spare);
        anyhow::ensure!(self.silent, "broken by LATCH_TEST_BREAK_DECODER");
        Ok(None)
    }

    fn generation(&self) -> u64 {
        self.decoder.generation()
    }
    fn name(&self) -> &'static str {
        self.decoder.name()
    }
}

/// Media Foundation's decoder as a [`Decoder`].
#[cfg(windows)]
struct MediaFoundation(mediafoundation::MfDecoder);

#[cfg(windows)]
impl Decoder for MediaFoundation {
    fn set_input_pending(&mut self, pending: InputPending) {
        self.0.input_pending = Some(pending);
    }

    fn decode(
        &mut self,
        annexb: &[u8],
        _idr: bool,
        _spare: Option<Frame>,
    ) -> Result<Option<Frame>> {
        Ok(self.0.decode(annexb)?.map(Self::picture))
    }
    fn decode_frames(
        &mut self,
        annexb: &[u8],
        _idr: bool,
        time: i64,
        _spare: Option<Frame>,
    ) -> Result<Vec<(i64, Frame)>> {
        Ok(self
            .0
            .decode_frames(annexb, time)?
            .into_iter()
            .map(|(time, picture)| (time, Self::picture(picture)))
            .collect())
    }
    fn generation(&self) -> u64 {
        self.0.generation()
    }
    fn name(&self) -> &'static str {
        self.0.name()
    }
}
#[cfg(windows)]
impl MediaFoundation {
    fn picture(d: mediafoundation::DecodedNv12) -> Frame {
        Frame {
            color: latch_proto::color::ColorDescription {
                bit_depth: d.bit_depth,
                ..Default::default()
            },
            width: d.width,
            height: d.height,
            y: d.y,
            y_stride: d.y_stride,
            uv: d.uv,
            uv_stride: d.uv_stride,
            full_range: false,
            decoded_at: None,
            format: if d.bit_depth == 10 {
                PixelFormat::P010
            } else {
                PixelFormat::Nv12
            },
            native: d
                .shared
                .map(|(surface, black)| NativeFrame { surface, black }),
        }
    }
}

/// Split an Annex B byte stream into NAL units without their start codes.
#[cfg(any(target_os = "macos", test))]
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|&n| n - 3).unwrap_or(data.len());
        // A 4-byte start code leaves a trailing zero on the previous NAL.
        while end > s && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A platform decoder that takes everything and shows nothing.
    struct Silent;

    impl Decoder for Silent {
        fn decode(&mut self, _: &[u8], _: bool, _: Option<Frame>) -> Result<Option<Frame>> {
            Ok(None)
        }

        fn name(&self) -> &'static str {
            "silent"
        }
    }

    #[test]
    fn real_picture_reassembles_byte_exactly_across_576_byte_fragments() {
        use latch_proto::video::{OutFrame, Packetizer, Reassembled, Reassembler};
        use latch_proto::wire::{self, Datagram};
        let capture = include_bytes!("../tests/fixtures/vt-ltr-overflow.h264");
        let pictures = latch_codec::h264::nal::access_units(capture);
        let picture = pictures[0];
        assert!(latch_codec::h264::nal::nal_units(picture)
            .iter()
            .any(|nal| nal[0] & 31 == 5 && nal.len() > 576));
        let mut packetizer = Packetizer::new(7);
        packetizer.set_datagram_size(576);
        let mut packets = Vec::new();
        packetizer
            .packetize(
                &OutFrame {
                    data: picture,
                    keyframe: true,
                    host_delay: 0,
                },
                |packet| packets.push(packet.to_vec()),
            )
            .unwrap();
        assert!(packets.len() > 1);
        assert!(packets.iter().all(|packet| packet.len() <= 576));
        let now = std::time::Instant::now();
        let mut reassembler = Reassembler::new(7);
        // Reordered and duplicated real picture fragments retain every byte.
        for packet in packets.iter().rev() {
            let Datagram::Video { shard, .. } = wire::parse(packet).unwrap() else {
                panic!("video shard");
            };
            reassembler.push(&shard, now);
            reassembler.push(&shard, now);
        }
        let Some(Reassembled::Frame(frame)) = reassembler.poll(now) else {
            panic!("complete picture");
        };
        assert!(frame.keyframe);
        assert_eq!(frame.data, picture);
    }

    #[test]
    fn a_platform_decoder_that_shows_nothing_hands_over_to_software() {
        let mut encoder = latch_codec::h264::Encoder::new(latch_codec::h264::EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 1_000,
            threads: 1,
        })
        .unwrap();
        let mut picture = latch_codec::Yuv420::new(64, 64);
        picture.y.fill(200);
        let mut idr = Vec::new();
        encoder.encode(&picture, true, &mut idr).unwrap();
        let mut decoder = Fallback::new(Box::new(Silent));
        for _ in 1..PROBATION {
            assert!(decoder.decode(&idr, true, None).unwrap().is_none());
            assert_eq!(decoder.name(), "silent");
        }
        let frame = decoder
            .decode(&idr, true, None)
            .unwrap()
            .expect("software's picture");
        assert_eq!((frame.width, frame.height), (64, 64));
        assert!(frame.y[0].abs_diff(200) <= 2);
        assert_eq!(decoder.name(), "Latch H.264 (software)");
        assert_eq!(
            decoder.generation(),
            1,
            "fallback invalidates pending inputs"
        );
        // From then on software fills the renderer's spare buffers.
        let spare = Frame {
            format: PixelFormat::P010,
            color: latch_proto::color::ColorDescription {
                bit_depth: 10,
                ..Default::default()
            },
            y: Vec::with_capacity(64 * 64 * 2),
            uv: Vec::with_capacity(64 * 64),
            ..Default::default()
        };
        let (y_ptr, uv_ptr) = (spare.y.as_ptr(), spare.uv.as_ptr());
        let frame = decoder
            .decode(&idr, true, Some(spare))
            .unwrap()
            .expect("software's picture");
        assert_eq!((frame.y.as_ptr(), frame.uv.as_ptr()), (y_ptr, uv_ptr));
        assert_eq!(frame.format, PixelFormat::Nv12);
        assert_eq!(frame.color.bit_depth, 8);
    }

    #[test]
    fn a_switch_mid_stream_waits_for_a_keyframe() {
        let mut decoder = Fallback::new(Box::new(Silent));
        for _ in 1..PROBATION {
            assert!(decoder
                .decode(&[0, 0, 1, 0x41], false, None)
                .unwrap()
                .is_none());
        }
        assert!(decoder.decode(&[0, 0, 1, 0x41], false, None).is_err());
        assert_eq!(decoder.name(), "Latch H.264 (software)");
        assert_eq!(
            decoder.generation(),
            1,
            "fallback invalidates pending inputs"
        );
    }

    #[test]
    fn a_proven_hardware_decoder_failure_switches_to_software_and_requests_an_idr() {
        struct FailsAfterPicture(bool);
        impl Decoder for FailsAfterPicture {
            fn decode(&mut self, _: &[u8], _: bool, _: Option<Frame>) -> Result<Option<Frame>> {
                if self.0 {
                    return Err(HardwareFailed("device removed".into()).into());
                }
                self.0 = true;
                Ok(Some(Frame::default()))
            }
            fn name(&self) -> &'static str {
                "test hardware"
            }
        }
        let mut decoder = Fallback::new(Box::new(FailsAfterPicture(false)));
        assert!(decoder.decode(&[], true, None).unwrap().is_some());
        let error = decoder
            .decode(&[], false, None)
            .err()
            .expect("keyframe request");
        assert!(error.to_string().contains("waiting for a keyframe"));
        assert_eq!(decoder.name(), "Latch H.264 (software)");
        assert_eq!(
            decoder.generation(),
            1,
            "fallback invalidates pending inputs"
        );
        let (idr, width, height) = vaapi::probe_baseline();
        let frame = decoder.decode(&idr, true, None).unwrap().unwrap();
        assert_eq!((frame.width, frame.height), (width, height));
    }

    #[test]
    // `native` exists only on macOS.
    #[allow(clippy::needless_update)]
    fn black_detection_checks_visible_pixels_and_both_ranges() {
        let mut frame = Frame {
            color: Default::default(),
            width: 2,
            height: 2,
            y: vec![16, 16, 255, 16, 16, 255],
            y_stride: 3,
            uv: vec![128, 128, 255, 255],
            uv_stride: 4,
            full_range: false,
            ..Default::default()
        };
        assert!(frame.is_black(), "padding is not picture data");
        frame.y[4] = 235;
        assert!(!frame.is_black(), "even a small visible detail counts");
        frame.y[4] = 16;
        frame.full_range = true;
        assert!(!frame.is_black());
        frame.y = vec![0, 0, 255, 0, 0, 255];
        assert!(frame.is_black());
        frame.uv[0] = 70;
        assert!(!frame.is_black(), "colored video is not a blank capture");
        frame.uv.clear();
        assert!(
            !frame.is_black(),
            "an invalid frame must not be diagnosed as black"
        );
    }

    #[test]
    fn nal_units_are_split_on_both_start_code_lengths() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS with a 4-byte start code
            0, 0, 1, 0x68, 3, // PPS with a 3-byte start code
            0, 0, 0, 1, 0x65, 4, 5, 6, 0, 0, // slice; trailing zeros belong to nothing
        ];
        let nals = nal_units(&data);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 1, 2]);
        assert_eq!(nals[1], &[0x68, 3]);
        assert_eq!(nals[2], &[0x65, 4, 5, 6]);
        assert!(nal_units(&[1, 2, 3]).is_empty());
    }

    #[test]
    // `native` exists only on macOS.
    #[allow(clippy::needless_update)]
    fn slot_keeps_only_the_newest() {
        let slot = FrameSlot::default();
        let f = |w| Frame {
            color: Default::default(),
            width: w,
            height: 1,
            y: vec![],
            y_stride: 0,
            uv: vec![],
            uv_stride: 0,
            full_range: false,
            ..Default::default()
        };
        slot.publish(f(1));
        slot.publish(f(2));
        assert_eq!(slot.seq(), 2);
        assert_eq!(slot.take().unwrap().width, 2);
        assert!(slot.take().is_none());
        // The frame nobody drew went back for the decoder to fill again.
        assert_eq!(slot.spare().map(|f| f.width), Some(1));
        assert!(slot.spare().is_none());
        for w in 10..20 {
            slot.recycle(f(w));
        }
        let kept: Vec<u32> = std::iter::from_fn(|| slot.spare().map(|f| f.width)).collect();
        assert_eq!(
            kept.len(),
            SPARES,
            "a few spares, not every frame ever drawn"
        );
        slot.recycle(f(1));
        slot.clear();
        assert!(slot.spare().is_none(), "a new session starts with nothing");
    }

    #[test]
    fn fill_reuses_the_buffers_it_is_given() {
        let mut frame = Frame {
            y: Vec::with_capacity(64),
            uv: Vec::with_capacity(32),
            ..Default::default()
        };
        let (y_ptr, uv_ptr) = (frame.y.as_ptr(), frame.uv.as_ptr());
        frame.fill((4, 4), (&[7; 16], 4), (&[128; 8], 4), true);
        assert_eq!(
            (frame.width, frame.height, frame.y_stride, frame.uv_stride),
            (4, 4, 4, 4)
        );
        assert!(frame.full_range);
        assert_eq!(frame.y, [7; 16]);
        assert_eq!(frame.uv, [128; 8]);
        assert_eq!(frame.y.as_ptr(), y_ptr, "no new allocation for the Y plane");
        assert_eq!(
            frame.uv.as_ptr(),
            uv_ptr,
            "no new allocation for the UV plane"
        );
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    #[test]
    fn failures_expire_and_are_host_codec_and_kind_scoped() {
        let a = "127.0.0.1:49121".parse().unwrap();
        let b = "127.0.0.1:49122".parse().unwrap();
        decoder_failed_for(a, Codec::Hevc, FailureKind::Decode);
        assert!(!decoder_available_for(a, Codec::Hevc));
        assert!(decoder_available_for(b, Codec::Hevc));
        assert!(decoder_available_for(a, Codec::Av1));
        {
            let mut failed = FAILED.lock();
            let f = failed.iter_mut().find(|f| f.host == a).unwrap();
            f.at -= std::time::Duration::from_secs(16);
        }
        assert!(decoder_available_for(a, Codec::Hevc));
        decoder_failed_for(a, Codec::Hevc, FailureKind::Open);
        {
            let mut failed = FAILED.lock();
            let f = failed.iter_mut().find(|f| f.host == a).unwrap();
            f.at -= std::time::Duration::from_secs(16);
        }
        assert!(!decoder_available_for(a, Codec::Hevc));
        retry_decoders();
        assert!(decoder_available_for(a, Codec::Hevc));
    }
}
