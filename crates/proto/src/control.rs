//! The session's TCP control messages, after the HTTP upgrade. See
//! `docs/PROTOCOL.md`, "Session start" and "Control messages (TCP)".

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// The `Upgrade` token.
pub const UPGRADE: &str = "latch-stream/1";
/// The route the viewer posts its [`StreamRequest`] to.
pub const PATH: &str = "/v1/stream";
/// Largest control message, type byte included.
pub const MAX_MESSAGE: usize = 65_536;

/// The widest range a [`StreamRequest`] is taken in. These are bounds on
/// what is asked, not limits of Latch: a host still meets each request
/// with what its capture and encoder can do (`latch_core::api::Caps`).
/// Sides are bounded by the largest picture any codec level defines
/// (AV1 level 6.x: 16384 × 8704).
pub const MAX_SIDE: u32 = 16_384;
/// Frames a second: the fastest gaming monitors run at 500 Hz.
pub const MAX_FPS: u32 = 500;
/// Kilobits a second: 1 Gbps, the highest any codec level allows.
pub const MAX_BITRATE_KBPS: u32 = 1_000_000;

/// `width` × `height` at `fps` within an encoder's limits (longest side,
/// largest picture, pixels a second): scaled down in proportion until the
/// picture fits, then the frame rate lowered until the pixel rate does.
/// Sides stay even. A picture is counted as coded, in whole 16-pixel
/// blocks ([`coded_pixels`]), as levels count it (H.264 in macroblocks)
/// and as a media engine runs out of room: an M3 Pro takes 4096 × 2160
/// and fails 3776 × 2352, which is fewer pixels but more blocks. A limit
/// of 0 is none. The host and the viewer both fit with this, so a
/// request a viewer fitted is one the host takes as it is.
pub fn fit(
    (max_side, max_pixels, max_pixel_rate): (u32, u64, u64),
    width: u32,
    height: u32,
    fps: u32,
) -> (u32, u32, u32) {
    let (w0, h0) = (width.max(2), height.max(2));
    let side = if max_side == 0 {
        1.0
    } else {
        f64::from(max_side.max(2)) / f64::from(w0.max(h0))
    };
    let area = if max_pixels == 0 {
        1.0
    } else {
        (max_pixels.max(4) as f64 / (f64::from(w0) * f64::from(h0))).sqrt()
    };
    let mut scale = side.min(area).min(1.0);
    let even = |v: u32, scale: f64| ((f64::from(v) * scale) as u32 / 2 * 2).max(2);
    let (mut w, mut h) = if scale < 1.0 {
        (even(w0, scale), even(h0, scale))
    } else {
        (width, height)
    };
    // Rounding up to blocks can still leave it a few blocks over.
    while max_pixels > 0 && coded_pixels(w, h) > max_pixels && w.max(h) > 16 {
        scale *= 0.998;
        (w, h) = (even(w0, scale), even(h0, scale));
    }
    let fps = if max_pixel_rate == 0 {
        fps
    } else {
        let ceiling = max_pixel_rate / coded_pixels(w, h).max(1);
        fps.min(u32::try_from(ceiling).unwrap_or(u32::MAX)).max(1)
    };
    (w, h, fps)
}

/// A picture's pixels as coded: each side rounded up to a 16-pixel block.
pub fn coded_pixels(width: u32, height: u32) -> u64 {
    u64::from(width.next_multiple_of(16)) * u64::from(height.next_multiple_of(16))
}

/// Longest time a [`Report`] can carry: one minute, in milliseconds.
const MAX_REPORT_MS: f32 = 60_000.0;
/// Longest side of a [`CursorShape`].
pub const MAX_CURSOR_SIDE: u32 = 96;

/// A video codec, as named on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Codec {
    #[serde(rename = "hevc")]
    Hevc,
    #[serde(rename = "av1")]
    Av1,
    #[serde(rename = "h264-high")]
    H264High,
    #[serde(rename = "h264-baseline")]
    H264Baseline,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::Hevc => "HEVC",
            Codec::Av1 => "AV1",
            Codec::H264High | Codec::H264Baseline => "H.264",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamRequest {
    /// Negotiates media policy controls, sized probes and high-rate reassessment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub media_path_policy: bool,
    /// Viewer offers the additional physical key positions (input kind 8).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key_positions: bool,
    /// Total viewer startup budget in seconds. Absent on older viewers (60 s).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub startup_timeout_secs: u32,
    /// Both peers support authenticated, two-lane relay attempts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relay: bool,
    /// Rank colour before codec order; send only to hosts advertising support.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prefer_color: bool,
    #[serde(default)]
    pub color: crate::color::ColorCapabilities,
    pub protocol: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// What the viewer decodes, best first. Unknown names are skipped.
    #[serde(deserialize_with = "known_codecs")]
    pub codecs: Vec<Codec>,
    pub udp_port: u16,
    pub audio: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub cursor: bool,
    /// The viewer sends gamepads (`docs/PROTOCOL.md`, "Gamepads").
    #[serde(default)]
    pub gamepads: bool,
    /// The viewer asks for recovery frames after a loss instead of a
    /// keyframe (`docs/PROTOCOL.md`, "RecoveryRequest").
    #[serde(default)]
    pub reference_invalidation: bool,
    /// Most audio channels the viewer plays (6 for 5.1, 8 for 7.1); absent
    /// or below 3 means stereo, all an older viewer decodes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub audio_channels: u32,
    /// The viewer offers its microphone (datagram kind 13) when the host
    /// answers with an `Accept.mic` format.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mic: bool,
    /// The viewer measures `Probe` trains (datagram kind 16) and reports
    /// their rate in `Report.probe_kbps`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe_trains: bool,
    /// Which of the host's displays to share: the [`HostDisplay::id`] its
    /// status listed. Absent, or naming a display that has gone, the host
    /// shares the one it would anyway; an older host ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

/// One display a host can share, as its status lists it
/// (`streamer.displays`, `docs/PROTOCOL.md`, "Choosing a display").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostDisplay {
    /// What a [`StreamRequest::display`] names it by. Opaque to a viewer:
    /// a CGDirectDisplayID on a Mac, a monitor device path on
    /// Windows, the RandR monitor name (`DP-1`) on Linux.
    pub id: String,
    /// For people: "Built-in display", "DELL U2720Q", "HDMI-1".
    pub name: String,
    /// Where it sits on the host's desktop, and its size, in the pixels
    /// that host captures it in.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The system's main display.
    pub primary: bool,
    /// What a request naming no display shares. None is on a Linux host,
    /// which then shares every monitor of its X screen together.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
}

impl HostDisplay {
    /// The display in `displays` that `id` names, if it is still there.
    pub fn find<'a>(displays: &'a [HostDisplay], id: Option<&str>) -> Option<&'a HostDisplay> {
        let id = id?;
        displays.iter().find(|d| d.id == id)
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn known_codecs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Codec>, D::Error> {
    known(d)
}

/// A list of names, skipping the ones this version does not know.
fn known<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    let names = Vec::<serde_json::Value>::deserialize(d)?;
    Ok(names
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub rate: u32,
    pub channels: u32,
    pub frame_samples: u32,
    pub codec: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Accept {
    /// True only when the viewer offered input kind 8.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key_positions: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub media_path_policy: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relay: bool,
    #[serde(default)]
    pub color: crate::color::ColorDescription,
    pub session: u32,
    /// 32 hex digits.
    pub token: String,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub encoder: String,
    pub audio: Option<AudioFormat>,
    #[serde(default)]
    pub audio_problem: String,
    #[serde(default)]
    pub cursor: bool,
    /// Gamepad slots the host emulates; 0 when it takes none.
    #[serde(default)]
    pub gamepads: u8,
    /// The pad kinds the host emulates as themselves; others become Xbox
    /// pads.
    #[serde(default, deserialize_with = "known")]
    pub gamepad_kinds: Vec<crate::gamepad::PadKind>,
    /// Why the host takes no gamepads, when the viewer offered them.
    #[serde(default)]
    pub gamepad_problem: String,
    /// The host answers `RecoveryRequest`s; only when the viewer asked.
    #[serde(default)]
    pub reference_invalidation: bool,
    /// What the viewer's microphone is to be sent as, when it offered it
    /// and this host has somewhere to play it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<AudioFormat>,
    /// Why the offered microphone is not wanted, when `mic` is null.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mic_problem: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct End {
    pub code: u32,
    pub message: String,
}

pub mod end {
    pub const ENDED: u32 = 0;
    pub const TAKEN_OVER: u32 = 1;
    pub const CAPTURE_FAILED: u32 = 2;
    pub const ENCODER_FAILED: u32 = 3;
    pub const VIEWER_SILENT: u32 = 4;
    pub const HOST_STOPPING: u32 = 5;
    pub const TRANSPORT_FAILED: u32 = 6;
    /// The message a Windows host ends or refuses a stream with while its
    /// desktop is the lock screen or an administrator prompt, which no
    /// signed-in process can capture. The viewer keeps retrying and says
    /// why.
    pub const DESKTOP_UNAVAILABLE: &str = "Windows is locked or showing an administrator prompt, which Latch can't show. Unlock it or answer the prompt at the PC, and the stream comes back.";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    /// "audio", "video", "input" or "network". Unknown kinds are plain-text notices.
    pub kind: String,
    /// Empty clears an earlier notice of this kind.
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub fps: f32,
    pub loss_pct: f32,
    pub decode_ms: f32,
    pub rtt_ms: f32,
    #[serde(default)]
    pub received_kbps: u32,
    #[serde(default)]
    pub frames_lost: u64,
    #[serde(default)]
    pub unrecovered_loss_pct: Option<f32>,
    /// Longest observed run of erased video data shards in this window.
    #[serde(default)]
    pub loss_burst_packets: u8,
    /// Fastest `Probe` train received in this window (wire kbps), 0 if none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub probe_kbps: u32,
    #[serde(default)]
    pub wire_budget_kbps: u32,
    #[serde(default)]
    pub application_limited: bool,
    /// Negotiated media-path policy evidence from the host's rate test.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub udp_damage: bool,
    #[serde(default)]
    pub queue_ms: f32,
    #[serde(default)]
    pub window_ms: u32,
    /// Host-to-viewer telemetry, on the existing Report message type.
    #[serde(default)]
    pub applied_bitrate_kbps: u32,
    #[serde(default)]
    pub requested_bitrate_kbps: u32,
    #[serde(default)]
    pub pacing_queue_ms: f32,
    #[serde(default)]
    pub send_errors: u64,
    #[serde(default)]
    pub send_retries: u64,
    #[serde(default)]
    pub socket_send_bytes: usize,
    #[serde(default)]
    pub socket_receive_bytes: usize,
}

impl Report {
    /// JSON numbers can exceed what the bitrate controller can turn into a
    /// `Duration`. Bound them once, where they enter from the peer.
    fn bounded(mut self) -> Self {
        // An impossible round trip is no measurement, which 0 already means.
        if !(0.0..=MAX_REPORT_MS).contains(&self.rtt_ms) {
            self.rtt_ms = 0.0;
        }
        for ms in [
            &mut self.decode_ms,
            &mut self.queue_ms,
            &mut self.pacing_queue_ms,
        ] {
            *ms = ms.clamp(0.0, MAX_REPORT_MS);
        }
        self.loss_pct = self.loss_pct.clamp(0.0, 100.0);
        self.unrecovered_loss_pct = self.unrecovered_loss_pct.map(|loss| loss.clamp(0.0, 100.0));
        self.fps = self.fps.clamp(0.0, MAX_FPS as f32);
        self
    }
}

/// A pointer shape sent by the host to the viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShape {
    pub serial: u32,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub rgba: String,
}

impl CursorShape {
    /// Creates a shape, downscaling if larger than 96×96.
    pub fn new(serial: u32, width: u32, height: u32, hot_x: u32, hot_y: u32, rgba: &[u8]) -> Self {
        let (w, h, hx, hy, data) = crate::base64::downscale_rgba(width, height, hot_x, hot_y, rgba);
        Self {
            serial,
            width: w,
            height: h,
            hot_x: hx,
            hot_y: hy,
            rgba: crate::base64::encode(&data),
        }
    }

    /// Decodes the straight-RGBA pixel buffer, which holds exactly
    /// `width` × `height` pixels.
    pub fn decode_rgba(&self) -> Result<Vec<u8>, &'static str> {
        let sides = 1..=MAX_CURSOR_SIDE;
        if !sides.contains(&self.width) || !sides.contains(&self.height) {
            return Err("invalid cursor size");
        }
        let rgba = crate::base64::decode(&self.rgba)?;
        if rgba.len() != (self.width * self.height * 4) as usize {
            return Err("invalid cursor length");
        }
        Ok(rgba)
    }
}

/// Host → viewer pointer update. Sent when visibility or shape changes;
/// `shape: None` means the shape has not changed since the last update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    pub visible: bool,
    #[serde(default)]
    pub shape: Option<CursorShape>,
}

/// Viewer → host command to include or omit the cursor from video frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawCursor {
    pub draw: bool,
}

/// The shared relay that 6.x builds used by default. It was shut down in December 2026, and
/// settings files saved by those builds still name it.
pub const RETIRED_RELAY_HOST: &str = "relay.latch.rune.foo";

/// Local policy. A peer cannot supply an endpoint outside this configuration. There is no
/// default relay: recovery stays off until someone names a relay they run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelaySettings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
}
impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 443,
        }
    }
}
impl RelaySettings {
    /// Whether a usable relay is configured. The retired host never is.
    pub fn active(&self) -> bool {
        let host = self.host.trim().trim_end_matches('.');
        self.enabled && !host.is_empty() && !host.eq_ignore_ascii_case(RETIRED_RELAY_HOST)
    }
}

/// Opaque relay-owned DTO, bounded before deserialization and redacted in logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelayPayload(String);
impl RelayPayload {
    pub fn new(payload: String) -> std::io::Result<Self> {
        if payload.len() > 8192 || payload.is_empty() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(Self(payload))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for RelayPayload {
    type Error = std::io::Error;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}
impl From<RelayPayload> for String {
    fn from(value: RelayPayload) -> String {
        value.0
    }
}
impl std::fmt::Debug for RelayPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayControl {
    pub session: u32,
    pub attempt: u64,
    pub action: RelayAction,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayAction {
    Request,
    Offer(RelayPayload),
    Ready,
    Commit,
    Committed,
    /// One second of full-size UDP padding at the candidate wire rate.
    UdpProbe {
        first: u16,
        kbps: u32,
    },
    UdpProbeResult {
        first: u16,
        received: u32,
        span_us: u32,
    },
    /// Sized, high-rate reassessment, only with media_path_policy.
    UdpProbeSized {
        first: u16,
        kbps: u32,
        datagram_size: u16,
    },
    /// The sized-probe receiver is installed before host padding starts.
    UdpProbeReady {
        first: u16,
    },
    /// Cancel an in-progress negotiated probe on loss or relay pressure.
    UdpProbeCancel {
        first: u16,
    },
    /// Withdraw a preparation trigger before an offer is committed.
    Pause,
    Direct,
    DirectReady,
    /// The authority's retry clock can lag the viewer's after a transition.
    RetryAfter {
        millis: u32,
    },
    /// The authority is replacing a finite grant before its budget runs out.
    Renew,
    Abort,
}

/// Negotiated with StreamRequest.media_path_policy and Accept.media_path_policy.
/// Always carried by the original authorized TCP connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathControl {
    pub session: u32,
    pub action: PathAction,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathAction {
    MtuProbe { serial: u16 },
    MtuResult { serial: u16, received: [u8; 4] },
    MtuApplied { datagram_size: u16 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Relay(RelayControl),
    Path(PathControl),
    Accept(Accept),
    End(End),
    Keepalive,
    Notice(Notice),
    Report(Report),
    Cursor(Cursor),
    DrawCursor(DrawCursor),
    /// A type this version does not know; skipped by the reader's caller.
    Unknown(u8),
}

/// Writes one message (`u32 length | u8 type | JSON`).
pub fn write_message(w: &mut impl Write, message: &Message) -> std::io::Result<()> {
    let (kind, payload) = match message {
        Message::Path(v) => (9, serde_json::to_vec(v)),
        Message::Relay(v) => (8, serde_json::to_vec(v)),
        Message::Accept(v) => (1, serde_json::to_vec(v)),
        Message::End(v) => (2, serde_json::to_vec(v)),
        Message::Keepalive => (3, Ok(b"{}".to_vec())),
        Message::Notice(v) => (4, serde_json::to_vec(v)),
        Message::Report(v) => (5, serde_json::to_vec(v)),
        Message::Cursor(v) => (6, serde_json::to_vec(v)),
        Message::DrawCursor(v) => (7, serde_json::to_vec(v)),
        Message::Unknown(t) => (*t, Ok(b"{}".to_vec())),
    };
    let payload = payload.map_err(std::io::Error::other)?;
    if payload.len() + 1 > MAX_MESSAGE {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    w.write_all(&((payload.len() + 1) as u32).to_le_bytes())?;
    w.write_all(&[kind])?;
    w.write_all(&payload)
}

/// A failed TCP write may leave a partial length or body on the wire.
/// Wake the reader and prevent any later message from extending that body.
pub fn write_tcp(stream: &mut std::net::TcpStream, message: &Message) -> std::io::Result<()> {
    write_message(stream, message).inspect_err(|_| {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    })
}

/// Reads one message. A length over [`MAX_MESSAGE`] or a payload that is
/// not the type's JSON is `InvalidData`.
pub fn read_message(r: &mut impl Read) -> std::io::Result<Message> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if !(1..=MAX_MESSAGE).contains(&len) {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    r.read_exact(&mut bytes)?;
    let invalid = |e| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    Ok(match bytes[0] {
        1 => Message::Accept(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        2 => Message::End(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        3 => {
            let _: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&bytes[1..]).map_err(invalid)?;
            Message::Keepalive
        }
        4 => Message::Notice(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        5 => Message::Report(
            serde_json::from_slice::<Report>(&bytes[1..])
                .map_err(invalid)?
                .bounded(),
        ),
        6 => Message::Cursor(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        7 => Message::DrawCursor(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        9 => Message::Path(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        8 => Message::Relay(serde_json::from_slice(&bytes[1..]).map_err(invalid)?),
        t => Message::Unknown(t),
    })
}

/// 16 random bytes as 32 lowercase hex digits, and back.
pub fn token_hex(token: &[u8; 16]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut s = String::with_capacity(32);
    for &b in token {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

pub fn token_from_hex(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0; 16];
    for (i, pair) in s.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        out[i] = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_offers_skip_unknown_names_and_preserve_preference() {
        #[derive(Deserialize)]
        struct Offer {
            #[serde(deserialize_with = "known_codecs")]
            codecs: Vec<Codec>,
        }
        let offer: Offer = serde_json::from_str(
            r#"{"codecs":["future", "av1", "hevc", "h264-high", "h264-baseline"]}"#,
        )
        .unwrap();
        assert_eq!(
            offer.codecs,
            [
                Codec::Av1,
                Codec::Hevc,
                Codec::H264High,
                Codec::H264Baseline
            ]
        );
        assert_eq!(serde_json::to_string(&Codec::Av1).unwrap(), "\"av1\"");
    }

    fn received(kind: u8, json: &str) -> std::io::Result<Message> {
        let mut bytes = ((json.len() + 1) as u32).to_le_bytes().to_vec();
        bytes.push(kind);
        bytes.extend(json.as_bytes());
        read_message(&mut bytes.as_slice())
    }

    #[test]
    fn a_received_report_is_bounded_and_an_ordinary_one_is_unchanged() {
        for (value, loss, ms) in [
            ("3e38", 100.0, MAX_REPORT_MS),
            ("1e300", 100.0, MAX_REPORT_MS),
            ("-3e38", 0.0, 0.0),
        ] {
            let json = format!(
                r#"{{"fps":{value},"loss_pct":{value},"decode_ms":{value},"rtt_ms":{value},
                    "unrecovered_loss_pct":{value},"queue_ms":{value},"pacing_queue_ms":{value}}}"#
            );
            let Message::Report(report) = received(5, &json).unwrap() else {
                panic!("not a report");
            };
            assert_eq!(report.rtt_ms, 0.0, "{value} is no round trip");
            assert_eq!(
                (report.loss_pct, report.unrecovered_loss_pct),
                (loss, Some(loss))
            );
            assert_eq!(
                (report.decode_ms, report.queue_ms, report.pacing_queue_ms),
                (ms, ms, ms)
            );
            assert!((0.0..=MAX_FPS as f32).contains(&report.fps));
        }
        let ordinary = Message::Report(Report {
            fps: 59.9,
            loss_pct: 1.5,
            decode_ms: 4.0,
            rtt_ms: 280.0,
            ..Default::default()
        });
        let mut bytes = Vec::new();
        write_message(&mut bytes, &ordinary).unwrap();
        assert_eq!(read_message(&mut bytes.as_slice()).unwrap(), ordinary);
    }

    #[test]
    fn a_cursor_shape_must_hold_the_pixels_it_names() {
        let shape = CursorShape::new(1, 2, 2, 0, 0, &[255; 16]);
        assert_eq!(shape.decode_rgba().unwrap(), [255; 16]);
        // The last pair's pixel count wraps to zero in 64 bits.
        for (width, height) in [(0, 0), (0, 2), (2, 3), (97, 1), (1 << 31, 1 << 31)] {
            for rgba in [String::new(), shape.rgba.clone()] {
                let bad = CursorShape {
                    width,
                    height,
                    rgba,
                    ..shape.clone()
                };
                assert!(bad.decode_rgba().is_err(), "{width} x {height}");
            }
        }
    }

    #[test]
    fn stream_request_backward_compatible() {
        let json = r#"{
            "protocol": 1,
            "width": 1920,
            "height": 1080,
            "fps": 60,
            "bitrate_kbps": 8000,
            "codecs": ["hevc"],
            "udp_port": 1234,
            "audio": true,
            "name": "old-viewer"
        }"#;
        let req: StreamRequest = serde_json::from_str(json).unwrap();
        assert_eq!(
            req.startup_timeout_secs, 0,
            "older viewers retain their 60-second startup budget"
        );
        let mut current = serde_json::to_value(&req).unwrap();
        current["startup_timeout_secs"] = 180.into();
        assert_eq!(
            serde_json::from_value::<StreamRequest>(current)
                .unwrap()
                .startup_timeout_secs,
            180
        );
        assert_eq!(req.name, "old-viewer");
        assert!(!req.cursor);

        let json_with_cursor = r#"{
            "protocol": 1,
            "width": 1920,
            "height": 1080,
            "fps": 60,
            "bitrate_kbps": 8000,
            "codecs": ["hevc"],
            "udp_port": 1234,
            "audio": true,
            "name": "new-viewer",
            "cursor": true
        }"#;
        let req_new: StreamRequest = serde_json::from_str(json_with_cursor).unwrap();
        assert!(req_new.cursor);
        assert!(!req_new.gamepads);
    }

    #[test]
    fn gamepads_are_negotiated_and_unknown_kinds_skipped() {
        use crate::gamepad::PadKind;
        let json = r#"{
            "session": 42,
            "token": "0123456789abcdef0123456789abcdef",
            "codec": "hevc",
            "width": 1920,
            "height": 1080,
            "fps": 60,
            "bitrate_kbps": 8000,
            "encoder": "nvenc",
            "audio": null,
            "gamepads": 4,
            "gamepad_kinds": ["xbox", "switch", "playstation"]
        }"#;
        let acc: Accept = serde_json::from_str(json).unwrap();
        assert_eq!(acc.gamepads, 4);
        assert_eq!(acc.gamepad_kinds, [PadKind::Xbox, PadKind::PlayStation]);
        // A 5.0 host's Accept: no gamepads.
        let old = json.replace(r#""gamepads": 4,"#, "").replace(
            r#""gamepad_kinds": ["xbox", "switch", "playstation"]"#,
            r#""cursor": false"#,
        );
        let acc: Accept = serde_json::from_str(&old).unwrap();
        assert_eq!((acc.gamepads, acc.gamepad_kinds.len()), (0, 0));
    }

    #[test]
    fn accept_backward_compatible() {
        let json = r#"{
            "session": 42,
            "token": "0123456789abcdef0123456789abcdef",
            "codec": "hevc",
            "width": 1920,
            "height": 1080,
            "fps": 60,
            "bitrate_kbps": 8000,
            "encoder": "nvenc",
            "audio": null
        }"#;
        let acc: Accept = serde_json::from_str(json).unwrap();
        assert!(!acc.cursor);

        let json_with_cursor = r#"{
            "session": 42,
            "token": "0123456789abcdef0123456789abcdef",
            "codec": "hevc",
            "width": 1920,
            "height": 1080,
            "fps": 60,
            "bitrate_kbps": 8000,
            "encoder": "nvenc",
            "audio": null,
            "cursor": true
        }"#;
        let acc_new: Accept = serde_json::from_str(json_with_cursor).unwrap();
        assert!(acc_new.cursor);
    }

    #[test]
    fn cursor_messages_wire_roundtrip() {
        let shape = CursorShape::new(101, 2, 2, 0, 0, &[255; 16]);
        let msg = Message::Cursor(Cursor {
            visible: true,
            shape: Some(shape),
        });

        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();

        let mut read_slice = &buf[..];
        let decoded = read_message(&mut read_slice).unwrap();
        assert_eq!(msg, decoded);

        let msg_noshape = Message::Cursor(Cursor {
            visible: false,
            shape: None,
        });
        let mut buf2 = Vec::new();
        write_message(&mut buf2, &msg_noshape).unwrap();
        let mut read_slice2 = &buf2[..];
        let decoded2 = read_message(&mut read_slice2).unwrap();
        assert_eq!(msg_noshape, decoded2);
    }

    #[test]
    fn draw_cursor_message_wire_roundtrip() {
        let msg = Message::DrawCursor(DrawCursor { draw: false });
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let mut read_slice = &buf[..];
        let decoded = read_message(&mut read_slice).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn cursor_uses_main_wire_format_and_ignores_unrecognized_position_fields() {
        let cursor: Cursor =
            serde_json::from_str(r#"{"visible":true,"shape":null,"position":[-10,20]}"#).unwrap();
        assert!(cursor.visible && cursor.shape.is_none());
        assert_eq!(
            serde_json::to_string(&cursor).unwrap(),
            r#"{"visible":true,"shape":null}"#
        );
    }

    #[test]
    fn cursor_max_shape_fits_max_message() {
        let raw_pixels = vec![255u8; 96 * 96 * 4];
        let shape = CursorShape::new(1, 96, 96, 10, 10, &raw_pixels);
        let msg = Message::Cursor(Cursor {
            visible: true,
            shape: Some(shape),
        });
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        assert!(buf.len() <= MAX_MESSAGE + 4);
    }

    #[test]
    fn cursor_json_format_matches_spec() {
        let shape = CursorShape::new(1, 1, 1, 0, 0, &[1, 2, 3, 4]);
        let cursor = Cursor {
            visible: true,
            shape: Some(shape),
        };
        let s = serde_json::to_string(&cursor).unwrap();
        assert!(s.contains("\"visible\":true"));
        assert!(s.contains("\"shape\":{"));
        assert!(s.contains("\"serial\":1"));

        let cursor_null = Cursor {
            visible: false,
            shape: None,
        };
        let s_null = serde_json::to_string(&cursor_null).unwrap();
        assert_eq!(s_null, r#"{"visible":false,"shape":null}"#);
    }

    #[test]
    fn unknown_message_type_ignored() {
        let mut buf = Vec::new();
        let unknown = Message::Unknown(99);
        write_message(&mut buf, &unknown).unwrap();

        let mut read_slice = &buf[..];
        let decoded = read_message(&mut read_slice).unwrap();
        assert_eq!(decoded, Message::Unknown(99));
    }
}
