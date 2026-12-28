//! One stream from a Latch host (`docs/PROTOCOL.md`): asks the host's
//! control port for a session, then receives video and audio over UDP,
//! decodes them, and sends input. Each session owns its sockets and
//! threads; nothing is global, so a session can start while the last one
//! is still letting go.
//!
//! Threads: the session's own thread runs the TCP control messages and
//! the timers that end a dead session; a receive thread takes every
//! datagram, puts frames together, plays audio and resends input; a decode
//! thread decodes frames in order and publishes the newest to the renderer.

use crate::audio::Player;
use crate::path::{
    Carrier, MediaPath, MediaPathState, MtuProbe, PathActivity, PathNotices, PathReason, Policy,
    RelayFailure, UdpPath,
};
use crate::video::{self, Decoder, FrameSlot};
#[cfg(test)]
use latch_proto::audio::AudioOut;
use latch_proto::audio::AudioReceiver;
use latch_proto::control::{self, Accept, Codec, Message, Report, StreamRequest};
use latch_proto::gamepad::{Feedback, LatestReceiver, PadKind, PadSender, PadState};
use latch_proto::input::{Event as InputEvent, InputSender};
use latch_proto::rtt::RttEstimator;
use latch_proto::video::{
    InFrame, KeyframeRequests, Reassembled, Reassembler, ReassemblyStats, Recovery,
};
use latch_proto::wire::{self, Datagram};
use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeMap, VecDeque};
#[cfg(test)]
use std::io::Write;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "../../../tests/pairs/replay.rs"]
mod pair_interop;

/// Builds the configured relay with standard certificate validation. None without one.
pub fn relay_config(settings: &control::RelaySettings) -> Option<latch_relay::ClientConfig> {
    if !settings.active() {
        return None;
    }
    latch_relay::Endpoint::new(settings.host.clone(), settings.port)
        .and_then(latch_relay::ClientConfig::production)
        .map(|mut config| {
            let host = settings.host.clone();
            let connected_host = host.clone();
            config.set_proxy_discovery_policy(
                move || crate::network::relay_proxy_selection(&host),
                move |proxy| crate::network::proxy_connected(&connected_host, proxy),
            );
            config
        })
        .map_err(|error| tracing::warn!(kind = ?error.kind(), "relay unavailable"))
        .ok()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RelayOffer {
    session: u32,
    attempt: u64,
    endpoint: latch_relay::Endpoint,
    viewer: latch_relay::Attachment,
    keys: latch_relay::SessionKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayPhase {
    Idle,
    Preparing,
    Prepared,
    Offered,
    CommitSent,
    Active,
}
struct PreparedRelay {
    grant_deadline: Instant,
    grant_bytes: u64,
    transport: Arc<latch_relay::Transport>,
    offer: control::RelayPayload,
}
const UDP_REASSESS_DWELL: Duration = Duration::from_secs(5);
const UDP_REASSESS_MAX_BACKOFF: Duration = Duration::from_secs(60);
const UDP_PROBE_SETTLE: Duration = Duration::from_millis(100);
const UDP_PROBE_REPORT: Duration = Duration::from_secs(2);
const UDP_POLICY_PROBE: Duration = Duration::from_millis(600);
const UDP_POLICY_PROBE_INTERVAL: Duration = Duration::from_secs(30);

struct UdpProbe {
    first: u16,
    kbps: u32,
    datagram_size: usize,
    started: Instant,
    ready: bool,
    sent: u32,
    seen: Vec<u16>,
    first_received: Option<Instant>,
    last_received: Option<Instant>,
    paced_at: Instant,
    credit: f64,
    policy: bool,
    relay_ack: Duration,
    relay_kbps: u32,
}
impl UdpProbe {
    fn new(first: u16, kbps: u32) -> Self {
        Self::sized(first, kbps, latch_proto::MAX_DATAGRAM)
    }
    fn sized(first: u16, kbps: u32, datagram_size: usize) -> Self {
        Self {
            datagram_size,
            first,
            kbps,
            started: Instant::now(),
            ready: true,
            sent: 0,
            seen: vec![0; (kbps as usize * 1000 / 8 / (datagram_size + 80) / 16).max(1)],
            first_received: None,
            last_received: None,
            paced_at: Instant::now(),
            credit: 0.0,
            policy: false,
            relay_ack: Duration::ZERO,
            relay_kbps: 0,
        }
    }
    fn packets(&self) -> u32 {
        self.seen.len() as u32 * 16
    }
    fn healthy(&self, received: u32, span_us: u32) -> bool {
        // Count every missing position, including lost tails. Duplicates never
        // count, and a short burst or a backed-up queue cannot prove capacity.
        self.sent == self.packets()
            && received <= self.packets()
            && received * 1000 >= self.packets() * 995
            && if self.policy {
                (450_000..=1_000_000).contains(&span_us)
            } else {
                (800_000..=1_200_000).contains(&span_us)
            }
            && u64::from(received) * (self.datagram_size + 80) as u64 * 8 * 1000
                >= u64::from(if self.policy {
                    self.relay_kbps
                } else {
                    self.kbps
                }) * u64::from(span_us)
                    * 90
                    / 100
    }

    fn policy(first: u16, kbps: u32, datagram_size: usize) -> Self {
        let mut probe = Self::sized(first, kbps, datagram_size);
        // 200 ms linear ramp from 25% to 100%, then 400 ms at full rate.
        probe.seen.resize(
            (kbps as usize * 525 / 8 / (datagram_size + 80) / 16).max(1),
            0,
        );
        probe.policy = true;
        probe
    }

    fn send_until(&mut self, now: Instant) -> u32 {
        let elapsed = now.saturating_duration_since(self.started + UDP_PROBE_SETTLE);
        if self.policy {
            let step = now
                .saturating_duration_since(self.paced_at)
                .min(Duration::from_millis(40));
            self.paced_at = now;
            if self.rate(now) == 0 {
                return self.sent;
            }
            // Integrate the ramp across the actual turn. Retain at most 40 ms
            // after a stall, so coarse clocks work without a stale packet dump.
            let area = |seconds: f64| {
                let ramp = seconds.min(0.2);
                0.25 * ramp + 1.875 * ramp * ramp + (seconds - 0.2).max(0.0)
            };
            self.credit += (area(elapsed.as_secs_f64())
                - area(elapsed.saturating_sub(step).as_secs_f64()))
                * f64::from(self.kbps)
                * 1000.0
                / 8.0;
            let packets = (self.credit / (self.datagram_size + 80) as f64) as u32;
            self.credit -= f64::from(packets) * (self.datagram_size + 80) as f64;
            (self.sent + packets).min(self.packets())
        } else {
            if elapsed > Duration::from_millis(1250) {
                return self.sent;
            }
            let due = (elapsed.as_secs_f64() * f64::from(self.kbps) * 1000.0
                / 8.0
                / (self.datagram_size + 80) as f64) as u32;
            due.min(self.packets()).min(self.sent + 2048)
        }
    }

    fn rate(&self, now: Instant) -> u32 {
        let elapsed = now.saturating_duration_since(self.started + UDP_PROBE_SETTLE);
        if now < self.started + UDP_PROBE_SETTLE
            || elapsed >= UDP_POLICY_PROBE + Duration::from_millis(250)
        {
            return 0;
        }
        (f64::from(self.kbps) * (0.25 + elapsed.as_secs_f64() / 0.2 * 0.75).min(1.0)) as u32
    }
}

struct RelayAttempt {
    path: MediaPathState,
    udp_path: UdpPath,
    reason: PathReason,
    close_reason: RelayFailure,
    paused: bool,
    cached_offer: Option<control::RelayPayload>,
    cancels: u32,
    last_ack: Instant,
    ack_rtt: Duration,
    ack_base: Duration,
    ack_sample: Option<Duration>,
    frame_pending: Option<Instant>,
    frame_send_time: Duration,
    send_kbps: u32,
    video_backpressure: Option<Instant>,
    priority_since: Instant,
    priority_bytes: u64,
    priority_kbps: Option<u32>,
    relay_delivery: VecDeque<(Instant, u32)>,
    grant_starts: VecDeque<Instant>,
    return_kbps: Option<u32>,
    switchbacks: VecDeque<Instant>,
    number: u64,
    phase: RelayPhase,
    transport: Option<Arc<latch_relay::Transport>>,
    ready: bool,
    peer_ready: bool,
    started: Instant,
    retry_at: Instant,
    failures: u32,
    next_probe: Instant,
    probe_delay: Duration,
    probe_serial: u16,
    udp_probe: Option<UdpProbe>,
    returning_direct: bool,
    grant_deadline: Option<Instant>,
    grant_bytes: u64,
    traffic_bytes: u64,
    media_delivered: bool,
    failure: Option<latch_relay::Failure>,
    connection_info: Option<latch_relay::ConnectionInfo>,
    cancel: latch_relay::Cancel,
    preparing: Option<(
        mpsc::Receiver<std::io::Result<PreparedRelay>>,
        std::thread::JoinHandle<()>,
    )>,
}

/// Session-scoped routing shared by the host and viewer. Exactly one receive loop
/// calls `poll`. Negotiation always uses the original authorized TCP connection.
pub struct RelayRoute {
    session: u32,
    policy_enabled: AtomicBool,
    datagram_size: AtomicU32,
    role: latch_relay::Role,
    config: Option<latch_relay::ClientConfig>,
    state: Mutex<RelayAttempt>,
    diagnosis: Mutex<Option<(Instant, latch_core::netenv::NetworkDiagnosis)>>,
    active: AtomicBool,
    failed: AtomicBool,
    fatal: AtomicBool,
    revision: AtomicU64,
}
impl RelayRoute {
    pub fn new(
        session: u32,
        role: latch_relay::Role,
        config: Option<latch_relay::ClientConfig>,
    ) -> Self {
        let now = Instant::now();
        Self {
            session,
            policy_enabled: AtomicBool::new(false),
            datagram_size: AtomicU32::new(latch_proto::MAX_DATAGRAM as u32),
            role,
            config,
            state: Mutex::new(RelayAttempt {
                path: MediaPathState::default(),
                udp_path: UdpPath::Unknown,
                reason: PathReason::UdpStalled,
                close_reason: RelayFailure::Closed,
                paused: false,
                cached_offer: None,
                cancels: 0,
                last_ack: now,
                ack_rtt: Duration::ZERO,
                ack_base: Duration::MAX,
                ack_sample: None,
                frame_pending: None,
                frame_send_time: Duration::ZERO,
                send_kbps: 8000,
                video_backpressure: None,
                priority_since: now,
                priority_bytes: 0,
                priority_kbps: None,
                relay_delivery: VecDeque::new(),
                grant_starts: VecDeque::new(),
                return_kbps: None,
                switchbacks: VecDeque::new(),
                number: 0,
                phase: RelayPhase::Idle,
                transport: None,
                ready: false,
                peer_ready: false,
                started: now,
                retry_at: now,
                failures: 0,
                next_probe: now + Duration::from_secs(60),
                probe_delay: Duration::from_secs(60),
                probe_serial: 0,
                udp_probe: None,
                returning_direct: false,
                grant_deadline: None,
                grant_bytes: 0,
                traffic_bytes: 0,
                media_delivered: false,
                failure: None,
                connection_info: None,
                cancel: latch_relay::Cancel::new(),
                preparing: None,
            }),
            diagnosis: Mutex::new(None),
            active: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            fatal: AtomicBool::new(false),
            revision: AtomicU64::new(0),
        }
    }
    pub fn enable_policy(&self, enabled: bool) {
        self.policy_enabled.store(enabled, Ordering::Release);
        if enabled {
            let mut state = self.state.lock();
            state.next_probe = Instant::now() + UDP_REASSESS_DWELL;
            state.probe_delay = UDP_POLICY_PROBE_INTERVAL;
        }
    }
    pub fn policy_enabled(&self) -> bool {
        self.policy_enabled.load(Ordering::Acquire)
    }
    pub fn datagram_size(&self) -> usize {
        self.datagram_size.load(Ordering::Acquire) as usize
    }
    pub fn audio_datagram_size(&self) -> usize {
        if self.active() {
            1000
        } else {
            self.datagram_size().min(1000)
        }
    }

    pub fn set_datagram_size(&self, bytes: usize) {
        let bytes = bytes.clamp(576, latch_proto::MAX_DATAGRAM);
        let old = self.datagram_size.swap(bytes as u32, Ordering::AcqRel);
        if old as usize != bytes {
            let mut state = self.state.lock();
            if state.phase != RelayPhase::Active {
                state.path.reason = PathReason::DatagramSize {
                    bytes: bytes as u16,
                };
                state.path.since = Instant::now();
            }
        }
    }
    pub fn path_state(&self) -> MediaPathState {
        self.path_state_for(&self.state.lock())
    }
    fn path_state_for(&self, state: &RelayAttempt) -> MediaPathState {
        let mut path = state.path.clone();
        if self.policy_enabled() {
            path.udp_probe_kbps = state.udp_probe.as_ref().map(|probe| probe.kbps);
            path.activity = if state.udp_probe.is_some() {
                Some(PathActivity::TestingUdp)
            } else if !state.paused
                && state.phase != RelayPhase::Idle
                && state.phase != RelayPhase::Active
            {
                Some(PathActivity::PreparingRelay)
            } else {
                None
            };
        }
        path
    }
    fn display_path_state(&self) -> MediaPathState {
        let status = self.network_status();
        let state = self.state.lock();
        let mut path = self.path_state_for(&state);
        if state.phase == RelayPhase::Idle || state.paused {
            return path;
        }
        if status.needs_sign_in {
            path.reason = PathReason::CaptivePortal;
        } else if state.connection_info.is_none() {
            match &state.failure {
                Some(latch_relay::Failure::TlsInterception { .. }) => {
                    path.reason = PathReason::TlsInterception;
                }
                Some(latch_relay::Failure::ProxyAuthenticationRequired) => {
                    path.reason = PathReason::ProxyAuth;
                }
                Some(latch_relay::Failure::ProxyRefused { .. }) => {
                    path.reason = PathReason::ProxyRequired;
                }
                _ => {}
            }
        }
        path
    }
    pub fn set_udp_path(&self, kind: UdpPath) {
        let mut state = self.state.lock();
        state.udp_path = kind;
        if matches!(state.path.path, MediaPath::TailscaleUdp(_))
            && state.path.path != MediaPath::TailscaleUdp(kind)
        {
            state.path.path = MediaPath::TailscaleUdp(kind);
            state.path.since = Instant::now();
        }
    }
    fn request_reason(&self, reason: PathReason) {
        let mut state = self.state.lock();
        if state.phase == RelayPhase::Idle {
            state.reason = reason;
        }
    }
    pub(crate) fn fail(&self) {
        self.fatal.store(true, Ordering::Release);
    }
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub fn pending(&self) -> bool {
        self.state.lock().phase != RelayPhase::Idle
    }
    pub fn failure(&self) -> Option<latch_relay::Failure> {
        self.state.lock().failure.clone()
    }
    pub fn connection_info(&self) -> Option<latch_relay::ConnectionInfo> {
        self.state.lock().connection_info.clone()
    }
    #[cfg(test)]
    fn retry_after_network_change(&self) {
        self.retry_after_network_change_at(Instant::now());
    }

    fn retry_after_network_change_at(&self, now: Instant) {
        let mut state = self.state.lock();
        state.failures = 0;
        state.retry_at = now;
        state.failure = None;
    }
    pub fn network_status(&self) -> crate::network::NetworkStatus {
        let diagnosis = self
            .config
            .as_ref()
            .map(|config| {
                let mut cached = self.diagnosis.lock();
                if cached
                    .as_ref()
                    .is_none_or(|(checked, _)| checked.elapsed() >= Duration::from_millis(250))
                {
                    *cached = Some((
                        Instant::now(),
                        crate::network::diagnosis(config.endpoint.host()),
                    ));
                }
                cached.as_ref().unwrap().1.clone()
            })
            .unwrap_or_default();
        let state = self.state.lock();
        crate::network::status(
            &diagnosis,
            state.failure.as_ref(),
            state.connection_info.as_ref(),
        )
    }
    pub fn number(&self) -> u64 {
        self.state.lock().number
    }
    fn message(&self, attempt: u64, action: control::RelayAction) -> Message {
        Message::Relay(control::RelayControl {
            session: self.session,
            attempt,
            action,
        })
    }
    fn activate(&self, state: &mut RelayAttempt) {
        tracing::info!(role = ?self.role, attempt = state.number, "using Latch TLS relay");
        if let Some(info) = &state.connection_info {
            tracing::info!("{}", crate::network::carrier_label(info));
        }
        state.path = MediaPathState {
            path: MediaPath::LatchRelay,
            reason: state.reason.clone(),
            activity: None,
            udp_probe_kbps: None,
            carrier: state
                .connection_info
                .as_ref()
                .map(|info| match info.carrier {
                    latch_relay::Carrier::Native => Carrier::Tls,
                    latch_relay::Carrier::WebSocket => Carrier::WebSocket,
                }),
            via_proxy: state
                .connection_info
                .as_ref()
                .is_some_and(|info| info.via_proxy),
            since: Instant::now(),
        };
        state.phase = RelayPhase::Active;
        state.started = Instant::now();
        let dwell = if self.policy_enabled() {
            UDP_REASSESS_DWELL
        } else {
            Duration::from_secs(60)
        };
        state.next_probe = state.next_probe.max(state.started + dwell);
        state.last_ack = state.started;
        state.frame_pending = None;
        state.video_backpressure = None;
        state.priority_since = state.started;
        state.priority_bytes = 0;
        state.priority_kbps = None;
        state.ack_rtt = state
            .transport
            .as_ref()
            .and_then(|t| t.setup_rtt())
            .unwrap_or_default();
        state.frame_send_time = Duration::ZERO;
        state.send_kbps = 8000;
        state.ack_base = Duration::MAX;
        state.relay_delivery.clear();
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.active.store(true, Ordering::Release);
    }
    fn reset(&self, state: &mut RelayAttempt) {
        self.reset_at(state, Instant::now());
    }

    fn reset_at(&self, state: &mut RelayAttempt, now: Instant) {
        let was_active = state.phase == RelayPhase::Active;
        // A close polled just before a TCP handoff/Abort belongs to this reset.
        // Leaving it pending would reset Idle again and move its retry deadline.
        self.failed.store(false, Ordering::Release);
        self.active.store(false, Ordering::Release);
        if was_active || !self.policy_enabled() {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        if was_active {
            state.path = MediaPathState {
                path: MediaPath::TailscaleUdp(state.udp_path),
                reason: PathReason::RelayUnavailable(state.close_reason),
                activity: None,
                udp_probe_kbps: None,
                carrier: None,
                via_proxy: false,
                since: now,
            };
        }
        state.cancel.cancel();
        if let Some(transport) = state.transport.take() {
            transport.shutdown();
        }
        // Keep the one cancellable grant worker until it has joined. A new
        // attempt cannot allocate another worker while this one is unwinding.
        let grant_spent = state
            .grant_deadline
            .is_some_and(|deadline| now + Duration::from_millis(250) >= deadline)
            || (state.grant_bytes > 0
                && state.traffic_bytes >= state.grant_bytes - state.grant_bytes / 10);
        if state.phase == RelayPhase::Active
            && (now.saturating_duration_since(state.started) >= Duration::from_secs(30)
                || grant_spent)
        {
            // A finite grant ending normally earns a fresh grant, even when a
            // small byte allowance runs out sooner than the healthy dwell.
            state.failures = 0;
        }
        state.grant_deadline = None;
        state.grant_bytes = 0;
        state.traffic_bytes = 0;
        state.media_delivered = false;
        state.cached_offer = None;
        state.paused = false;
        state.frame_pending = None;
        state.video_backpressure = None;
        state.connection_info = None;
        state.phase = RelayPhase::Idle;
        state.udp_probe = None;
        state.returning_direct = false;
        state.ready = false;
        state.peer_ready = false;
        state.failures = state.failures.saturating_add(1);
        let cooldown = if state.failures >= 3 {
            Duration::from_secs(30)
        } else if was_active && self.policy_enabled() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(2)
        };
        state.retry_at = now + cooldown;
    }

    fn handoff_cooldown(&self) -> Duration {
        if self.policy_enabled() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(2)
        }
    }

    pub fn pacing_udp_probe(&self) -> bool {
        self.state
            .lock()
            .udp_probe
            .as_ref()
            .is_some_and(|probe| probe.policy && probe.ready && probe.sent < probe.packets())
    }

    pub fn take_return_kbps(&self) -> Option<u32> {
        self.state.lock().return_kbps.take()
    }

    /// The probe and relay encoder spend one measured wire budget.
    pub fn relay_media_budget(&self, controller_budget: u32) -> u32 {
        let mut state = self.state.lock();
        let Some(probe) = state
            .udp_probe
            .as_ref()
            .filter(|p| p.policy && p.ready && p.sent < p.packets())
        else {
            state.send_kbps = controller_budget;
            return controller_budget;
        };
        let budget = controller_budget.min(
            probe
                .kbps
                .saturating_sub(probe.rate(Instant::now()))
                .max(1000),
        );
        state.send_kbps = budget;
        budget
    }

    pub fn observe_relay_delivery(&self, now: Instant, kbps: u32) {
        let mut state = self.state.lock();
        if state.phase == RelayPhase::Active && state.udp_probe.is_none() {
            state.relay_delivery.push_back((now, kbps));
            while state
                .relay_delivery
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > Duration::from_secs(5))
            {
                state.relay_delivery.pop_front();
            }
        }
    }

    fn defer_udp_reassessment(&self, state: &mut RelayAttempt) {
        if self.policy_enabled() {
            state.next_probe = Instant::now() + UDP_REASSESS_MAX_BACKOFF;
        }
    }
    /// The negotiated check replaces relay video budget for 600 ms, ramps over
    /// 200 ms, and bounds delayed control turns to 40 ms of send credit.
    pub fn reassess_udp(
        &self,
        udp: &UdpSocket,
        addr: SocketAddr,
        requested_kbps: u32,
        send: impl FnMut(&Message) -> bool,
    ) -> bool {
        self.reassess_udp_at(Instant::now(), udp, addr, requested_kbps, send)
    }

    fn reassess_udp_at(
        &self,
        now: Instant,
        udp: &UdpSocket,
        addr: SocketAddr,
        requested_kbps: u32,
        mut send: impl FnMut(&Message) -> bool,
    ) -> bool {
        let mut state = self.state.lock();
        if self.role != latch_relay::Role::Host || state.phase != RelayPhase::Active {
            return true;
        }
        let policy = self.policy_enabled();
        state
            .switchbacks
            .retain(|at| now.saturating_duration_since(*at) < Duration::from_secs(60));
        let measured = state
            .relay_delivery
            .iter()
            .map(|(_, rate)| u64::from(*rate))
            .sum::<u64>()
            / state.relay_delivery.len().max(1) as u64;
        // A request is a ceiling. A busy or idle relay's actual delivery is the
        // evidence for a return rate, with 10% headroom and a 1 Mbps video floor.
        let kbps = if policy {
            (measured as u32)
                .saturating_mul(11)
                .div_ceil(10)
                .clamp(2000, requested_kbps.saturating_mul(5).div_ceil(4).max(2000))
        } else {
            requested_kbps.saturating_mul(5).div_ceil(4).max(2000)
        };
        if state.udp_probe.is_none()
            && !state.returning_direct
            && now >= state.next_probe
            && (policy || kbps <= 50_000)
            && (!policy || state.switchbacks.len() < 3)
            && (!policy || !state.relay_delivery.is_empty())
        {
            let mut probe = if policy {
                UdpProbe::policy(0, kbps, self.datagram_size())
            } else {
                UdpProbe::new(0, kbps)
            };
            probe.relay_ack = state.ack_rtt;
            probe.relay_kbps = measured as u32;
            let trains = probe.seen.len() as u16;
            state.probe_serial = if policy {
                // MTU serials always have the high bit set. Reserve the whole
                // train range, including at the maximum protocol bitrate.
                if u32::from(state.probe_serial) + u32::from(trains) >= 0x8000 {
                    0
                } else {
                    state.probe_serial
                }
            } else {
                state.probe_serial.wrapping_add(512)
            };
            let first = state.probe_serial;
            probe.first = first;
            probe.ready = !policy;
            if policy {
                state.probe_serial += trains;
            }
            state.udp_probe = Some(probe);
            state.next_probe = now + state.probe_delay;
            state.probe_delay = (state.probe_delay * 2).min(if policy {
                UDP_REASSESS_MAX_BACKOFF
            } else {
                Duration::from_secs(600)
            });
            let action = if policy {
                control::RelayAction::UdpProbeSized {
                    first,
                    kbps,
                    datagram_size: self.datagram_size() as u16,
                }
            } else {
                control::RelayAction::UdpProbe { first, kbps }
            };
            if !send(&self.message(state.number, action)) {
                return false;
            }
        }
        let baseline = state
            .udp_probe
            .as_ref()
            .map_or(state.ack_rtt, |probe| probe.relay_ack);
        let ack_pressure = state.ack_rtt > baseline + Duration::from_millis(100).max(baseline);
        let ack_stale = state.frame_pending.is_some_and(|since| {
            now.saturating_duration_since(since.max(state.last_ack))
                > baseline.min(Duration::from_millis(250)) + Duration::from_millis(150)
        });
        if policy
            && (ack_pressure || ack_stale)
            && state
                .udp_probe
                .as_ref()
                .is_some_and(|probe| probe.sent < probe.packets())
        {
            if let Some(probe) = state.udp_probe.take() {
                self.defer_udp_reassessment(&mut state);
                tracing::debug!(?ack_pressure, ?ack_stale, ack_rtt = ?state.ack_rtt, ack_base = ?state.ack_base, "stopping UDP probe to protect relay delivery");
                return send(&self.message(
                    state.number,
                    control::RelayAction::UdpProbeCancel { first: probe.first },
                ));
            }
        }
        let Some(probe) = state.udp_probe.as_mut() else {
            return true;
        };
        if !probe.ready {
            return true;
        }
        let end = probe.send_until(now);
        let first = probe.first;
        let datagram_size = probe.datagram_size;
        let positions = probe.sent..end;
        probe.sent = end;
        drop(state);
        let mut bytes = Vec::with_capacity(latch_proto::MAX_DATAGRAM);
        for position in positions {
            wire::write_probe(
                &mut bytes,
                self.session,
                first.wrapping_add((position / 16) as u16),
                (position % 16) as u8,
                16,
                datagram_size,
            );
            let _ = udp.send_to(&bytes, addr);
        }
        true
    }

    /// Only direct UDP enters this meter, separately from relay media reports.
    pub fn observe_udp_probe(&self, datagram: &Datagram<'_>, now: Instant) {
        let Datagram::Probe {
            train,
            index,
            count: 16,
            len,
            ..
        } = datagram
        else {
            return;
        };
        if *index >= 16 {
            return;
        }
        let mut state = self.state.lock();
        if self.role != latch_relay::Role::Viewer || state.phase != RelayPhase::Active {
            return;
        }
        let Some(probe) = state.udp_probe.as_mut() else {
            return;
        };
        let started = if self.policy_enabled() {
            probe.first_received.unwrap_or(probe.started)
        } else {
            probe.started
        };
        if *len != probe.datagram_size || now.duration_since(started) >= UDP_PROBE_REPORT {
            return;
        }
        let train = usize::from(train.wrapping_sub(probe.first));
        if let Some(seen) = probe.seen.get_mut(train) {
            let bit = 1 << index;
            if *seen & bit == 0 {
                *seen |= bit;
                probe.first_received.get_or_insert(now);
                probe.last_received = Some(now);
            }
        }
    }

    pub fn shutdown(&self) {
        let mut state = self.state.lock();
        self.reset(&mut state);
        if let Some((_, worker)) = state.preparing.take() {
            let _ = worker.join();
        }
    }
    /// Negotiated priority backpressure restores UDP for a fresh attempt.
    /// Legacy peers retain terminal queue-exhaustion handling.
    pub fn send_datagram(&self, bytes: &[u8]) -> std::io::Result<bool> {
        let mut state = self.state.lock();
        if state.phase != RelayPhase::Active {
            return Ok(false);
        }
        match state
            .transport
            .as_ref()
            .ok_or(std::io::ErrorKind::NotConnected)?
            .try_send_datagram(bytes)
        {
            Ok(()) => {
                state.priority_bytes = state
                    .priority_bytes
                    .saturating_add((bytes.len() + 80) as u64);
                state.traffic_bytes = state.traffic_bytes.saturating_add((bytes.len() * 2) as u64);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if !self.policy_enabled() {
                    self.fail();
                    return Err(error);
                }
                state.close_reason = RelayFailure::Backpressure;
                self.failed.store(true, Ordering::Release);
                Ok(false)
            }
            Err(_) => {
                self.failed.store(true, Ordering::Release);
                Ok(false)
            }
        }
    }
    pub fn send_control(&self, message: &Message) -> std::io::Result<bool> {
        // Lifecycle must survive relay teardown. Keep every cursor update on
        // one ordered connection, regardless of serialized shape size.
        if matches!(
            message,
            Message::End(_) | Message::Cursor(_) | Message::Relay(_) | Message::Path(_)
        ) {
            return Ok(false);
        }
        let mut state = self.state.lock();
        if state.phase != RelayPhase::Active {
            return Ok(false);
        }
        let mut bytes = Vec::new();
        control::write_message(&mut bytes, message)?;
        // Oversized controls retain the existing authorized TCP path.
        if bytes.len() > 16_359 {
            return Ok(false);
        }
        match state
            .transport
            .as_ref()
            .ok_or(std::io::ErrorKind::NotConnected)?
            .try_send_control(&bytes)
        {
            Ok(()) => {
                state.traffic_bytes = state.traffic_bytes.saturating_add((bytes.len() * 2) as u64);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if !self.policy_enabled() {
                    self.fail();
                    return Err(error);
                }
                state.close_reason = RelayFailure::Backpressure;
                self.failed.store(true, Ordering::Release);
                Ok(false)
            }
            Err(_) => {
                self.failed.store(true, Ordering::Release);
                Ok(false)
            }
        }
    }
    pub fn queued_frame_age(&self) -> Duration {
        self.state
            .lock()
            .transport
            .as_ref()
            .map_or(Duration::ZERO, |transport| transport.queued_frame_age())
    }

    /// Reserve recent priority traffic with fast attack and gradual release.
    pub fn priority_budget_kbps(&self, now: Instant) -> Option<u32> {
        let mut state = self.state.lock();
        let elapsed = now.saturating_duration_since(state.priority_since);
        if elapsed >= Duration::from_millis(100) {
            let measured =
                (state.priority_bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0) as u32;
            state.priority_kbps = Some(measured.max(state.priority_kbps.unwrap_or(0) * 9 / 10));
            state.priority_since = now;
            state.priority_bytes = 0;
        }
        state
            .priority_kbps
            .map(|kbps| kbps.saturating_mul(11) / 10 + 64)
    }

    /// Bounded relay queues can reject a frame between feedback samples.
    pub fn video_backpressured(&self) -> bool {
        self.state
            .lock()
            .video_backpressure
            .is_some_and(|at| at.elapsed() < Duration::from_millis(500))
    }

    pub fn take_frame_ack_elapsed(&self) -> Option<Duration> {
        let mut state = self.state.lock();
        Self::refresh_ack(&mut state);
        state.ack_sample.take()
    }

    fn refresh_ack(state: &mut RelayAttempt) {
        if let Some(elapsed) = state
            .transport
            .as_ref()
            .and_then(|t| t.take_frame_ack_elapsed())
        {
            if state.ack_base == Duration::MAX {
                tracing::info!(
                    first_relay_ack_us = elapsed.as_micros() as u64,
                    "first relay video acknowledgment"
                );
            }
            state.media_delivered = true;
            state.last_ack = Instant::now();
            state.ack_rtt = elapsed;
            state.ack_base = state.ack_base.min(elapsed);
            state.ack_sample = Some(state.ack_sample.unwrap_or_default().max(elapsed));
            state.frame_pending = None;
            state.frame_send_time = Duration::ZERO;
        }
    }

    pub fn send_frame(&self, frame: &InFrame) -> std::io::Result<bool> {
        let mut state = self.state.lock();
        if state.phase != RelayPhase::Active {
            return Ok(false);
        }
        match state
            .transport
            .as_ref()
            .ok_or(std::io::ErrorKind::NotConnected)?
            .try_send_frame(frame)
        {
            Ok(()) => {
                state.frame_pending.get_or_insert(Instant::now());
                state.frame_send_time = state.frame_send_time.max(Duration::from_secs_f64(
                    frame.data.len() as f64 * 8.0 / (f64::from(state.send_kbps.max(1)) * 1000.0),
                ));
                state.traffic_bytes = state
                    .traffic_bytes
                    .saturating_add((frame.data.len() * 2) as u64);
                Ok(true)
            }
            Err(error) => {
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    state.video_backpressure = Some(Instant::now());
                } else {
                    self.failed.store(true, Ordering::Release);
                }
                Err(error)
            }
        }
    }
    /// Consumes transport events in one place. Readiness is E2E on both lanes.
    pub fn poll(&self) -> Option<(u64, latch_relay::Event)> {
        let mut state = self.state.lock();
        let event = state.transport.as_ref()?.recv_timeout(Duration::ZERO)?;
        let received = match &event {
            latch_relay::Event::Frame(frame) => frame.data.len(),
            latch_relay::Event::Datagram(bytes) | latch_relay::Event::Control(bytes) => bytes.len(),
            _ => 0,
        };
        state.traffic_bytes = state.traffic_bytes.saturating_add((received * 2) as u64);
        state.media_delivered |= matches!(event, latch_relay::Event::Frame(_));
        match event {
            latch_relay::Event::Ready => {
                state.connection_info = state
                    .transport
                    .as_ref()
                    .and_then(|transport| transport.connection_info(latch_relay::Lane::Video));
                state.failure = None;
                state.ready = true;
                None
            }
            latch_relay::Event::Closed { kind, .. } => {
                tracing::warn!(role = ?self.role, ?kind, "relay closed, falling back to UDP");
                state.close_reason = RelayFailure::Closed;
                if let Some(transport) = &state.transport {
                    state.failure = transport.failure().map(|error| error.failure);
                    if let Some(config) = &self.config {
                        crate::network::relay_failed(config.endpoint.host());
                    }
                }
                state.connection_info = None;
                self.failed.store(true, Ordering::Release);
                None
            }
            event if state.phase == RelayPhase::Active || state.phase == RelayPhase::CommitSent => {
                Some((self.revision(), event))
            }
            _ => None,
        }
    }
    fn ack_deadline(&self, state: &RelayAttempt) -> Duration {
        let floor = if state.ack_base == Duration::MAX {
            self.config
                .as_ref()
                .map_or(Duration::from_millis(750), |config| {
                    config.limits.stall_timeout.max(Duration::from_millis(750))
                })
        } else {
            Duration::from_millis(350)
        };
        let deadline =
            floor.max(state.ack_rtt * 2 + Duration::from_millis(100)) + state.frame_send_time;
        if state.ack_base == Duration::MAX {
            // Setup includes waiting for the peer. Bound the whole first-frame
            // allowance so a route that died during that wait recovers promptly.
            deadline.min(Duration::from_secs(3))
        } else {
            deadline
        }
    }

    /// Runs on the TCP control owner. Return false for an authority write failure.
    pub fn maintain(&self, wanted: bool, send: impl FnMut(&Message) -> bool) -> bool {
        self.maintain_at(Instant::now(), wanted, send)
    }

    fn maintain_at(
        &self,
        now: Instant,
        wanted: bool,
        mut send: impl FnMut(&Message) -> bool,
    ) -> bool {
        use control::RelayAction as A;
        if self.fatal.load(Ordering::Acquire) {
            return false;
        }
        let waiting_for_sign_in = self.network_status().needs_sign_in;
        let mut state = self.state.lock();
        Self::refresh_ack(&mut state);
        if self.policy_enabled()
            && state.phase == RelayPhase::Active
            && state.frame_pending.is_some_and(|since| {
                now.saturating_duration_since(since) >= self.ack_deadline(&state)
            })
        {
            state.close_reason = RelayFailure::Stalled;
            self.failed.store(true, Ordering::Release);
        }
        // The viewer can withdraw its request until the offer is sent. Keep a
        // single host preparation parked for reuse, bounded by its grant and
        // the relay's unattached-lane lifetime. No media route changes here.
        if self.policy_enabled()
            && self.role == latch_relay::Role::Viewer
            && !wanted
            && matches!(state.phase, RelayPhase::Preparing | RelayPhase::Offered)
        {
            let number = state.number;
            tracing::warn!(role = ?self.role, attempt = number, reason = "UDP no longer requires relay recovery", "relay attempt withdrawn before activation");
            self.reset_at(&mut state, now);
            state.cancels = state.cancels.saturating_add(1);
            state.retry_at = now + Duration::from_secs((1u64 << state.cancels.min(5)).min(30));
            if !send(&self.message(number, A::Pause)) {
                return false;
            }
        }
        if state.paused
            && (now.saturating_duration_since(state.started) >= Duration::from_secs(20)
                || state
                    .grant_deadline
                    .is_some_and(|deadline| now + Duration::from_secs(1) >= deadline))
        {
            self.reset_at(&mut state, now);
        }
        let renewing = self.role == latch_relay::Role::Host
            && state.phase == RelayPhase::Active
            && (state
                .grant_deadline
                .is_some_and(|deadline| now + Duration::from_millis(250) >= deadline)
                || (state.media_delivered
                    && state.grant_bytes > 0
                    && state.traffic_bytes >= state.grant_bytes - state.grant_bytes / 4));
        if renewing {
            // Application bytes omit TLS overhead. Leave a quarter of the
            // advertised combined allowance for records and in-flight media.
            let number = state.number;
            self.reset_at(&mut state, now);
            if self.policy_enabled() {
                state.path.reason = PathReason::RelayRenewal;
            }
            state.failures = 1;
            state.retry_at = now + self.handoff_cooldown();
            if !send(&self.message(number, A::Renew)) {
                return false;
            }
        }
        if self.policy_enabled() && self.role == latch_relay::Role::Viewer {
            let lossy = state.udp_probe.as_mut().is_some_and(|probe| {
                let Some(first) = probe.first_received else {
                    return false;
                };
                let positions = probe
                    .seen
                    .iter()
                    .rposition(|bits| *bits != 0)
                    .map_or(0, |index| index * 16);
                let received: u32 = probe
                    .seen
                    .iter()
                    .take(positions / 16)
                    .map(|bits| bits.count_ones())
                    .sum();
                now.saturating_duration_since(first) >= Duration::from_millis(100)
                    && positions >= 64
                    && received * 100 < positions as u32 * 99
            });
            if lossy {
                let probe = state.udp_probe.take().unwrap();
                if !send(&self.message(state.number, A::UdpProbeCancel { first: probe.first })) {
                    return false;
                }
            }
        }
        if state.phase == RelayPhase::Active
            && state.udp_probe.as_ref().is_some_and(|p| {
                let started = if self.policy_enabled() {
                    p.first_received.unwrap_or(p.started)
                } else {
                    p.started
                };
                now.saturating_duration_since(started)
                    >= UDP_PROBE_REPORT
                        + if self.role == latch_relay::Role::Host {
                            Duration::from_secs(1)
                        } else {
                            Duration::ZERO
                        }
            })
        {
            let probe = state.udp_probe.take().unwrap();
            if self.role == latch_relay::Role::Viewer {
                let received = probe.seen.iter().map(|bits| bits.count_ones()).sum();
                let span_us = probe
                    .first_received
                    .zip(probe.last_received)
                    .map_or(0, |(first, last)| {
                        last.duration_since(first).as_micros() as u32
                    });
                if !send(&self.message(
                    state.number,
                    A::UdpProbeResult {
                        first: probe.first,
                        received,
                        span_us,
                    },
                )) {
                    return false;
                }
            } else {
                self.defer_udp_reassessment(&mut state);
            }
        }
        let failed = self.failed.swap(false, Ordering::AcqRel);
        if failed
            || (state.returning_direct
                && now.saturating_duration_since(state.started) >= Duration::from_secs(6))
            || (!state.paused
                && state.phase != RelayPhase::Idle
                && state.phase != RelayPhase::Active
                && now.saturating_duration_since(state.started) >= Duration::from_secs(6))
        {
            let number = state.number;
            let healthy_handoff = failed && state.returning_direct;
            self.reset_at(&mut state, now);
            if healthy_handoff {
                state.path.reason = PathReason::UdpRecovered;
                state.failures = 0;
                state.retry_at = now + self.handoff_cooldown();
            }
            if !send(&self.message(number, A::Abort)) {
                return false;
            }
        }
        if state
            .preparing
            .as_ref()
            .is_some_and(|(_, worker)| worker.is_finished())
        {
            let (result, worker) = state.preparing.take().unwrap();
            let _ = worker.join();
            if state.phase == RelayPhase::Preparing {
                let prepared = result
                    .try_recv()
                    .map_err(std::io::Error::other)
                    .and_then(|prepared| prepared);
                match prepared {
                    Ok(prepared) => {
                        state.grant_deadline = Some(prepared.grant_deadline);
                        state.grant_bytes = prepared.grant_bytes;
                        state.transport = Some(prepared.transport);
                        state.cached_offer = Some(prepared.offer);
                        tracing::debug!(role = ?self.role, attempt = state.number, paused = state.paused, "relay grant prepared");
                        state.phase = RelayPhase::Prepared;
                        if !state.paused {
                            let payload = Self::prepared_offer(&mut state);
                            state.phase = RelayPhase::Offered;
                            if !send(&self.message(state.number, A::Offer(payload))) {
                                return false;
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(kind = ?error.kind(), "relay preparation failed");
                        state.failure = Some(latch_relay::ConnectError::from_io(&error).failure);
                        if let Some(config) = &self.config {
                            crate::network::relay_failed(config.endpoint.host());
                        }
                        let number = state.number;
                        state.close_reason = RelayFailure::Preparation;
                        self.reset_at(&mut state, now);
                        if !send(&self.message(number, A::Abort)) {
                            return false;
                        }
                    }
                }
            }
        }
        if self.role == latch_relay::Role::Viewer
            && wanted
            && (!waiting_for_sign_in || state.failures == 0)
            && self.config.is_some()
            && state.phase == RelayPhase::Idle
            && state.preparing.is_none()
            && now >= state.retry_at
        {
            let Some(number) = state.number.checked_add(1) else {
                return true;
            };
            state.number = number;
            state.phase = RelayPhase::Preparing;
            state.started = now;
            state.cancel = latch_relay::Cancel::new();
            if !send(&self.message(number, A::Request)) {
                return false;
            }
        }
        if state.ready && state.phase == RelayPhase::Offered {
            if self.role == latch_relay::Role::Viewer && !state.peer_ready {
                state.peer_ready = true;
                if !send(&self.message(state.number, A::Ready)) {
                    return false;
                }
            } else if self.role == latch_relay::Role::Host && state.peer_ready {
                state.phase = RelayPhase::CommitSent;
                if !send(&self.message(state.number, A::Commit)) {
                    return false;
                }
            }
        }
        true
    }

    fn prepared_offer(state: &mut RelayAttempt) -> control::RelayPayload {
        let payload = state
            .cached_offer
            .take()
            .expect("prepared grant has an offer");
        let mut offer: RelayOffer =
            serde_json::from_str(payload.as_str()).expect("locally created offer");
        offer.attempt = state.number;
        control::RelayPayload::new(serde_json::to_string(&offer).expect("serializable offer"))
            .expect("bounded offer")
    }
    pub fn handle(
        &self,
        message: control::RelayControl,
        mut send: impl FnMut(&Message) -> bool,
    ) -> bool {
        use control::RelayAction as A;
        if message.session != self.session || message.attempt == 0 {
            return true;
        }
        tracing::debug!(role = ?self.role, attempt = message.attempt, action = ?message.action, "relay negotiation");
        let mut state = self.state.lock();
        if self.role == latch_relay::Role::Host && matches!(message.action, A::Request) {
            if self.policy_enabled() && state.paused && message.attempt > state.number {
                tracing::debug!(attempt = message.attempt, previous_attempt = state.number, phase = ?state.phase, "resuming parked relay preparation");
                state.number = message.attempt;
                state.paused = false;
                state.started = Instant::now();
                if state.phase == RelayPhase::Prepared {
                    let payload = Self::prepared_offer(&mut state);
                    state.phase = RelayPhase::Offered;
                    return send(&self.message(state.number, A::Offer(payload)));
                }
                return true;
            }
            if self.config.is_none()
                || state.phase != RelayPhase::Idle
                || state.preparing.is_some()
                || message.attempt <= state.number
            {
                return true;
            }
            if let Some(remaining) = state.retry_at.checked_duration_since(Instant::now()) {
                // Never silently discard a valid request at the cooldown edge.
                // The viewer otherwise waits six seconds for an offer while
                // its media watchdog is already counting the same outage.
                return send(&self.message(
                    message.attempt,
                    A::RetryAfter {
                        millis: remaining.as_millis().clamp(250, 30_000) as u32,
                    },
                ));
            }
            if self.policy_enabled() {
                let now = Instant::now();
                state
                    .grant_starts
                    .retain(|at| now.saturating_duration_since(*at) < Duration::from_secs(3600));
                if state.grant_starts.len() >= 60 {
                    return send(&self.message(message.attempt, A::RetryAfter { millis: 30_000 }));
                }
                state.grant_starts.push_back(now);
            }
            tracing::debug!(
                attempt = message.attempt,
                "starting relay grant preparation"
            );
            let config = self.config.as_ref().unwrap().clone();
            state.number = message.attempt;
            state.phase = RelayPhase::Preparing;
            state.started = Instant::now();
            state.cancel = latch_relay::Cancel::new();
            let cancel = state.cancel.clone();
            let session = self.session;
            let attempt = state.number;
            let (tx, rx) = mpsc::sync_channel(1);
            match std::thread::Builder::new()
                .name("relay-grant".into())
                .spawn(move || {
                    let prepared = (|| {
                        let granted = Instant::now();
                        let grant = latch_relay::create_grant(&config, &cancel)?;
                        let grant_deadline =
                            granted + Duration::from_secs(u64::from(grant.host.session_seconds));
                        let grant_bytes = grant.host.session_bytes;
                        if cancel.is_cancelled() {
                            return Err(std::io::ErrorKind::Interrupted.into());
                        }
                        let keys = latch_relay::SessionKeys::generate()?;
                        let offer = RelayOffer {
                            session,
                            attempt,
                            endpoint: config.endpoint.clone(),
                            viewer: grant.viewer,
                            keys: keys.clone(),
                        };
                        let offer = control::RelayPayload::new(serde_json::to_string(&offer)?)?;
                        let transport =
                            Arc::new(latch_relay::Transport::connect(config, grant.host, keys)?);
                        if cancel.is_cancelled() {
                            transport.shutdown();
                            return Err(std::io::ErrorKind::Interrupted.into());
                        }
                        Ok(PreparedRelay {
                            transport,
                            offer,
                            grant_deadline,
                            grant_bytes,
                        })
                    })();
                    let _ = tx.send(prepared);
                }) {
                Ok(worker) => state.preparing = Some((rx, worker)),
                Err(_) => self.reset(&mut state),
            }
            return true;
        }
        if message.attempt != state.number {
            return true;
        }
        match message.action {
            A::Pause
                if self.policy_enabled()
                    && self.role == latch_relay::Role::Host
                    && matches!(state.phase, RelayPhase::Preparing | RelayPhase::Prepared) =>
            {
                state.paused = true;
            }
            A::Pause
                if self.policy_enabled()
                    && self.role == latch_relay::Role::Host
                    && matches!(state.phase, RelayPhase::Offered | RelayPhase::CommitSent) =>
            {
                self.reset(&mut state);
                return send(&self.message(message.attempt, A::Abort));
            }
            A::Offer(payload)
                if self.role == latch_relay::Role::Viewer
                    && state.phase == RelayPhase::Preparing =>
            {
                let offer: Result<RelayOffer, _> = serde_json::from_str(payload.as_str());
                let config = self.config.as_ref();
                if let (Ok(offer), Some(config)) = (offer, config) {
                    if offer.session == self.session
                        && offer.attempt == state.number
                        && offer.viewer.role() == latch_relay::Role::Viewer
                        && offer.endpoint.host() == config.endpoint.host()
                        && offer.endpoint.port() == config.endpoint.port()
                    {
                        state.grant_deadline = Some(
                            state.started
                                + Duration::from_secs(u64::from(offer.viewer.session_seconds)),
                        );
                        state.grant_bytes = offer.viewer.session_bytes;
                        if let Ok(transport) = latch_relay::Transport::connect(
                            config.clone(),
                            offer.viewer,
                            offer.keys,
                        ) {
                            state.transport = Some(Arc::new(transport));
                            state.phase = RelayPhase::Offered;
                            return true;
                        }
                    }
                }
                self.reset(&mut state);
                return send(&self.message(message.attempt, A::Abort));
            }
            A::Ready
                if self.role == latch_relay::Role::Host && state.phase == RelayPhase::Offered =>
            {
                state.peer_ready = true
            }
            A::Commit
                if self.role == latch_relay::Role::Viewer
                    && state.phase == RelayPhase::Offered
                    && state.ready =>
            {
                self.activate(&mut state);
                return send(&self.message(message.attempt, A::Committed));
            }
            A::Committed
                if self.role == latch_relay::Role::Host
                    && state.phase == RelayPhase::CommitSent
                    && state.ready
                    && state.peer_ready =>
            {
                self.activate(&mut state)
            }
            A::UdpProbe { first, kbps }
                if self.role == latch_relay::Role::Viewer
                    && state.phase == RelayPhase::Active
                    && state.udp_probe.is_none()
                    && (2000..=50_000).contains(&kbps) =>
            {
                state.udp_probe = Some(UdpProbe::new(first, kbps));
            }
            A::UdpProbeSized {
                first,
                kbps,
                datagram_size,
            } if self.policy_enabled.load(Ordering::Acquire)
                && self.role == latch_relay::Role::Viewer
                && state.phase == RelayPhase::Active
                && state.udp_probe.is_none()
                && (2000..=1_250_000).contains(&kbps)
                && (576..=1200).contains(&datagram_size) =>
            {
                if usize::from(first)
                    + UdpProbe::policy(first, kbps, usize::from(datagram_size))
                        .seen
                        .len()
                    >= 0x8000
                {
                    return true;
                }
                state.udp_probe = Some(UdpProbe::policy(first, kbps, usize::from(datagram_size)));
                return send(&self.message(message.attempt, A::UdpProbeReady { first }));
            }
            A::UdpProbeReady { first }
                if self.policy_enabled()
                    && self.role == latch_relay::Role::Host
                    && state.phase == RelayPhase::Active =>
            {
                if let Some(probe) = state.udp_probe.as_mut() {
                    if probe.first == first && !probe.ready {
                        probe.ready = true;
                        probe.started = Instant::now();
                        probe.paced_at = probe.started + UDP_PROBE_SETTLE;
                    }
                }
            }
            A::UdpProbeCancel { first } if self.policy_enabled() => {
                if state.udp_probe.as_ref().is_some_and(|p| p.first == first) {
                    state.udp_probe = None;
                    self.defer_udp_reassessment(&mut state);
                }
            }
            A::UdpProbeResult {
                first,
                received,
                span_us,
            } if self.role == latch_relay::Role::Host && state.phase == RelayPhase::Active => {
                if let Some(probe) = state.udp_probe.take() {
                    if probe.first != first {
                        state.udp_probe = Some(probe);
                    } else if probe.healthy(received, span_us) {
                        if self.policy_enabled() {
                            let measured =
                                u64::from(received) * (probe.datagram_size + 80) as u64 * 8 * 1000
                                    / u64::from(span_us.max(1));
                            state.return_kbps = Some((measured * 9 / 10) as u32);
                        }
                        state.switchbacks.push_back(Instant::now());
                        state.returning_direct = true;
                        state.started = Instant::now();
                        return send(&self.message(message.attempt, A::Direct));
                    } else {
                        self.defer_udp_reassessment(&mut state);
                    }
                }
            }
            A::Direct
                if self.role == latch_relay::Role::Viewer && state.phase == RelayPhase::Active =>
            {
                self.reset(&mut state);
                state.path.reason = PathReason::UdpRecovered;
                // A measured, healthy handoff is not a failed relay attempt.
                state.failures = 0;
                state.retry_at = Instant::now() + self.handoff_cooldown();
                return send(&self.message(message.attempt, A::DirectReady));
            }
            A::DirectReady if self.role == latch_relay::Role::Host && state.returning_direct => {
                self.reset(&mut state);
                state.failures = 0;
                state.path.reason = PathReason::UdpRecovered;
                state.retry_at = Instant::now() + self.handoff_cooldown();
            }
            A::RetryAfter { millis }
                if self.role == latch_relay::Role::Viewer
                    && state.phase == RelayPhase::Preparing =>
            {
                let failures = state.failures;
                self.reset(&mut state);
                // Waiting for the host's cooldown did not test the relay path.
                state.failures = failures;
                state.retry_at =
                    Instant::now() + Duration::from_millis(u64::from(millis.clamp(250, 30_000)));
            }
            A::Renew
                if self.role == latch_relay::Role::Viewer
                    && (state.phase == RelayPhase::Active || state.phase == RelayPhase::Idle) =>
            {
                if state.phase == RelayPhase::Active {
                    self.reset(&mut state);
                }
                if self.policy_enabled() {
                    state.path.reason = PathReason::RelayRenewal;
                }
                state.failures = 1;
                state.retry_at = Instant::now() + self.handoff_cooldown();
            }
            A::Abort if state.phase != RelayPhase::Idle => {
                tracing::warn!(role = ?self.role, attempt = state.number, phase = ?state.phase, reason = "peer aborted relay negotiation", "relay attempt ended");
                self.reset(&mut state);
            }
            _ => {}
        }
        true
    }
}
impl Drop for RelayRoute {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Includes takeover, preparation, and up to 90 seconds of portal approval.
const START_TIMEOUT: Duration = Duration::from_secs(180);
/// After the host accepts, its first decoded picture must arrive within this.
const MEDIA_TIMEOUT: Duration = Duration::from_secs(8);
/// Still desktops produce idle frames every 100 ms. Give loss recovery and
/// decoder recovery eight seconds, independently of TCP keepalives.
const MEDIA_STALL_TIMEOUT: Duration = Duration::from_secs(8);
/// Four seconds of 1 kHz input, or roughly 256 KiB of pasted text. Beyond
/// this, end the session so its cleanup releases held keys and buttons.
const MAX_PENDING_INPUT: usize = 4096;
/// Allows the host's two-second injection retry grace plus network recovery.
const INPUT_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// A host heard from neither over TCP nor UDP for this long is gone.
const SILENT: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(1);
const HELLO_FAST: Duration = Duration::from_millis(50);
const HELLO_SLOW: Duration = Duration::from_secs(1);
const PING_EVERY: Duration = Duration::from_millis(500);
/// Complete frames waiting for the decoder. A network stall delivers the
/// frames it held back all at once, and a decoder that is fast enough works
/// through them, so the count only has to bound memory. What says the
/// decoder cannot keep up is the age of the oldest frame waiting
/// ([`decode_max_age`]). Past either limit, restart at a fresh keyframe.
const DECODE_QUEUE: usize = 8;
/// Whether decoders may be sized for the picture a host's `Accept` names.
fn valid_picture(width: u32, height: u32) -> bool {
    let sides = 1..=control::MAX_SIDE;
    sides.contains(&width) && sides.contains(&height)
}

/// Three frame intervals, between 12 and 100 ms.
fn decode_max_age(fps: u32) -> Duration {
    Duration::from_secs_f64((3.0 / f64::from(fps.max(1))).clamp(0.012, 0.100))
}
const REPORT_EVERY: Duration = Duration::from_millis(50);
const STATS_EVERY: Duration = Duration::from_millis(250);
/// How long a stopping session waits for a decode in progress. A platform
/// decoder can block inside the OS (VideoToolbox after a sleep or a GPU
/// reset); the window must still be able to leave the stream.
const DECODER_STOP: Duration = Duration::from_secs(1);
/// Access units an AV1, HEVC or H.264 High decoder may take without a
/// picture, or decode errors it may make since its last picture, before
/// the session stops trusting it and asks the host again without that
/// codec. These
/// have no `latch-codec` decoder behind them as Baseline does (see
/// [`video::Fallback`]); one that gave pictures and then fails is judged
/// the same way. Ten access units is a sixth of a second at 60 fps.
const HARDWARE_PROBATION: u32 = 10;
const HARDWARE_ERRORS: u32 = 3;
/// How long the end waits for the receive thread, which also plays sound.
const RECEIVER_STOP: Duration = Duration::from_secs(2);
/// A control message the host does not take within this breaks the
/// session, rather than blocking whoever sent it (the UI, for a cursor
/// change).
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A connection stage is starting.
    Stage(String),
    Connected,
    /// Setup failed before the stream started. The `connecting` stage
    /// denotes a recoverable connection/media failure. Other stages need
    /// the user to resolve a refusal or local setup failure before retrying.
    Failed {
        stage: String,
        message: String,
    },
    /// The stream ended after it started. `code` 0 means the host or this
    /// side ended it on purpose; the others are `latch_proto::control::end`
    /// codes, or -1 when the connection broke.
    Terminated {
        code: i32,
        message: String,
    },
    /// The network is struggling (`true`) or fine again (`false`).
    Poor(bool),
    /// Media routing changed without reconnecting the session.
    PathChanged(MediaPathState),
    /// This machine cannot play the stream's sound; the reason.
    NoAudio(String),
    /// Something the host wants the person to know (it cannot inject
    /// input, say).
    Notice(String),
    /// Current local network diagnosis. An empty message list clears earlier facts.
    Network(crate::network::NetworkStatus),
}

/// Where the host is.
#[derive(Debug, Clone)]
pub struct Server {
    pub address: IpAddr,
    /// The host's control port, which is also its media port.
    pub port: u16,
}

#[derive(Debug, Clone)]
pub struct Settings {
    /// Host advertised joint colour ranking and the user chose Auto.
    pub prefer_color: bool,
    pub color: latch_proto::color::ColorCapabilities,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Ask for HEVC when both sides can; otherwise H.264.
    pub hevc: bool,
    /// Ask for AV1 when both sides can.
    pub av1: bool,
    pub audio: bool,
    /// This machine's name, for the host's log.
    pub name: String,
    /// Ask the host to stream cursor shapes and omit the pointer from video.
    pub cursor: bool,
    /// Offer gamepads.
    pub gamepads: bool,
    /// Send this machine's microphone, where the host can play it.
    pub mic: bool,
    /// The host display to share, by the id its status listed; `None`
    /// leaves the choice to the host.
    pub display: Option<String>,
}

/// Where a session sends the host's rumble and lights: slot and feedback.
pub type FeedbackFn = Box<dyn Fn(u8, Feedback) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct CursorState {
    pub visible: bool,
    pub shape: Option<Arc<latch_proto::control::CursorShape>>,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub color: latch_proto::color::ColorDescription,
    pub fps: f32,
    /// Encoded video in the frames that came together, in Mbps: what the
    /// bitrate setting caps. FEC parity, headers and audio are not in it.
    pub mbps: f32,
    /// Received media in Mbps: UDP includes FEC and Latch headers; relay
    /// includes complete video and priority payloads, excluding TLS/TCP headers.
    pub received_mbps: f32,
    pub rtt_ms: u32,
    pub rtt_var_ms: u32,
    pub decode_ms: f32,
    pub decode_p95_ms: f32,
    pub frame_budget_ms: f32,
    /// Sustained decoder throughput; zero until overload is detected.
    pub decode_capacity_fps: u32,
    /// Successful submissions whose own picture was withheld by the decoder.
    pub decoder_delayed_frames: u64,
    /// Submitted pictures still awaiting an output, including unresolved errors.
    pub decoder_pending_frames: u32,
    /// Decoder outputs/identities discarded after route changes or the 64-input bound.
    pub decoder_discarded_frames: u64,
    /// Capture to send on the host.
    pub host_ms: f32,
    /// First shard to whole frame.
    pub assembly_ms: f32,
    /// Whole frame to the decoder starting on it.
    pub queue_ms: f32,
    pub width: u32,
    pub height: u32,
    pub decoder: &'static str,
    /// The host's encoder, in its own words.
    pub encoder: String,
    pub codec: &'static str,
    /// Share of video packets in the last second that arrived too late or
    /// not at all and could not be rebuilt from FEC.
    pub loss_pct: f32,
    /// Packets FEC did rebuild in the last second.
    pub fec_recovered: u32,
    /// Where sound goes ("audio → MacBook Pro Speakers"), or why it does
    /// not; empty until the first second of video.
    pub audio: String,
    /// Where the delay between an audio packet arriving and its sound
    /// leaving the speaker goes.
    pub audio_latency: crate::audio::Latency,
    /// Where this machine's microphone goes, or why it does not; empty
    /// when it was not asked for.
    pub mic: String,
    /// Persistent video diagnosis, even while the transport is connected.
    pub video_problem: Option<String>,
    pub applied_bitrate_kbps: u32,
    pub wire_budget_kbps: u32,
    pub application_limited: bool,
    pub udp_damage: bool,
    pub requested_bitrate_kbps: u32,
    pub pacing_queue_ms: f32,
    pub send_errors: u64,
    pub send_retries: u64,
    pub socket_send_bytes: usize,
    pub socket_receive_bytes: usize,
    pub host_socket_send_bytes: usize,
    pub host_socket_receive_bytes: usize,
    pub frames_lost: u64,
    pub window_ms: u32,
    /// Whole frames put together a second, before the decoder: what the
    /// network brought, where [`Stats::fps`] is what was decoded.
    pub received_fps: f32,
    /// Share of video packets in the last second the network lost,
    /// whether FEC rebuilt them or not; [`Stats::loss_pct`] is what was
    /// left after FEC.
    pub raw_loss_pct: f32,
    /// Frames that arrived whole in the last second but were never
    /// decoded: thrown away while the decoder caught up or while the
    /// stream waited for a keyframe.
    pub frames_dropped: u64,
    /// How unevenly whole frames arrive: the mean distance of each gap
    /// between two from the mean gap, in ms.
    pub frame_jitter_ms: f32,
}

/// Every loss of the session and how it ended, for tools that measure
/// recovery ([`Session::recovery_log`]).
#[derive(Debug, Clone, Default)]
pub struct RecoveryLog {
    /// Keyframes and recovery frames delivered, and their bytes.
    pub keyframes: u64,
    pub keyframe_bytes: u64,
    pub recovery_frames: u64,
    pub recovery_bytes: u64,
    /// Oldest first; at most [`RecoveryLog::KEPT`].
    pub losses: Vec<LossEvent>,
}

impl RecoveryLog {
    pub const KEPT: usize = 100_000;
}

/// One loss, from the frame given up on to the frame that ended it.
#[derive(Debug, Clone, PartialEq)]
pub struct LossEvent {
    /// From the loss being declared to the next frame delivered.
    pub resume_ms: f32,
    /// From the last frame delivered before the loss to the next one:
    /// how long the picture stood still.
    pub freeze_ms: f32,
    /// Ended by a keyframe rather than a recovery frame.
    pub keyframe: bool,
    /// The size of the frame that ended it.
    pub bytes: usize,
}

/// Loss bookkeeping for [`RecoveryLog`].
#[derive(Default)]
struct Losses {
    /// When the current loss was declared, and the delivery before it.
    open: Option<(Instant, Option<Instant>)>,
    last_delivery: Option<Instant>,
}

impl Losses {
    fn lost(&mut self, now: Instant) {
        if self.open.is_none() {
            self.open = Some((now, self.last_delivery));
        }
    }

    fn delivered(&mut self, log: &Mutex<RecoveryLog>, frame: &InFrame, now: Instant) {
        let ended = self.open.take();
        self.last_delivery = Some(now);
        if !frame.keyframe && !frame.recovery && ended.is_none() {
            return;
        }
        let mut log = log.lock();
        if frame.keyframe {
            log.keyframes += 1;
            log.keyframe_bytes += frame.data.len() as u64;
        }
        if frame.recovery {
            log.recovery_frames += 1;
            log.recovery_bytes += frame.data.len() as u64;
        }
        if let Some((at, before)) = ended.filter(|_| log.losses.len() < RecoveryLog::KEPT) {
            let ms = |t: Instant| now.saturating_duration_since(t).as_secs_f32() * 1000.0;
            log.losses.push(LossEvent {
                resume_ms: ms(at),
                freeze_ms: before.map_or(0.0, ms),
                keyframe: frame.keyframe,
                bytes: frame.data.len(),
            });
        }
    }
}

/// Test knob: `LATCH_TEST_VIDEO_LOSS=<percent>[:<burst>]` drops that share
/// of the host's video datagrams on arrival, `burst` in a row (default 1),
/// so loss recovery can be measured on a clean network. Seeded, so runs
/// compare.
struct TestLoss {
    chance: f64,
    burst: u32,
    left: u32,
    seed: u64,
}

impl TestLoss {
    fn from_env() -> Option<Self> {
        let value = std::env::var("LATCH_TEST_VIDEO_LOSS").ok()?;
        let (percent, burst) = value.split_once(':').unwrap_or((&value, "1"));
        let percent: f64 = percent.trim().parse().ok()?;
        let burst: u32 = burst.trim().parse().ok().filter(|&b| b > 0)?;
        (percent > 0.0).then(|| Self {
            // A burst starts this often, so the share dropped is `percent`.
            chance: percent / 100.0 / f64::from(burst),
            burst,
            left: 0,
            seed: 0x9e37_79b9_7f4a_7c15,
        })
    }

    fn drops(&mut self) -> bool {
        if self.left > 0 {
            self.left -= 1;
            return true;
        }
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        let draw = (self.seed >> 11) as f64 / (1u64 << 53) as f64;
        if draw < self.chance {
            self.left = self.burst - 1;
            return true;
        }
        false
    }
}

/// Test knob: `LATCH_TEST_NO_RECOVERY=1` asks for keyframes after a loss,
/// as viewers before reference invalidation did.
fn recovery_wanted() -> bool {
    std::env::var_os("LATCH_TEST_NO_RECOVERY").is_none()
}

#[derive(Default)]
struct VideoHealth {
    connected_at: Option<Instant>,
    last_frame: Option<Instant>,
    last_encoded: Option<Instant>,
    black_since: Option<Instant>,
    last_error: Option<String>,
}

impl VideoHealth {
    fn frame(&mut self, now: Instant, black: bool) {
        self.last_frame = Some(now);
        self.last_error = None;
        if black {
            self.black_since.get_or_insert(now);
        } else {
            self.black_since = None;
        }
    }

    fn network_stalled(&self, accepted: Instant, now: Instant, fps: u32, rtt: Duration) -> bool {
        let grace = if self.last_encoded.is_some() {
            Duration::from_millis(700)
        } else {
            Duration::from_secs(1)
        }
        .max(rtt * 2 + Duration::from_secs_f64(2.0 / f64::from(fps.max(1))));
        now.saturating_duration_since(self.last_encoded.unwrap_or(accepted)) >= grace
    }

    fn stalled(&self, now: Instant) -> bool {
        self.last_frame
            .is_some_and(|last| now.saturating_duration_since(last) >= MEDIA_STALL_TIMEOUT)
    }

    fn stall_message(&self) -> &'static str {
        if self.last_encoded > self.last_frame {
            "Video is arriving, but decoding stopped producing pictures. Reconnecting…"
        } else {
            "Video stopped arriving from the PC, including idle frames. Reconnecting…"
        }
    }

    fn problem(&self, now: Instant) -> Option<String> {
        let connected = self.connected_at?;
        if now.duration_since(self.last_frame.unwrap_or(connected)) >= Duration::from_secs(5) {
            return Some(if let Some(error) = &self.last_error {
                format!("Video cannot be decoded: {error}. Try restarting the stream or selecting H.264 in Settings.")
            } else if self.last_frame.is_some() {
                self.stall_message().into()
            } else {
                "Connected, but no video has arrived from the PC. Check its display, or restart the stream.".into()
            });
        }
        if self
            .black_since
            .is_some_and(|since| now.duration_since(since) >= Duration::from_secs(5))
        {
            return Some("The PC is sending a black picture: the connection and the video are healthy, but every frame is blank. Asking the PC why…".into());
        }
        None
    }
}

/// What the decode thread adds up between two stats updates.
#[derive(Default)]
struct DecodeWindow {
    frames: u32,
    decode_us: u64,
    samples_us: Vec<u64>,
    queue_us: u64,
    host_tenths: u64,
    assembly_us: u64,
}

/// What input needs to reach the host.
struct Link {
    udp: UdpSocket,
    host: SocketAddr,
    relay: Arc<RelayRoute>,
    sender: InputSender,
    input_progress: Option<Instant>,
    input_failed: bool,
    pads: PadSender,
    buf: Vec<u8>,
}

impl Link {
    fn flush(&mut self, now: Instant) {
        self.sender.set_datagram_size(self.relay.datagram_size());
        if self
            .input_progress
            .is_some_and(|since| now.saturating_duration_since(since) >= INPUT_ACK_TIMEOUT)
        {
            self.input_failed = true;
        }
        if self.input_failed {
            return;
        }
        if self.sender.poll(now, &mut self.buf)
            && routed_datagram(&self.relay, &self.udp, &self.buf, self.host).is_err()
        {
            self.input_failed = true;
        }
        if self.pads.poll(now, &mut self.buf)
            && routed_datagram(&self.relay, &self.udp, &self.buf, self.host).is_err()
        {
            self.input_failed = true;
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.sender
            .next_deadline()
            .into_iter()
            .chain(self.pads.next_deadline())
            .min()
    }
}

struct Inner {
    #[cfg(test)]
    pair_probe: Option<Arc<pair_interop::Probe>>,
    configured_relay: Mutex<Option<latch_relay::ClientConfig>>,
    relay: Mutex<Arc<RelayRoute>>,
    relay_messages: Mutex<VecDeque<(u64, Message)>>,
    /// This machine's microphone, while it is being sent.
    mic: Mutex<Option<crate::mic::Mic>>,
    events: Sender<Event>,
    wake: Box<dyn Fn() + Send + Sync>,
    frames: Arc<FrameSlot>,
    stats: Mutex<Stats>,
    recovery: Mutex<RecoveryLog>,
    /// Persists across the receive thread's periodic player description.
    host_audio_problem: Mutex<String>,
    video_health: Mutex<VideoHealth>,
    decode: Mutex<DecodeWindow>,
    link: Mutex<Option<Link>>,
    /// Frames waiting for the decoder, and whether it must skip to a
    /// keyframe.
    queue: Mutex<DecodeQueue>,
    queue_cv: Condvar,
    /// The TCP connection, so `stop` can unblock its reader.
    tcp: Mutex<Option<TcpStream>>,
    epoch: Instant,
    /// When anything last came from the host, µs since `epoch`.
    heard_us: AtomicU64,
    udp_heard_us: AtomicU64,
    udp_video_us: AtomicU64,
    mtu: Mutex<MtuProbe>,
    /// Video packets the network lost in the last second, rebuilt or not,
    /// in thousandths of a percent: what the host sizes its FEC by.
    feedback: Mutex<Report>,
    feedback_revision: AtomicU64,
    /// When the decoder last published a picture, µs since `epoch`.
    published_us: AtomicU64,
    /// Frames thrown away before decoding since the last stats window.
    dropped: AtomicU64,
    connected: AtomicBool,
    /// The viewer has been told the stream is up; a renegotiated attempt
    /// does not tell it again.
    announced: AtomicBool,
    /// The user's stop.
    stop: AtomicBool,
    /// This attempt at the stream is over: stopped, or given up for
    /// another codec.
    attempt_over: AtomicBool,
    /// Which attempt this is; a decode thread left behind in the OS ends
    /// when it comes back to a later one.
    attempt: AtomicU64,
    /// A codec this machine failed to decode, and why: the session asks
    /// the host again without it.
    renegotiate: Mutex<Option<(Codec, String, video::FailureKind)>>,
    finished: AtomicBool,
    audio_gain: Arc<AtomicU32>,
    done: Mutex<bool>,
    done_cv: Condvar,
    cursor_supported: AtomicBool,
    key_positions: AtomicBool,
    cursor_state: Mutex<Option<CursorState>>,
    control_writer: Mutex<Option<TcpStream>>,
    /// Gamepad slots the host takes; 0 until it accepts, or if it takes none.
    pad_slots: AtomicU32,
    pad_problem: Mutex<String>,
    pad_feedback: Mutex<Option<FeedbackFn>>,
    /// Pads' newest physical states, retained across connection/route changes.
    /// Locked after `link`, never before.
    pending_pads: Mutex<[Option<(PadKind, PadState)>; latch_proto::gamepad::MAX_PADS]>,
}

#[derive(Default)]
struct DecodeLoad {
    samples: VecDeque<Duration>,
    reported: bool,
}
impl DecodeLoad {
    fn sample(&mut self, service: Duration, budget: Duration) -> Option<u32> {
        self.samples.push_back(service);
        if self.samples.len() > 60 {
            self.samples.pop_front();
        }
        if self.reported || self.samples.len() < 60 {
            return None;
        }
        let mean = self.samples.iter().sum::<Duration>() / 60;
        if mean > budget.mul_f32(1.1) {
            self.reported = true;
            return Some((1.0 / mean.as_secs_f64()).floor().max(1.0) as u32);
        }
        None
    }
}

#[derive(Default)]
struct DecodeQueue {
    route_revision: u64,
    frames: VecDeque<(InFrame, Instant)>,
    want_keyframe: bool,
}

impl DecodeQueue {
    fn expired(&self, now: Instant, max_age: Duration) -> bool {
        self.frames
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= max_age)
    }

    fn restart_at_keyframe(&mut self, now: Instant, max_age: Duration, dropped: &AtomicU64) {
        let len = self.frames.len();
        let discard = self
            .frames
            .iter()
            .rposition(|(frame, at)| frame.keyframe && now.saturating_duration_since(*at) < max_age)
            .filter(|&start| len - start <= DECODE_QUEUE)
            .unwrap_or(len);
        tracing::warn!(discard, "the decoder fell behind; restarting at a keyframe");
        self.frames.drain(..discard);
        self.want_keyframe = self.frames.is_empty();
        dropped.fetch_add(discard as u64, Ordering::Relaxed);
    }
}

impl Inner {
    fn new(
        events: Sender<Event>,
        frames: Arc<FrameSlot>,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            configured_relay: Mutex::new(None),
            #[cfg(test)]
            pair_probe: None,
            relay: Mutex::new(Arc::new(RelayRoute::new(
                0,
                latch_relay::Role::Viewer,
                None,
            ))),
            relay_messages: Mutex::new(VecDeque::new()),
            events,
            wake,
            frames,
            stats: Mutex::new(Stats::default()),
            recovery: Mutex::default(),
            host_audio_problem: Mutex::new(String::new()),
            mic: Mutex::new(None),
            video_health: Mutex::new(VideoHealth::default()),
            decode: Mutex::new(DecodeWindow::default()),
            link: Mutex::new(None),
            queue: Mutex::new(DecodeQueue::default()),
            queue_cv: Condvar::new(),
            tcp: Mutex::new(None),
            epoch: Instant::now(),
            heard_us: AtomicU64::new(0),
            udp_heard_us: AtomicU64::new(0),
            udp_video_us: AtomicU64::new(0),
            mtu: Mutex::new(MtuProbe::new(Instant::now())),
            feedback: Mutex::new(Report::default()),
            feedback_revision: AtomicU64::new(0),
            published_us: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            connected: AtomicBool::new(false),
            announced: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            attempt_over: AtomicBool::new(false),
            attempt: AtomicU64::new(0),
            renegotiate: Mutex::new(None),
            finished: AtomicBool::new(false),
            audio_gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
            cursor_supported: AtomicBool::new(false),
            key_positions: AtomicBool::new(false),
            cursor_state: Mutex::new(None),
            control_writer: Mutex::new(None),
            pad_slots: AtomicU32::new(0),
            pad_problem: Mutex::new(String::new()),
            pad_feedback: Mutex::new(None),
            pending_pads: Mutex::new([None; latch_proto::gamepad::MAX_PADS]),
        }
    }

    fn trace_stage(&self, stage: &'static str) {
        tracing::debug!(
            stream = ?self.epoch,
            elapsed_ms = self.epoch.elapsed().as_millis(),
            stage,
            "stream lifecycle progress"
        );
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
        (self.wake)();
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn heard(&self) {
        self.heard_us.store(self.now_us(), Ordering::Relaxed);
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.attempt_over.load(Ordering::Acquire)
    }

    fn finish(&self) {
        self.finished.store(true, Ordering::Release);
        *self.done.lock() = true;
        self.done_cv.notify_all();
        (self.wake)();
    }
}

pub struct Session {
    inner: Arc<Inner>,
}

/// The keyboard-and-mouse side of a session, cheap to clone and safe to
/// use from any thread: a worker that has to type on the PC after a
/// network round trip holds one of these instead of the session.
#[derive(Clone)]
pub struct Input {
    inner: Arc<Inner>,
}

impl Input {
    pub fn connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
    }

    fn send(&self, event: InputEvent) {
        if !self.connected() {
            return;
        }
        if let Some(link) = self.inner.link.lock().as_mut() {
            if link.input_failed || self.inner.stopping() {
                return;
            }
            // UTF-8 splitting can leave up to three bytes unused in each
            // MAX_TEXT chunk. Reserve that upper bound before allocating.
            let count = match &event {
                InputEvent::Text(text) => text.len().div_ceil(latch_proto::input::MAX_TEXT - 3),
                _ => 1,
            };
            if count > MAX_PENDING_INPUT.saturating_sub(link.sender.unacked()) {
                link.input_failed = true;
                return;
            }
            let now = Instant::now();
            link.input_progress.get_or_insert(now);
            link.sender.push(event);
            link.flush(now);
        }
    }

    pub fn mouse_move(&self, dx: i16, dy: i16) {
        if dx != 0 || dy != 0 {
            self.send(InputEvent::MouseMove { dx, dy });
        }
    }

    /// `x, y` in a `width × height` picture.
    pub fn mouse_position(&self, x: i16, y: i16, width: i16, height: i16) {
        let clamp = |v: i16| v.max(0) as u16;
        self.send(InputEvent::MousePosition {
            x: clamp(x),
            y: clamp(y),
            width: clamp(width).max(1),
            height: clamp(height).max(1),
        });
    }

    /// `button` is one of `crate::input::BUTTON_*`.
    pub fn mouse_button(&self, button: u8, down: bool) {
        self.send(InputEvent::MouseButton { button, down });
    }

    /// `vk` is a Windows virtual-key code, `modifiers` the
    /// `crate::input::MOD_*` bits held.
    pub fn key(&self, vk: i16, down: bool, modifiers: u8) {
        self.send(InputEvent::Key {
            vk: vk as u16,
            down,
            modifiers,
        });
    }

    pub fn text(&self, text: &str) {
        if !text.is_empty() {
            self.send(InputEvent::Text(text.to_string()));
        }
    }

    /// 120 per notch; up and right positive.
    pub fn scroll(&self, vertical: i16, horizontal: i16) {
        if vertical != 0 || horizontal != 0 {
            self.send(InputEvent::Scroll {
                vertical,
                horizontal,
            });
        }
    }

    /// Lets go of every key and button the host holds for this viewer.
    pub fn release_all(&self) {
        self.send(InputEvent::ReleaseAll);
    }

    /// Gamepad slots the host takes (0 while connecting, or when it takes
    /// none).
    pub fn pad_slots(&self) -> u8 {
        self.inner.pad_slots.load(Ordering::Acquire) as u8
    }

    /// The pad in `slot` looks like this now. Sent at once, then again until
    /// the host has it; before the host has accepted, kept until it has. A
    /// slot the host does not take is ignored.
    pub fn pad(&self, slot: u8, kind: PadKind, state: PadState) {
        self.set_pad(slot, Some((kind, state)));
    }

    /// The pad in `slot` went away.
    pub fn pad_gone(&self, slot: u8) {
        self.set_pad(slot, None);
    }

    fn set_pad(&self, slot: u8, pad: Option<(PadKind, PadState)>) {
        let mut link = self.inner.link.lock();
        if let Some(p) = self.inner.pending_pads.lock().get_mut(slot as usize) {
            *p = pad;
        }
        let Some(link) = link.as_mut() else {
            return;
        };
        if slot >= self.pad_slots() {
            return;
        }
        match pad {
            Some((kind, state)) => link.pads.update(slot, kind, state),
            None => link.pads.remove(slot),
        }
        link.flush(Instant::now());
    }
}

impl Session {
    pub fn start(
        server: Server,
        settings: Settings,
        frames: Arc<FrameSlot>,
        events: Sender<Event>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::start_with_relay(
            server,
            settings,
            frames,
            events,
            wake,
            relay_config(&control::RelaySettings::default()),
        )
    }

    pub fn start_with_relay(
        server: Server,
        settings: Settings,
        frames: Arc<FrameSlot>,
        events: Sender<Event>,
        wake: impl Fn() + Send + Sync + 'static,
        relay: Option<latch_relay::ClientConfig>,
    ) -> Self {
        let inner = Arc::new(Inner::new(events, frames, Box::new(wake)));
        *inner.configured_relay.lock() = relay;
        let worker = inner.clone();
        let spawned = std::thread::Builder::new()
            .name("stream".into())
            .spawn(move || {
                run(&worker, &server, &settings);
                worker.finish();
            });
        if let Err(e) = spawned {
            inner.emit(Event::Failed {
                stage: "starting".into(),
                message: format!("could not start the stream thread: {e}"),
            });
            inner.finish();
        }
        Self { inner }
    }

    pub fn connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
    }

    /// The session has ended and let go of everything.
    pub fn finished(&self) -> bool {
        self.inner.finished.load(Ordering::Acquire)
    }

    /// Whether the host agreed to stream cursor shapes and omit the host pointer.
    pub fn key_positions(&self) -> bool {
        self.inner.key_positions.load(Ordering::Acquire)
    }

    pub fn cursor_supported(&self) -> bool {
        self.inner.cursor_supported.load(Ordering::Acquire)
    }

    /// The latest cursor shape and visibility received from the host, or None
    /// if cursor shapes are not supported or none have arrived yet.
    pub fn cursor(&self) -> Option<CursorState> {
        if !self.inner.cursor_supported.load(Ordering::Acquire) {
            return None;
        }
        self.inner.cursor_state.lock().clone()
    }

    /// Tell the host whether to draw the cursor into its video stream.
    pub fn draw_cursor(&self, draw: bool) {
        let _ = send_control(
            &self.inner,
            &Message::DrawCursor(latch_proto::control::DrawCursor { draw }),
        );
    }

    /// Ends the session; returns at once. [`Session::finished`] says when
    /// it is over.
    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
        if let Some(tcp) = self.inner.tcp.lock().as_ref() {
            let _ = tcp.shutdown(Shutdown::Both);
        }
        self.inner.queue_cv.notify_all();
    }

    pub fn media_path(&self) -> MediaPathState {
        self.inner.relay.lock().display_path_state()
    }

    pub fn set_udp_path(&self, kind: UdpPath) {
        self.inner.relay.lock().set_udp_path(kind);
    }

    pub fn relay_active(&self) -> bool {
        self.inner.relay.lock().active()
    }

    pub fn relay_connection_info(&self) -> Option<latch_relay::ConnectionInfo> {
        self.inner.relay.lock().connection_info()
    }

    pub fn network_status(&self) -> crate::network::NetworkStatus {
        self.inner.relay.lock().network_status()
    }

    pub fn stats(&self) -> Stats {
        let mut stats = self.inner.stats.lock().clone();
        stats.video_problem = self.inner.video_health.lock().problem(Instant::now());
        stats
    }

    /// Every loss so far and how it ended.
    pub fn recovery_log(&self) -> RecoveryLog {
        self.inner.recovery.lock().clone()
    }

    /// When the newest picture was published to the [`FrameSlot`]: the
    /// renderer takes how long it waited from this.
    pub fn published_at(&self) -> Option<Instant> {
        match self.inner.published_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(self.inner.epoch + Duration::from_micros(us)),
        }
    }

    pub fn set_volume(&self, gain: f32) {
        self.inner
            .audio_gain
            .store(gain.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.inner.audio_gain.load(Ordering::Relaxed))
    }

    pub fn input(&self) -> Input {
        Input {
            inner: self.inner.clone(),
        }
    }

    /// Why the host takes no gamepads, once it has said so.
    pub fn pad_problem(&self) -> String {
        self.inner.pad_problem.lock().clone()
    }

    /// Where the host's rumble and lights go, from the receive thread.
    pub fn on_pad_feedback(&self, f: impl Fn(u8, Feedback) + Send + Sync + 'static) {
        *self.inner.pad_feedback.lock() = Some(Box::new(f));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The codecs to offer, best first.
fn offer(settings: &Settings) -> Vec<Codec> {
    video::decodable()
        .into_iter()
        .filter(|&c| {
            (settings.hevc || c != Codec::Hevc)
                && (settings.av1 || c != Codec::Av1)
                && video::decodable_at(c, settings.width, settings.height)
        })
        .collect()
}

// Host error strings can contain command output, paths and connection
// details. Only recognize the fixed desktop notice and known codec names.
fn refusal(status: u16, body: &str) -> String {
    if status == 503
        && serde_json::from_str::<serde_json::Value>(body)
            .is_ok_and(|value| value["error"] == control::end::DESKTOP_UNAVAILABLE)
    {
        return control::end::DESKTOP_UNAVAILABLE.into();
    }
    if status == 406 {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
            if let Some(codecs) = value["error"]
                .as_str()
                .and_then(|e| e.strip_prefix("this host encodes "))
            {
                let names = codecs
                    .strip_suffix(", which the viewer cannot decode")
                    .unwrap_or(codecs);
                if names.len() <= 48
                    && names
                        .split(", ")
                        .all(|c| matches!(c, "HEVC" | "AV1" | "H.264 High" | "H.264 Baseline"))
                {
                    return format!("this host encodes {codecs}");
                }
            }
        }
    }
    let hint = match status {
        401 | 403 => "check Tailscale access and the host's Sharing settings",
        406 => "choose Auto under video codec and try again",
        426 => "update Latch on both machines",
        429 | 503 => "wait for the previous stream to close and try again",
        _ => return format!("the host answered HTTP {status}"),
    };
    format!("the host answered HTTP {status}. {hint}")
}

const INVALID_CONTROL: &str =
    "The host sent an invalid stream control message. Update Latch on both machines and reconnect.";

fn host_end(code: u32, connected: bool) -> &'static str {
    use control::end;
    match code {
        end::TAKEN_OVER => "Another device is watching this host.",
        end::HOST_STOPPING => "Sharing stopped on the host. Start sharing there before reconnecting.",
        end::CAPTURE_FAILED if !connected => "Screen capture failed before media arrived. Check the selected display and screen recording permission on the host.",
        end::CAPTURE_FAILED => "Screen capture stopped. Check the selected display on the host.",
        end::ENCODER_FAILED => "The host couldn't encode video. Try H.264 or a lower resolution.",
        end::VIEWER_SILENT | end::TRANSPORT_FAILED => "The connection was interrupted. Check that both machines are online in Tailscale.",
        _ => "The host ended the stream.",
    }
}

/// The stream, asked for again without a codec whose decoder failed here,
/// down to H.264 Constrained Baseline, which `latch-codec` always decodes.
fn run(inner: &Arc<Inner>, server: &Server, settings: &Settings) {
    let mut excluded = Vec::new();
    loop {
        attempt(inner, server, settings, &excluded);
        let Some((codec, why, kind)) = inner.renegotiate.lock().take() else {
            return;
        };
        if inner.stop.load(Ordering::Acquire) {
            return;
        }
        excluded.push(codec);
        video::decoder_failed_for(SocketAddr::new(server.address, server.port), codec, kind);
        let codec = match codec {
            Codec::H264High => "H.264 High",
            other => other.name(),
        };
        tracing::warn!(codec, ?kind, "decoder failed, retrying without this codec");
        inner.emit(Event::Notice(format!(
            "This computer could not decode {codec} ({why}), so the stream starts again without it."
        )));
        inner.attempt.fetch_add(1, Ordering::AcqRel);
        *inner.queue.lock() = DecodeQueue::default();
        *inner.video_health.lock() = VideoHealth::default();
        inner.attempt_over.store(false, Ordering::Release);
    }
}

fn session_decoder(
    inner: &Arc<Inner>,
    accept: &control::Accept,
) -> anyhow::Result<Box<dyn Decoder>> {
    #[cfg(test)]
    if let Some(probe) = &inner.pair_probe {
        return video::pair_decoder(probe.native, accept.width, accept.height);
    }
    let decoder =
        video::new_decoder_for_color(accept.codec, accept.width, accept.height, accept.color)?;
    #[cfg(windows)]
    let decoder = {
        let mut decoder = decoder;
        let session = Arc::downgrade(inner);
        decoder.set_input_pending(Arc::new(move || {
            session
                .upgrade()
                .is_some_and(|inner| inner.queue.try_lock().is_some_and(|q| !q.frames.is_empty()))
        }));
        decoder
    };
    let _ = inner;
    Ok(decoder)
}

/// One request for the stream, and the stream until it ends.
fn attempt(inner: &Arc<Inner>, server: &Server, settings: &Settings, excluded: &[Codec]) {
    if inner.stopping() {
        return;
    }
    let fail = |stage: &str, message: String| {
        if !inner.stopping() {
            inner.emit(Event::Failed {
                stage: stage.into(),
                message,
            });
        }
    };
    inner.emit(Event::Stage("Asking for the stream…".into()));
    let bind: SocketAddr = if server.address.is_ipv6() {
        "[::]:0".parse().expect("address")
    } else {
        "0.0.0.0:0".parse().expect("address")
    };
    let udp = match UdpSocket::bind(bind) {
        Ok(u) => u,
        Err(e) => return fail("connecting", format!("no UDP socket for the picture: {e}")),
    };
    match latch_proto::transport::configure_socket(&udp, 8 * 1024 * 1024, 8 * 1024 * 1024) {
        Ok(buffers) => {
            tracing::info!(send_bytes = buffers.send, receive_bytes = buffers.receive, "viewer UDP buffers (requested 8388608/8388608; Linux may cap at net.core.wmem_max/rmem_max)");
            let mut stats = inner.stats.lock();
            stats.socket_send_bytes = buffers.send;
            stats.socket_receive_bytes = buffers.receive;
        }
        Err(e) => return fail("connecting", format!("cannot configure media buffers: {e}")),
    }
    let udp_port = udp.local_addr().map(|a| a.port()).unwrap_or(0);
    inner.trace_stage("querying codecs");
    let codecs: Vec<_> = offer(settings)
        .into_iter()
        .filter(|&c| {
            !excluded.contains(&c)
                && video::decoder_available_for(SocketAddr::new(server.address, server.port), c)
        })
        .collect();
    let audio_channels = match settings.audio.then(crate::audio::output_channels) {
        Some(n) if n > 2 => n,
        _ => 0,
    };
    #[cfg(test)]
    let audio_channels = inner
        .pair_probe
        .as_ref()
        .map_or(audio_channels, |probe| probe.channels);
    let color = video::decoder_color(settings.color, settings.width, settings.height);
    let request = StreamRequest {
        media_path_policy: true,
        key_positions: true,
        startup_timeout_secs: START_TIMEOUT.as_secs() as u32,
        relay: inner.configured_relay.lock().is_some(),
        prefer_color: settings.prefer_color,
        color,
        protocol: latch_proto::PROTOCOL,
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
        bitrate_kbps: settings.bitrate_kbps,
        codecs: codecs.clone(),
        udp_port,
        audio: settings.audio,
        name: settings.name.clone(),
        cursor: settings.cursor,
        gamepads: settings.gamepads,
        reference_invalidation: recovery_wanted(),
        mic: settings.mic,
        probe_trains: true,
        display: settings.display.clone(),
        // 5.1 or 7.1 when this machine's speakers have them; stereo is the
        // field's absence, which every host understands.
        audio_channels,
    };
    inner.trace_stage("codecs ready");
    let body = serde_json::to_vec(&request).unwrap_or_default();
    let host = SocketAddr::new(server.address, server.port);
    // Both clones belong to this attempt. A failed handshake can leave the
    // Session alive indefinitely behind the viewer's reconnect overlay.
    struct ControlHandles<'a>(&'a Inner);
    impl Drop for ControlHandles<'_> {
        fn drop(&mut self) {
            self.0.control_writer.lock().take();
            self.0.tcp.lock().take();
        }
    }
    let handles = ControlHandles(inner);
    let mut tcp = match latch_core::http::upgrade_cancellable(
        host,
        control::PATH,
        control::UPGRADE,
        &body,
        START_TIMEOUT,
        |stream| {
            *inner.tcp.lock() = Some(stream.try_clone()?);
            Ok(())
        },
        || inner.stopping(),
    ) {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(reply)) => {
            return fail(
                if matches!(reply.status, 408 | 429 | 500..=599) {
                    "connecting"
                } else {
                    "starting"
                },
                if reply.status == 404 {
                    "the host runs a Latch older than 5.0 and needs updating".into()
                } else {
                    refusal(reply.status, &reply.body)
                },
            )
        }
        Err(e) => {
            if inner.stopping() {
                return;
            }
            return fail("connecting", format!("{e:#}"));
        }
    };
    inner.trace_stage("control upgraded");
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(START_TIMEOUT));
    if tcp.set_write_timeout(Some(CONTROL_WRITE_TIMEOUT)).is_err() {
        return fail("connecting", "could not bound stream control writes".into());
    }
    let writer = match tcp.try_clone() {
        Ok(writer) => writer,
        Err(_) => {
            return fail(
                "connecting",
                "could not open the stream control writer".into(),
            )
        }
    };
    *inner.control_writer.lock() = Some(writer);
    if inner.stopping() {
        let _ = tcp.shutdown(Shutdown::Both);
        return;
    }
    let accept = match control::read_message(&mut tcp) {
        Ok(Message::Accept(a)) => a,
        Ok(Message::End(e)) => {
            if e.code == control::end::TRANSPORT_FAILED
                && e.message == control::end::DESKTOP_UNAVAILABLE
            {
                return fail("connecting", control::end::DESKTOP_UNAVAILABLE.into());
            }
            return fail(
                if e.code == control::end::TRANSPORT_FAILED {
                    "connecting"
                } else {
                    "starting"
                },
                host_end(e.code, false).into(),
            );
        }
        Ok(_) => return fail("protocol", INVALID_CONTROL.into()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return fail("protocol", INVALID_CONTROL.into())
        }
        Err(e) => {
            return fail(
                "connecting",
                format!("the host did not start the stream: {e}"),
            )
        }
    };
    inner.trace_stage("accept received");
    *inner.relay.lock() = Arc::new(RelayRoute::new(
        accept.session,
        latch_relay::Role::Viewer,
        accept
            .relay
            .then(|| inner.configured_relay.lock().clone())
            .flatten(),
    ));
    inner
        .relay
        .lock()
        .enable_policy(request.media_path_policy && accept.media_path_policy);
    inner.udp_heard_us.store(0, Ordering::Relaxed);
    inner.udp_video_us.store(0, Ordering::Relaxed);
    inner.relay_messages.lock().clear();
    inner
        .cursor_supported
        .store(accept.cursor, Ordering::Release);
    let pad_slots = accept.gamepads.min(latch_proto::gamepad::MAX_PADS as u8);
    inner.pad_slots.store(
        pad_slots as u32 * settings.gamepads as u32,
        Ordering::Release,
    );
    if settings.gamepads && pad_slots == 0 {
        *inner.pad_problem.lock() = if accept.gamepad_problem.is_empty() {
            "the host takes no gamepads".into()
        } else {
            accept.gamepad_problem.clone()
        };
    }
    let Some(token) = control::token_from_hex(&accept.token) else {
        return fail("starting", "the host sent a malformed session token".into());
    };
    if !valid_picture(accept.width, accept.height) {
        return fail(
            "starting",
            format!(
                "the host chose an unsupported picture size, {} × {}",
                accept.width, accept.height
            ),
        );
    }
    if !codecs.contains(&accept.codec) {
        return fail(
            "starting",
            format!("the host chose {:?}, which was not offered", accept.codec),
        );
    }
    if !accept.color.supported()
        || (accept.color.bit_depth == 10 && !color.ten_bit)
        || (accept.color.is_hdr() && (!color.hdr || color.peak_nits == 0))
    {
        return fail("starting", "host selected unoffered colour format".into());
    }
    inner.trace_stage("opening decoder");
    let decoder = match session_decoder(inner, &accept) {
        Ok(d) => d,
        Err(e) if accept.codec != Codec::H264Baseline => {
            *inner.renegotiate.lock() =
                Some((accept.codec, format!("{e:#}"), video::FailureKind::Open));
            let _ = tcp.shutdown(Shutdown::Both);
            return;
        }
        Err(e) => return fail("decoding", format!("{e:#}")),
    };
    inner.trace_stage("decoder ready");
    {
        let mut stats = inner.stats.lock();
        stats.width = accept.width;
        stats.height = accept.height;
        stats.decoder = decoder.name();
        stats.encoder = accept.encoder.clone();
        stats.codec = accept.codec.name();
        stats.color = accept.color;
        stats.frame_budget_ms = 1000.0 / accept.fps.max(1) as f32;
        if accept.audio.is_none() && settings.audio {
            stats.audio = if accept.audio_problem.is_empty() {
                "no sound from the host".into()
            } else {
                format!("no sound from the host: {}", accept.audio_problem)
            };
        }
    }
    inner
        .key_positions
        .store(accept.key_positions, Ordering::Release);
    let player = accept.audio.as_ref().and_then(|a| {
        #[cfg(test)]
        if inner.pair_probe.is_some() {
            return None;
        }
        match Player::with_gain(
            a.rate,
            a.channels as usize,
            a.frame_samples as usize,
            inner.audio_gain.clone(),
        ) {
            Ok(p) => Some(p),
            Err(e) => {
                inner.emit(Event::NoAudio(format!("{e:#}")));
                None
            }
        }
    });
    let media = SocketAddr::new(server.address, server.port);
    let send_udp = match udp.try_clone() {
        Ok(u) => u,
        Err(e) => return fail("connecting", format!("{e}")),
    };
    {
        let mut link = Link {
            udp: send_udp,
            host: media,
            relay: inner.relay.lock().clone(),
            sender: InputSender::new(accept.session).with_key_positions(accept.key_positions),
            input_progress: None,
            input_failed: false,
            pads: PadSender::new(accept.session),
            buf: Vec::with_capacity(latch_proto::MAX_DATAGRAM),
        };
        let taken = inner.pad_slots.load(Ordering::Acquire);
        let mut guard = inner.link.lock();
        let pending = *inner.pending_pads.lock();
        for (slot, pad) in pending.into_iter().enumerate() {
            if let Some((kind, state)) = pad.filter(|_| (slot as u32) < taken) {
                link.pads.update(slot as u8, kind, state);
            }
        }
        link.flush(Instant::now());
        *guard = Some(link);
    }
    if settings.mic {
        let started = match (&accept.mic, udp.try_clone()) {
            (Some(format), Ok(udp)) => crate::mic::Mic::start_routed(
                format,
                accept.session,
                udp,
                media,
                inner.relay.lock().clone(),
            )
            .map_err(|e| format!("{e:#}")),
            (Some(_), Err(e)) => Err(e.to_string()),
            (None, _) if accept.mic_problem.is_empty() => {
                Err("the host does not take a microphone".into())
            }
            (None, _) => Err(format!("the host cannot play it: {}", accept.mic_problem)),
        };
        match started {
            Ok(mic) => *inner.mic.lock() = Some(mic),
            Err(why) => inner.stats.lock().mic = format!("microphone not sent: {why}"),
        }
    }
    inner.heard();
    let receiver = {
        let inner = inner.clone();
        let accept = accept.clone();
        Worker::spawn("stream-receive", move || {
            receive(&inner, udp, media, &accept, token, player)
        })
    };
    let decoding = {
        let inner = inner.clone();
        let (codec, color) = (accept.codec, accept.color);
        Worker::spawn("stream-decode", move || {
            decode(&inner, decoder, codec, color)
        })
    };
    inner.trace_stage("workers started");
    let outcome = control_loop(inner, &mut tcp, &accept);
    tracing::debug!(
        stream = ?inner.epoch,
        elapsed_ms = inner.epoch.elapsed().as_millis(),
        stopped = matches!(outcome, Outcome::Stopped),
        "stream control ended"
    );
    inner.mic.lock().take();
    inner.relay.lock().shutdown();
    inner.attempt_over.store(true, Ordering::Release);
    inner.connected.store(false, Ordering::Release);
    inner.queue_cv.notify_all();
    let _ = tcp.shutdown(Shutdown::Both);
    // After the host's FIN macOS refuses that shutdown: only closing every
    // handle sends ours, which lets the host finish without waiting.
    drop(handles);
    drop(tcp);
    inner.trace_stage("joining receiver");
    if let Ok(r) = receiver {
        if !r.join_within(RECEIVER_STOP) {
            tracing::warn!(
                "the receiver did not return within {RECEIVER_STOP:?}; leaving it behind"
            );
        }
    }
    inner.trace_stage("joining decoder");
    if let Ok(d) = decoding {
        if !d.join_within(DECODER_STOP) {
            tracing::warn!("the decoder did not return within {DECODER_STOP:?}; leaving it behind");
        }
    }
    *inner.link.lock() = None;
    inner.trace_stage("publishing boundary");
    if let Some(event) = outcome.event() {
        inner.emit(event);
    }
}

/// A thread that can be waited for with a time limit.
struct Worker {
    handle: std::thread::JoinHandle<()>,
    exited: mpsc::Receiver<()>,
}

impl Worker {
    fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<Self> {
        let (alive, exited) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // Dropped when `f` returns or panics.
                let _alive: Sender<()> = alive;
                f()
            })?;
        Ok(Self { handle, exited })
    }

    /// Joins the thread if it ends within `limit`; otherwise leaves it to
    /// end by itself and returns false.
    fn join_within(self, limit: Duration) -> bool {
        if let Err(mpsc::RecvTimeoutError::Timeout) = self.exited.recv_timeout(limit) {
            return false;
        }
        let _ = self.handle.join();
        true
    }
}

#[derive(Debug)]
enum Outcome {
    /// This side stopped.
    Stopped,
    /// Never got going.
    Failed(String, String),
    /// Ended after it started.
    Ended(i32, String),
}

impl Outcome {
    fn event(self) -> Option<Event> {
        match self {
            Self::Stopped => None,
            Self::Failed(stage, message) => Some(Event::Failed { stage, message }),
            Self::Ended(code, message) => Some(Event::Terminated { code, message }),
        }
    }
}

/// The control connection: keepalives and reports out, notices and the end
/// in; and the clock that gives up on a silent host.
fn send_control(inner: &Inner, message: &Message) -> bool {
    let relay = inner.relay.lock().clone();
    match relay.send_control(message) {
        Ok(true) => return true,
        Err(_) => {
            relay.fail();
            return false;
        }
        Ok(false) => {}
    }
    send_tcp(inner, message)
}
fn send_tcp(inner: &Inner, message: &Message) -> bool {
    inner
        .control_writer
        .lock()
        .as_mut()
        .is_some_and(|writer| control::write_tcp(writer, message).is_ok())
}

fn relay_bandwidth_limited(stats: &Stats) -> bool {
    // FEC can conceal every missing frame while a UDP policer still forces
    // poor picture quality. Compare useful video with the encoder's reduced
    // target: a quiet desktop must not allocate a relay just for being small.
    busy_video(stats)
        && stats.wire_budget_kbps.saturating_mul(5) < stats.requested_bitrate_kbps.saturating_mul(3)
}

fn relay_fec_limited(stats: &Stats) -> bool {
    busy_video(stats)
        && stats.applied_bitrate_kbps.saturating_mul(5)
            < stats.requested_bitrate_kbps.saturating_mul(3)
}

fn busy_video(stats: &Stats) -> bool {
    stats.requested_bitrate_kbps >= 4000
        && stats.wire_budget_kbps > 0
        && stats.applied_bitrate_kbps > 0
        && stats.received_fps > 0.0
        && stats.mbps.is_finite()
        && (stats.mbps * 1000.0 >= stats.applied_bitrate_kbps as f32 * 0.75
            || !stats.application_limited)
}

fn udp_quality_recovered(stats: &Stats, report: &Report) -> bool {
    report.fps > 0.0
        && report.loss_pct < 3.0
        && report.frames_lost == 0
        && (!stats.udp_damage || !relay_bandwidth_limited(stats) && !relay_fec_limited(stats))
}

#[derive(Default)]
struct LegacyFallback {
    damage_since: Option<Instant>,
    bandwidth_since: Option<Instant>,
}
impl LegacyFallback {
    fn wanted(
        &mut self,
        now: Instant,
        picture_age: Duration,
        report: &Report,
        limited: bool,
    ) -> bool {
        if report.frames_lost > 0 || report.unrecovered_loss_pct.unwrap_or(0.0) > 1.0 {
            self.damage_since.get_or_insert(now);
        } else if report.fps > 0.0 {
            self.damage_since = None;
        }
        if limited {
            self.bandwidth_since.get_or_insert(now);
        } else {
            self.bandwidth_since = None;
        }
        picture_age >= Duration::from_secs(1)
            || self
                .damage_since
                .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(2))
            || self
                .bandwidth_since
                .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(5))
    }
}

fn control_loop(inner: &Arc<Inner>, tcp: &mut TcpStream, accept: &Accept) -> Outcome {
    control_loop_at(inner, tcp, accept, Instant::now)
}

fn control_loop_at(
    inner: &Arc<Inner>,
    tcp: &mut TcpStream,
    accept: &Accept,
    clock: impl FnMut() -> Instant,
) -> Outcome {
    control_loop_observed(inner, tcp, accept, clock, || {})
}

fn control_loop_observed(
    inner: &Arc<Inner>,
    tcp: &mut TcpStream,
    accept: &Accept,
    mut clock: impl FnMut() -> Instant,
    mut before_legacy_stats: impl FnMut(),
) -> Outcome {
    let (messages, inbox) = mpsc::sync_channel(128);
    let reader = tcp.try_clone().and_then(|mut reader| {
        reader.set_read_timeout(None)?;
        std::thread::Builder::new()
            .name("stream-control".into())
            .spawn(move || loop {
                // Preserve the order of a valid End followed by EOF. Never
                // carry parser diagnostics containing the peer's payload.
                let message = control::read_message(&mut reader).map_err(|e| e.kind());
                let done = message.is_err();
                if messages.send(message).is_err() || done {
                    return;
                }
            })
    });
    // Stop can shut down the socket during reader setup. Let the normal
    // stop path below finish silently, including during codec fallback.
    if reader.is_err() && !inner.stopping() {
        return Outcome::Failed(
            "connecting".into(),
            "could not start the stream control reader".into(),
        );
    }
    let accepted = clock();
    inner.trace_stage("control watchdogs armed");
    let mut last_diagnostic = accepted;
    let mut turns = 0u64;
    let mut startup_wait_started = accepted;
    let mut portal_since = None;
    let mut last_report = accepted;
    let mut last_keepalive = accepted;
    let mut policy = Policy::default();
    let mut feedback_revision = 0;
    let mut reason = None;
    let mut healthy_since = None;
    let mut notices = PathNotices::new(inner.relay.lock().path_state());
    let mut legacy = LegacyFallback::default();
    let mut last_network_status = crate::network::NetworkStatus::default();
    loop {
        turns += 1;
        if inner.stopping() {
            if let Some(w) = inner.control_writer.lock().as_mut() {
                let _ = control::write_tcp(
                    w,
                    &Message::End(control::End {
                        code: control::end::ENDED,
                        message: String::new(),
                    }),
                );
            }
            *inner.control_writer.lock() = None;
            return Outcome::Stopped;
        }
        let incoming = match inbox.try_recv() {
            Ok(message) => Ok(message),
            Err(mpsc::TryRecvError::Disconnected) => Err(mpsc::RecvTimeoutError::Disconnected),
            Err(mpsc::TryRecvError::Empty) => {
                let message = inner.relay_messages.lock().pop_front();
                message
                    .and_then(|(revision, message)| {
                        (revision == inner.relay.lock().revision()).then_some(message)
                    })
                    .map(|message| Ok(Ok(message)))
                    .unwrap_or_else(|| inbox.recv_timeout(Duration::from_millis(5)))
            }
        };
        let incoming = match incoming {
            Ok(Err(_)) if inner.stopping() => return Outcome::Stopped,
            Ok(Err(std::io::ErrorKind::InvalidData)) => {
                return Outcome::Failed("protocol".into(), INVALID_CONTROL.into());
            }
            Ok(Err(_)) => Err(mpsc::RecvTimeoutError::Disconnected),
            Ok(Ok(message)) => Ok(message),
            Err(e) => Err(e),
        };
        match incoming {
            Ok(Message::Path(message))
                if accept.media_path_policy && message.session == accept.session =>
            {
                match message.action {
                    control::PathAction::MtuProbe { serial } => {
                        inner.mtu.lock().start(serial, Instant::now())
                    }
                    control::PathAction::MtuApplied { datagram_size }
                        if (576..=1200).contains(&datagram_size) =>
                    {
                        inner
                            .relay
                            .lock()
                            .set_datagram_size(usize::from(datagram_size));
                    }
                    _ => {}
                }
            }
            Ok(Message::Relay(message)) if accept.relay => {
                if !inner
                    .relay
                    .lock()
                    .handle(message, |message| send_tcp(inner, message))
                {
                    return Outcome::Ended(-1, "The authorized control connection broke.".into());
                }
            }
            Ok(Message::End(e)) => {
                // The desktop can lock after Accept but before the first frame.
                if e.code == control::end::CAPTURE_FAILED
                    && e.message == control::end::DESKTOP_UNAVAILABLE
                {
                    return Outcome::Ended(e.code as i32, control::end::DESKTOP_UNAVAILABLE.into());
                }
                let connected = inner.connected.load(Ordering::Acquire);
                let message = host_end(e.code, connected).into();
                return if connected || e.code == control::end::TRANSPORT_FAILED {
                    Outcome::Ended(e.code as i32, message)
                } else {
                    Outcome::Failed("starting".into(), message)
                };
            }
            Ok(Message::Report(report)) => {
                inner.heard();
                let mut stats = inner.stats.lock();
                stats.applied_bitrate_kbps = report.applied_bitrate_kbps;
                stats.wire_budget_kbps = report.wire_budget_kbps;
                stats.application_limited = report.application_limited;
                stats.udp_damage = report.udp_damage;
                stats.requested_bitrate_kbps = report.requested_bitrate_kbps;
                stats.pacing_queue_ms = report.pacing_queue_ms;
                stats.send_errors = report.send_errors;
                stats.send_retries = report.send_retries;
                stats.host_socket_send_bytes = report.socket_send_bytes;
                stats.host_socket_receive_bytes = report.socket_receive_bytes;
            }
            Ok(Message::Cursor(c)) => {
                inner.heard();
                let mut state = inner.cursor_state.lock();
                let prev_shape = state.as_ref().and_then(|s| s.shape.clone());
                let shape = c.shape.map(Arc::new).or(prev_shape);
                *state = Some(CursorState {
                    visible: c.visible,
                    shape,
                });
                (inner.wake)();
            }
            Ok(Message::Notice(n)) => {
                inner.heard();
                match n.kind.as_str() {
                    "audio" => {
                        *inner.host_audio_problem.lock() = n.message.clone();
                        if !n.message.is_empty() {
                            inner.stats.lock().audio =
                                format!("no sound from the host: {}", n.message);
                        } else {
                            inner.stats.lock().audio.clear();
                        }
                    }
                    _ if !n.message.is_empty() => inner.emit(Event::Notice(n.message)),
                    _ => {}
                }
            }
            Ok(_) => inner.heard(),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if inner.stopping() {
                    return Outcome::Stopped;
                }
                return if inner.connected.load(Ordering::Acquire) {
                    Outcome::Ended(-1, "The connection to the host closed.".into())
                } else {
                    Outcome::Failed("connecting".into(), "the host closed the connection".into())
                };
            }
        }
        let now = clock();
        if now.saturating_duration_since(last_diagnostic) >= Duration::from_secs(1) {
            last_diagnostic = now;
            let health = inner.video_health.lock();
            tracing::debug!(stream = ?inner.epoch, turns,
                control_ms = now.saturating_duration_since(accepted).as_millis(),
                startup_remaining_ms = MEDIA_TIMEOUT.saturating_sub(now.saturating_duration_since(startup_wait_started)).as_millis(),
                stall_remaining_ms = ?health.last_frame.map(|at| MEDIA_STALL_TIMEOUT.saturating_sub(now.saturating_duration_since(at)).as_millis()),
                encoded_age_ms = ?health.last_encoded.map(|at| now.saturating_duration_since(at).as_millis()),
                connected = inner.connected.load(Ordering::Acquire),
                policy = accept.media_path_policy,
                "stream control watchdog progress");
        }
        let published = inner.published_us.load(Ordering::Relaxed);
        let relay = inner.relay.lock().clone();
        let wanted = if relay.policy_enabled() {
            let rtt = Duration::from_millis(u64::from(inner.stats.lock().rtt_ms));
            let path = relay.path_state();
            let mtu_settling = matches!(path.reason, PathReason::DatagramSize { .. })
                && now.saturating_duration_since(path.since) < Duration::from_secs(1).max(rtt * 2);
            let udp_seen = inner.udp_heard_us.load(Ordering::Relaxed);
            let blocked = udp_seen == 0
                && now.saturating_duration_since(accepted) >= Duration::from_millis(350).max(rtt);
            let stalled = inner
                .video_health
                .lock()
                .network_stalled(accepted, now, accept.fps, rtt);
            let video_progress = inner.udp_video_us.load(Ordering::Relaxed);
            let missing = stalled
                && (video_progress == 0
                    || inner.now_us().saturating_sub(video_progress)
                        >= 350_000u64.max(rtt.as_micros() as u64 * 2)
                    || inner.stats.lock().udp_damage);
            if relay.active() || mtu_settling {
                policy = Policy::default();
                reason = None;
                healthy_since = None;
            } else if inner.feedback_revision.load(Ordering::Acquire) != feedback_revision {
                feedback_revision = inner.feedback_revision.load(Ordering::Acquire);
                let stats = inner.stats.lock();
                let report = inner.feedback.lock().clone();
                let candidate = policy.observe(
                    now,
                    report.clone(),
                    relay_bandwidth_limited(&stats),
                    relay_fec_limited(&stats),
                    stats.wire_budget_kbps,
                    stats.udp_damage,
                );
                let recovered = udp_quality_recovered(&stats, &report);
                tracing::debug!(
                    feedback_ms = report.window_ms,
                    received_fps = report.fps,
                    raw_loss = report.loss_pct,
                    frames_lost = report.frames_lost,
                    wire_kbps = stats.wire_budget_kbps,
                    applied_kbps = stats.applied_bitrate_kbps,
                    application_limited = stats.application_limited,
                    udp_damage = stats.udp_damage,
                    quality_recovered = recovered,
                    ?candidate,
                    retained_reason = ?reason,
                    "media path policy feedback"
                );
                if candidate.is_some() {
                    reason = candidate;
                    healthy_since = None;
                } else if recovered {
                    let since = *healthy_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= rtt.max(Duration::from_millis(100)) {
                        reason = None;
                    }
                } else {
                    healthy_since = None;
                }
            }
            if blocked {
                relay.request_reason(PathReason::UdpBlocked);
            } else if let Some(reason) = reason.clone() {
                relay.request_reason(reason);
            } else if missing && !mtu_settling {
                relay.request_reason(PathReason::UdpStalled);
            }
            let current = relay.path_state();
            let recovering = matches!(
                current.reason,
                PathReason::RelayUnavailable(_) | PathReason::RelayRenewal
            ) && now.saturating_duration_since(current.since)
                >= Duration::from_millis(100).max(rtt + Duration::from_millis(150))
                && (published == 0
                    || inner.epoch + Duration::from_micros(published) < current.since);
            // A controller backing below a policer can temporarily forget its
            // damage while the first grant is still in flight. Finish that
            // preparation within its existing six-second negotiation bound,
            // then reassess the offer against current evidence before use.
            let preparing = relay.state.lock().phase == RelayPhase::Preparing;
            let finishing_preparation = preparing && {
                let stats = inner.stats.lock();
                relay_bandwidth_limited(&stats) || relay_fec_limited(&stats)
            };
            blocked
                || missing && !mtu_settling
                || reason.is_some()
                || recovering
                || finishing_preparation
        } else {
            let picture_age = if published == 0 {
                now.saturating_duration_since(accepted)
            } else {
                Duration::from_micros(inner.now_us().saturating_sub(published))
            };
            // The receiver holds stats while publishing feedback. Release
            // this snapshot before acquiring stats to avoid the reverse order.
            let report = inner.feedback.lock().clone();
            legacy.wanted(
                now,
                picture_age,
                &report,
                !relay.active() && {
                    // The test observer controls the competing receive-side
                    // stats lock without depending on scheduler timing.
                    before_legacy_stats();
                    let stats = inner.stats.lock();
                    relay_bandwidth_limited(&stats)
                        && stats.mbps * 1000.0 >= stats.applied_bitrate_kbps as f32 * 0.75
                },
            )
        };
        if !relay.maintain_at(now, wanted, |message| send_tcp(inner, message)) {
            return Outcome::Ended(
                control::end::TRANSPORT_FAILED as i32,
                "The stream transport failed. Reconnecting…".into(),
            );
        }
        if let Some(state) = notices.observe(relay.display_path_state(), now) {
            inner.emit(Event::PathChanged(state));
        }
        if accept.media_path_policy {
            let action = inner.mtu.lock().report(now);
            if let Some(action) = action {
                if !send_tcp(
                    inner,
                    &Message::Path(control::PathControl {
                        session: accept.session,
                        action,
                    }),
                ) {
                    return Outcome::Ended(-1, "The authorized control connection broke.".into());
                }
            }
        }
        if now - last_keepalive >= KEEPALIVE {
            last_keepalive = now;
            if (!send_control(inner, &Message::Keepalive) || !send_tcp(inner, &Message::Keepalive))
                && !inner.stopping()
            {
                return Outcome::Ended(
                    control::end::TRANSPORT_FAILED as i32,
                    "The connection to the host broke.".into(),
                );
            }
        }
        if now - last_report >= REPORT_EVERY {
            last_report = now;
            let report = inner.feedback.lock().clone();
            if !send_control(inner, &Message::Report(report)) && !inner.stopping() {
                return Outcome::Ended(
                    control::end::TRANSPORT_FAILED as i32,
                    "The connection to the host broke.".into(),
                );
            }
        }
        {
            let mut link = inner.link.lock();
            if let Some(link) = link.as_mut() {
                if link.input_failed
                    || link.input_progress.is_some_and(|since| {
                        now.saturating_duration_since(since) >= INPUT_ACK_TIMEOUT
                    })
                {
                    link.input_failed = true;
                    return Outcome::Ended(-1, "The PC stopped acknowledging input. Reconnecting to release held keys and buttons.".into());
                }
            }
        }
        let mut status = inner.relay.lock().network_status();
        let portal_reported = status.needs_sign_in;
        let media_arrived = inner.video_health.lock().last_encoded.is_some();
        status.media_arrived(media_arrived);
        if media_arrived {
            if let Some(config) = &inner.relay.lock().config {
                crate::network::media_received(config.endpoint.host());
            }
        }
        if status.recovered_from(&last_network_status) {
            // Network sign-in restarts the first-picture watchdog. UDP policy
            // keeps its session-start clock so this retry is not withdrawn on
            // the next turn as though UDP were still in its startup grace.
            startup_wait_started = now;
            inner.relay.lock().retry_after_network_change_at(now);
            status = inner.relay.lock().network_status();
            status.media_arrived(media_arrived);
        }
        if status != last_network_status {
            inner.emit(Event::Network(status.clone()));
            last_network_status = status.clone();
        }
        // Signing in can take longer than the first-picture watchdog. Keep the
        // authorized control session alive while the portal is confirmed captive.
        let waiting_for_sign_in = portal_reported && !media_arrived;
        if status.sign_in_timed_out(&mut portal_since, now) {
            return Outcome::Failed(
                "network".into(),
                "Latch still cannot reach the relay after network sign-in. Check that sign-in completed and ask the network administrator to allow the relay on port 443, then reconnect."
                    .into(),
            );
        }
        let health = inner.video_health.lock();
        if health.stalled(now) {
            return Outcome::Ended(-1, health.stall_message().into());
        }
        drop(health);
        if !waiting_for_sign_in
            && !inner.connected.load(Ordering::Acquire)
            && now.saturating_duration_since(startup_wait_started) >= MEDIA_TIMEOUT
        {
            if matches!(
                inner.relay.lock().failure(),
                Some(
                    latch_relay::Failure::TlsInterception { .. }
                        | latch_relay::Failure::TlsRejected
                        | latch_relay::Failure::ProxyAuthenticationRequired
                        | latch_relay::Failure::ProxyRefused { .. }
                )
            ) {
                if let Some(message) = status.messages.first() {
                    return Outcome::Failed("network".into(), message.clone());
                }
            }
            if inner.video_health.lock().last_encoded.is_some() {
                return Outcome::Failed(
                    "decoding".into(),
                    "The host is sending complete video frames, but this machine has not decoded a picture. Try H.264 or restart the stream.".into(),
                );
            }
            return Outcome::Failed(
                "connecting".into(),
                format!(
                    "the host started the stream, but no picture arrived: UDP port {} may be blocked between the two machines",
                    latch_core::CONTROL_PORT
                ),
            );
        }
        let silent = inner
            .now_us()
            .saturating_sub(inner.heard_us.load(Ordering::Relaxed));
        if silent >= SILENT.as_micros() as u64 {
            return Outcome::Ended(
                control::end::VIEWER_SILENT as i32,
                "The host stopped answering.".into(),
            );
        }
    }
}

fn receive_relay_control(inner: &Inner, revision: u64, bytes: &[u8]) {
    let relay = inner.relay.lock().clone();
    let mut source = bytes;
    match control::read_message(&mut source) {
        Ok(
            message @ (Message::Report(_)
            | Message::Keepalive
            | Message::Notice(_)
            | Message::Cursor(_)
            | Message::End(_)),
        ) if source.is_empty() => {
            let mut messages = inner.relay_messages.lock();
            if messages.len() >= 128 {
                relay.fail();
            } else {
                messages.push_back((revision, message));
            }
        }
        _ => relay.fail(),
    }
}

/// The receive thread: every datagram from the host, the hello and ping
/// timers, input resends and keyframe requests, and the statistics.
fn receive(
    inner: &Arc<Inner>,
    udp: UdpSocket,
    host: SocketAddr,
    accept: &Accept,
    token: [u8; 16],
    mut player: Option<Player>,
) {
    crate::priority::media_thread();
    let session = accept.session;
    // Readiness wakes immediately for datagrams on macOS, Linux and Windows;
    // socket receive timeouts round up to scheduler ticks on Windows.
    let Ok(mut poll) = mio::Poll::new() else {
        return;
    };
    if udp.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(clone) = udp.try_clone() else {
        return;
    };
    let mut ready_socket = mio::net::UdpSocket::from_std(clone);
    if poll
        .registry()
        .register(&mut ready_socket, mio::Token(0), mio::Interest::READABLE)
        .is_err()
    {
        return;
    }
    let mut events = mio::Events::with_capacity(4);
    let accepted = Instant::now();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let mut buf = vec![0u8; latch_proto::MAX_DATAGRAM + 1];
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let mut batch = latch_proto::transport::ReceiveBatch::default();
    let mut out = Vec::with_capacity(64);
    let mut reassembler = Reassembler::new(session);
    let mut audio_rx = accept.audio.as_ref().map_or_else(
        || AudioReceiver::new(session),
        |format| AudioReceiver::with_format(session, format.frame_samples, format.rate),
    );
    let mut keyframes = KeyframeRequests::new();
    let mut recovery = accept.reference_invalidation.then(Recovery::new);
    let mut losses = Losses::default();
    let mut test_loss = TestLoss::from_env();
    let mut feedback = LatestReceiver::new();
    let mut rtt = RttEstimator::new();
    let mut media_seen = false;
    let mut last_hello: Option<Instant> = None;
    let mut last_ping = Instant::now();
    let mut window_start = Instant::now();
    let mut throughput = Throughput::default();
    let mut arrivals = Arrivals::default();
    let mut window_base = reassembler.stats();
    let mut report_start = Instant::now();
    let mut report_base = window_base;
    let mut poor = false;
    let mut good_windows = 0u32;
    // The socket ran dry on the last pass, after which everything that had
    // arrived was handled: wait for the next datagram or timer.
    let relay = inner.relay.lock().clone();
    let mut route_revision = relay.revision();
    let mut audio_datagram_size = relay.audio_datagram_size();
    let mut relay_frames = 0u64;
    let mut relay_report_frames = 0u64;
    let mut last_relay_frame = None;
    let mut drained = false;
    let mut turns = 0u64;
    let mut route_changes = 0u64;
    let mut route_restarts = 0u64;
    let mut last_diagnostic = accepted;
    tracing::debug!(stream = ?inner.epoch, audio_player = player.is_some(), "stream receiver started");
    while !inner.stopping() {
        turns += 1;
        if accept.media_path_policy && audio_datagram_size != relay.audio_datagram_size() {
            audio_datagram_size = relay.audio_datagram_size();
            if let Some(format) = &accept.audio {
                let fits = latch_codec::audio::frame_samples_within(
                    format.channels as usize,
                    audio_datagram_size.min(1000) - 18,
                )
                .max(1);
                let base = (format.frame_samples as usize).max(1);
                audio_rx.set_packet_samples((base / base.div_ceil(fits)) as u32, format.rate);
            }
        }
        if route_revision != relay.revision() {
            route_changes += 1;
            route_revision = relay.revision();
            // Restore the UDP address immediately after relay teardown, even
            // when this session has never delivered a UDP Hello before.
            if !relay.active() {
                last_hello = None;
            }
            reassembler = Reassembler::new(session);
            rtt = RttEstimator::new();
            keyframes = KeyframeRequests::new();
            recovery = accept.reference_invalidation.then(Recovery::new);
            window_base = reassembler.stats();
            report_base = window_base;
            throughput = Throughput::default();
            relay_report_frames = relay_frames;
            last_relay_frame = None;
            if let Some(link) = inner.link.lock().as_mut() {
                for (slot, pad) in inner.pending_pads.lock().iter().enumerate() {
                    if let Some((kind, state)) = pad.filter(|_| slot < accept.gamepads as usize) {
                        // Refresh the whole pad snapshot for the new route,
                        // without accepting an old route's ACK.
                        link.pads.remove(slot as u8);
                        link.pads.update(slot as u8, kind, state);
                    }
                }
                link.flush(Instant::now());
            }
            let mut queue = inner.queue.lock();
            queue.frames.clear();
            queue.route_revision = route_revision;
            queue.want_keyframe = true;
        }
        for _ in 0..64 {
            match relay.poll() {
                Some((revision, latch_relay::Event::Frame(frame))) => {
                    if revision != relay.revision() {
                        continue;
                    }
                    inner.heard();
                    media_seen = true;
                    throughput.received += frame.data.len() as u64;
                    throughput.feedback_received += frame.data.len() as u64;
                    relay_frames += 1;
                    last_relay_frame = Some(frame.frame);
                    deliver_frame(
                        inner,
                        frame,
                        &mut throughput,
                        &mut arrivals,
                        &mut losses,
                        Instant::now(),
                    );
                }
                Some((revision, latch_relay::Event::Datagram(bytes))) => {
                    if revision != relay.revision() {
                        continue;
                    }
                    if let Ok(datagram) = wire::parse(&bytes) {
                        if datagram.session() == session {
                            inner.heard();
                            handle(
                                inner,
                                &datagram,
                                &udp,
                                host,
                                &mut out,
                                &mut reassembler,
                                &mut audio_rx,
                                &mut feedback,
                                &mut rtt,
                                &mut media_seen,
                                &mut throughput,
                                bytes.len(),
                            );
                        }
                    }
                }
                Some((revision, latch_relay::Event::Control(bytes))) => {
                    if revision != relay.revision() {
                        continue;
                    }
                    receive_relay_control(inner, revision, &bytes);
                }
                Some(_) => {}
                None => break,
            }
        }
        if drained {
            let now = Instant::now();
            let deadline = reassembler
                .next_deadline()
                .into_iter()
                .chain(audio_rx.next_deadline())
                .chain(inner.link.lock().as_ref().and_then(Link::next_deadline))
                .min()
                .unwrap_or(now + Duration::from_millis(20));
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(if relay.active() { 2 } else { 20 }));
            let _ = poll.poll(&mut events, Some(wait));
            drained = false;
        }
        let now = Instant::now();
        let hello_every = if media_seen { HELLO_SLOW } else { HELLO_FAST };
        if last_hello.is_none_or(|t| now - t >= hello_every) {
            wire::write_hello(&mut out, session, Some(&token));
            let _ = udp.send_to(&out, host);
            last_hello = Some(now);
        }
        if media_seen && now - last_ping >= PING_EVERY {
            wire::write_ping(&mut out, session, inner.now_us());
            let _ = routed_datagram(&relay, &udp, &out, host);
            last_ping = now;
        }
        if let Some(link) = inner.link.lock().as_mut() {
            link.flush(now);
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        match receive_ready(&ready_socket, &mut batch, &udp, |bytes, from| {
            if from.ip() == host.ip() {
                if let Ok(datagram) = wire::parse(bytes) {
                    if datagram.session() == session {
                        inner.udp_heard_us.store(inner.now_us(), Ordering::Relaxed);
                        if matches!(datagram, Datagram::Video { .. }) {
                            inner.udp_video_us.store(inner.now_us(), Ordering::Relaxed);
                        }
                        if accept.media_path_policy && inner.mtu.lock().observe(&datagram, now) {
                            return;
                        }
                        if relay.active() {
                            relay.observe_udp_probe(&datagram, Instant::now());
                            if let Datagram::Ping { time, .. } = datagram {
                                wire::write_pong(&mut out, session, time);
                                let _ = udp.send_to(&out, host);
                            }
                            return;
                        }
                        if matches!(datagram, Datagram::Video { .. })
                            && test_loss.as_mut().is_some_and(TestLoss::drops)
                        {
                            return;
                        }
                        if let (Datagram::RecoveryAck { ack, .. }, Some(r)) =
                            (&datagram, recovery.as_mut())
                        {
                            r.ack(*ack, Instant::now());
                        }
                        inner.heard();
                        handle(
                            inner,
                            &datagram,
                            &udp,
                            from,
                            &mut out,
                            &mut reassembler,
                            &mut audio_rx,
                            &mut feedback,
                            &mut rtt,
                            &mut media_seen,
                            &mut throughput,
                            bytes.len(),
                        );
                        hand_off_video(
                            inner,
                            &mut reassembler,
                            &mut keyframes,
                            &mut throughput,
                            &mut arrivals,
                            &mut losses,
                            Instant::now(),
                        );
                    }
                }
            }
        }) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => drained = true,
            _ => {}
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        // Drain a bounded batch before timers and feedback bookkeeping.
        for _ in 0..64 {
            match ready_socket.recv_from(&mut buf) {
                Ok((n, from)) if from.ip() == host.ip() => {
                    if let Ok(datagram) = wire::parse(&buf[..n]) {
                        if datagram.session() == session {
                            inner.udp_heard_us.store(inner.now_us(), Ordering::Relaxed);
                            if matches!(datagram, Datagram::Video { .. }) {
                                inner.udp_video_us.store(inner.now_us(), Ordering::Relaxed);
                            }
                            if accept.media_path_policy && inner.mtu.lock().observe(&datagram, now)
                            {
                                continue;
                            }
                            if relay.active() {
                                relay.observe_udp_probe(&datagram, Instant::now());
                                if let Datagram::Ping { time, .. } = datagram {
                                    wire::write_pong(&mut out, session, time);
                                    let _ = udp.send_to(&out, host);
                                }
                                continue;
                            }
                            if let (Datagram::RecoveryAck { ack, .. }, Some(r)) =
                                (&datagram, recovery.as_mut())
                            {
                                r.ack(*ack, Instant::now());
                            }
                            inner.heard();
                            handle(
                                inner,
                                &datagram,
                                &udp,
                                from,
                                &mut out,
                                &mut reassembler,
                                &mut audio_rx,
                                &mut feedback,
                                &mut rtt,
                                &mut media_seen,
                                &mut throughput,
                                n,
                            );
                        }
                    }
                }
                Ok(_) => {}
                // Hand on what completed before waiting for more: a frame's
                // last datagram must not wait for the next frame's first.
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    drained = true;
                    break;
                }
                Err(_) => {}
            }
        }
        let now = Instant::now();
        if now.saturating_duration_since(last_diagnostic) >= Duration::from_secs(1) {
            last_diagnostic = now;
            tracing::debug!(stream = ?inner.epoch, turns, route_changes, route_restarts,
                audio_player = player.is_some(), audio_stats = ?audio_rx.stats(),
                audio_wait_ms = ?audio_rx.next_deadline().map(|at| at.saturating_duration_since(now).as_millis()),
                "stream receiver progress");
        }
        // Also when no audio arrived: a lost packet at the end of a sound
        // must not hold the rest of it until the next sound.
        if let Some(player) = player.as_mut() {
            player.receive(&mut audio_rx, now);
        } else {
            while let Some(_out) = audio_rx.pop(now) {
                #[cfg(test)]
                if let Some(probe) = &inner.pair_probe {
                    probe.audio(&_out);
                }
            }
        }
        if route_revision != relay.revision() {
            route_restarts += 1;
            continue;
        }
        hand_off_video(
            inner,
            &mut reassembler,
            &mut keyframes,
            &mut throughput,
            &mut arrivals,
            &mut losses,
            now,
        );
        let lost = reassembler.waiting_for_keyframe();
        if let Some(r) = recovery.as_mut().filter(|_| !relay.active()) {
            if let Some(request) = r.due(
                lost,
                reassembler.last_delivered(),
                reassembler.next_expected(),
                reassembler.newest_seen(),
                now,
                rtt.srtt(),
            ) {
                wire::write_recovery_request(&mut out, session, &request);
                let _ = routed_datagram(&relay, &udp, &out, host);
            }
        }
        // With recovery frames, a loss asks for a keyframe only once the
        // host could not recover it.
        let waiting = (!relay.active()
            && reassembler.needs_keyframe(accepted, now)
            && recovery
                .as_ref()
                .is_none_or(|r| r.wants_keyframe() || reassembler.last_delivered().is_none()))
            || inner.queue.lock().want_keyframe;
        if keyframes.due(waiting, now, rtt.srtt()) {
            wire::write_keyframe_request(
                &mut out,
                session,
                if relay.active() {
                    last_relay_frame.unwrap_or(0)
                } else {
                    reassembler.last_delivered().unwrap_or(0)
                },
            );
            let _ = routed_datagram(&relay, &udp, &out, host);
        }
        if now - report_start >= REPORT_EVERY {
            let stats = reassembler.stats();
            let (loss, _, raw_loss) = loss_in_window(&report_base, &stats);
            let secs = (now - report_start).as_secs_f32();
            *inner.feedback.lock() = Report {
                fps: if relay.active() {
                    (relay_frames - relay_report_frames) as f32 / secs
                } else {
                    (stats.frames_delivered - report_base.frames_delivered) as f32 / secs
                },
                loss_pct: raw_loss,
                decode_ms: inner.stats.lock().decode_ms,
                rtt_ms: rtt.srtt().map_or(0.0, |d| d.as_secs_f32() * 1000.0),
                received_kbps: (std::mem::take(&mut throughput.feedback_received) as f32 * 8.0
                    / secs
                    / 1000.0) as u32,
                frames_lost: stats.frames_lost - report_base.frames_lost,
                unrecovered_loss_pct: Some(loss),
                loss_burst_packets: reassembler.take_loss_burst(),
                probe_kbps: throughput.probes.take_kbps(now),
                window_ms: (secs * 1000.0) as u32,
                queue_ms: inner
                    .queue
                    .lock()
                    .frames
                    .front()
                    .map_or(0.0, |(_, at)| at.elapsed().as_secs_f32() * 1000.0),
                ..Default::default()
            };
            inner.feedback_revision.fetch_add(1, Ordering::Release);
            report_start = now;
            report_base = stats;
            relay_report_frames = relay_frames;
        }
        if now - window_start >= STATS_EVERY {
            let stats = reassembler.stats();
            let (loss, recovered, raw_loss) = loss_in_window(&window_base, &stats);
            let lost_count = stats.frames_lost.saturating_sub(window_base.frames_lost);
            let skipped = stats
                .frames_skipped
                .saturating_sub(window_base.frames_skipped);
            let lost_frames = lost_count > 0;
            window_base = stats;
            let secs = (now - window_start).as_secs_f32();
            window_start = now;
            let mut decode = std::mem::take(&mut *inner.decode.lock());
            decode.samples_us.sort_unstable();
            let frames = decode.frames.max(1) as f32;
            {
                let mut s = inner.stats.lock();
                s.window_ms = (secs * 1000.0) as u32;
                s.frames_lost = lost_count;
                s.fps = decode.frames as f32 / secs;
                (s.received_fps, s.frame_jitter_ms) = arrivals.take(secs);
                s.raw_loss_pct = raw_loss;
                s.frames_dropped = skipped + inner.dropped.swap(0, Ordering::Relaxed);
                (s.mbps, s.received_mbps) = throughput.take(secs);
                s.decode_ms = decode.decode_us as f32 / frames / 1000.0;
                if !decode.samples_us.is_empty() {
                    s.decode_p95_ms =
                        decode.samples_us[(decode.samples_us.len() * 95).div_ceil(100) - 1] as f32
                            / 1000.0;
                }
                s.queue_ms = decode.queue_us as f32 / frames / 1000.0;
                s.host_ms = decode.host_tenths as f32 / frames / 10.0;
                s.assembly_ms = decode.assembly_us as f32 / frames / 1000.0;
                s.loss_pct = loss;
                s.fec_recovered = recovered;
                s.rtt_ms = rtt.srtt().map_or(0, |d| d.as_millis() as u32);
                s.rtt_var_ms = rtt.rttvar().as_millis() as u32;
                if let Some(mic) = inner.mic.lock().as_ref() {
                    s.mic = match mic.state() {
                        crate::mic::MicState::Opening => "microphone: opening".into(),
                        crate::mic::MicState::Sending { device } => {
                            format!("microphone {device} → host")
                        }
                        crate::mic::MicState::Failed(why) => format!("microphone not sent: {why}"),
                    };
                }
                if let Some(p) = &player {
                    s.audio_latency = p.latency();
                    let problem = inner.host_audio_problem.lock();
                    s.audio = if problem.is_empty() {
                        p.describe()
                    } else {
                        format!("no sound from the host: {problem}")
                    };
                }
            }
            let bad = loss > 1.0 || lost_frames;
            if bad && !poor {
                poor = true;
                good_windows = 0;
                inner.emit(Event::Poor(true));
            } else if !bad && poor {
                good_windows += 1;
                if good_windows >= 3 {
                    poor = false;
                    inner.emit(Event::Poor(false));
                }
            }
        }
    }
}

fn hand_off_video(
    inner: &Arc<Inner>,
    reassembler: &mut Reassembler,
    keyframes: &mut KeyframeRequests,
    throughput: &mut Throughput,
    arrivals: &mut Arrivals,
    losses: &mut Losses,
    now: Instant,
) {
    while let Some(event) = reassembler.poll(now) {
        match event {
            Reassembled::Frame(frame) => {
                deliver_frame(inner, frame, throughput, arrivals, losses, now);
            }
            Reassembled::Lost { frame } => {
                losses.lost(now);
                tracing::debug!("video frame {frame} lost");
                // Perhaps the keyframe asked for: ask again.
                keyframes.lost();
            }
        }
    }
}

fn deliver_frame(
    inner: &Arc<Inner>,
    frame: InFrame,
    throughput: &mut Throughput,
    arrivals: &mut Arrivals,
    losses: &mut Losses,
    now: Instant,
) {
    losses.delivered(&inner.recovery, &frame, now);
    throughput.frame(&frame);
    arrivals.frame(now);
    let max_age = decode_max_age((1000.0 / inner.stats.lock().frame_budget_ms.max(1.0)) as u32);
    let mut q = inner.queue.lock();
    inner.video_health.lock().last_encoded = Some(now);
    if q.route_revision != inner.relay.lock().revision() {
        return;
    }
    q.frames.push_back((frame, now));
    if q.frames.len() > DECODE_QUEUE || q.expired(now, max_age) {
        q.restart_at_keyframe(now, max_age, &inner.dropped);
    }
    drop(q);
    inner.queue_cv.notify_one();
}

pub(crate) fn routed_datagram(
    relay: &RelayRoute,
    udp: &UdpSocket,
    bytes: &[u8],
    host: SocketAddr,
) -> std::io::Result<()> {
    match relay.send_datagram(bytes) {
        Ok(true) => Ok(()),
        Ok(false) => {
            let _ = udp.send_to(bytes, host);
            Ok(())
        }
        Err(error) => {
            relay.fail();
            Err(error)
        }
    }
}

/// When whole frames arrived in the current statistics window.
#[derive(Default)]
struct Arrivals {
    last: Option<Instant>,
    frames: u32,
    /// Gaps between consecutive frames, in µs.
    gaps: Vec<u64>,
}

impl Arrivals {
    fn frame(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            self.gaps
                .push(now.saturating_duration_since(last).as_micros() as u64);
        }
        self.frames += 1;
    }

    /// Frames a second over `secs`, and the mean absolute deviation of the
    /// gaps between them in ms; the window starts again.
    fn take(&mut self, secs: f32) -> (f32, f32) {
        let fps = self.frames as f32 / secs.max(f32::EPSILON);
        let jitter = if self.gaps.len() < 2 {
            0.0
        } else {
            let mean = self.gaps.iter().sum::<u64>() as f64 / self.gaps.len() as f64;
            let spread = self
                .gaps
                .iter()
                .map(|&g| (g as f64 - mean).abs())
                .sum::<f64>()
                / self.gaps.len() as f64;
            (spread / 1000.0) as f32
        };
        self.frames = 0;
        self.gaps.clear();
        (fps, jitter)
    }
}

/// Media bytes in the current statistics window.
#[derive(Default)]
struct Throughput {
    /// Received media payload: UDP video/audio packets or complete relay frames.
    /// IP, TCP and TLS framing are outside this application counter.
    received: u64,
    feedback_received: u64,
    /// Encoded video in the frames put back together.
    video: u64,
    /// Host probe trains: their rate, for the next report.
    probes: latch_proto::probe::TrainMeter,
}

impl Throughput {
    fn datagram(&mut self, datagram: &Datagram<'_>, len: usize) {
        if matches!(datagram, Datagram::Video { .. } | Datagram::Audio { .. }) {
            self.received += len as u64;
            self.feedback_received += len as u64;
        }
    }

    fn frame(&mut self, frame: &InFrame) {
        self.video += frame.data.len() as u64;
    }

    /// Video and received Mbps over `secs`; starts the next window.
    fn take(&mut self, secs: f32) -> (f32, f32) {
        // Statistics and congestion feedback have independent window clocks.
        // Reset only their own counters, retaining the next delivery report.
        let video = std::mem::take(&mut self.video);
        let received = std::mem::take(&mut self.received);
        let mbps = |bytes: u64| bytes as f32 * 8.0 / secs / 1e6;
        (mbps(video), mbps(received))
    }
}

/// Unrecoverable loss in percent, shards FEC rebuilt, and the raw loss the
/// network caused (rebuilt or not), between two snapshots.
fn loss_in_window(before: &ReassemblyStats, after: &ReassemblyStats) -> (f32, u32, f32) {
    let received = after.shards_received.saturating_sub(before.shards_received);
    let recovered = after
        .shards_recovered
        .saturating_sub(before.shards_recovered);
    let missing = after.shards_missing.saturating_sub(before.shards_missing);
    let total = received + recovered + missing;
    if total == 0 {
        return (0.0, 0, 0.0);
    }
    (
        missing as f32 * 100.0 / total as f32,
        recovered.min(u32::MAX as u64) as u32,
        (recovered + missing) as f32 * 100.0 / total as f32,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle(
    inner: &Arc<Inner>,
    datagram: &Datagram<'_>,
    udp: &UdpSocket,
    from: SocketAddr,
    out: &mut Vec<u8>,
    reassembler: &mut Reassembler,
    audio_rx: &mut AudioReceiver,
    feedback: &mut LatestReceiver,
    rtt: &mut RttEstimator,
    media_seen: &mut bool,
    throughput: &mut Throughput,
    len: usize,
) {
    let session = datagram.session();
    let now = Instant::now();
    throughput.datagram(datagram, len);
    match datagram {
        Datagram::Hello { .. } => {}
        Datagram::Video { shard, .. } => {
            *media_seen = true;
            reassembler.push(shard, now);
            #[cfg(test)]
            if let Some(probe) = &inner.pair_probe {
                probe
                    .fec
                    .store(reassembler.stats().shards_recovered, Ordering::Relaxed);
            }
        }
        Datagram::Audio { packet, .. } => audio_rx.push(packet, now),
        Datagram::InputAck { next, .. } => {
            if let Some(link) = inner.link.lock().as_mut() {
                let before = link.sender.unacked();
                link.sender.ack(*next);
                if link.sender.unacked() < before {
                    link.input_progress = (link.sender.unacked() > 0).then_some(now);
                }
            }
        }
        Datagram::PadAck { acks, .. } => {
            if let Some(link) = inner.link.lock().as_mut() {
                for ack in acks.iter() {
                    link.pads.ack(ack);
                }
            }
        }
        Datagram::PadFeedback { updates, .. } => {
            let mut acks = Vec::with_capacity(updates.count());
            let deliver = inner.pad_feedback.lock();
            for u in updates.iter() {
                if feedback.accept(u.slot, u.seq) {
                    if let Some(f) = deliver.as_ref() {
                        f(u.slot, u.feedback);
                    }
                }
                acks.extend(feedback.ack(u.slot));
            }
            drop(deliver);
            if !acks.is_empty() {
                wire::write_pad_feedback_ack(out, session, &acks);
                let _ = routed_datagram(&inner.relay.lock(), udp, out, from);
            }
        }
        Datagram::Ping { time, .. } => {
            wire::write_pong(out, session, *time);
            let _ = routed_datagram(&inner.relay.lock(), udp, out, from);
        }
        Datagram::Pong { time, .. } => {
            let sample = inner.now_us().saturating_sub(*time);
            rtt.sample(Duration::from_micros(sample));
        }
        Datagram::Probe {
            train,
            index,
            count,
            len,
            ..
        } => throughput.probes.push(*train, *index, *count, *len, now),
        _ => {}
    }
}

struct SubmittedFrame {
    identity: u32,
    keyframe: bool,
    started: Instant,
    ready: Instant,
    host_delay: u16,
    assembly: Duration,
    route_revision: u64,
}

/// The decode thread: frames in order, newest picture out.
fn decode(
    inner: &Arc<Inner>,
    mut decoder: Box<dyn Decoder>,
    codec: Codec,
    color: latch_proto::color::ColorDescription,
) {
    crate::priority::media_thread();
    let attempt = inner.attempt.load(Ordering::Acquire);
    let over = || inner.stopping() || inner.attempt.load(Ordering::Acquire) != attempt;
    // A decoder knows whether it runs on hardware only once it has a
    // session, after the first keyframe; the stats follow it.
    let mut named = decoder.name();
    // Since the last picture: access units decoded, and errors.
    let mut tries = 0u32;
    let mut errors = 0u32;
    let budget_ms = inner.stats.lock().frame_budget_ms.max(1.0);
    let max_age = decode_max_age((1000.0 / budget_ms) as u32);
    let mut load = DecodeLoad::default();
    // Only metadata is retained. Output sample times identify inputs even
    // when a decoder emits several pictures while accepting another one.
    let mut pending = BTreeMap::new();
    let mut sample_time = 0i64;
    let mut last_published = i64::MIN;
    let mut pending_warning: Option<Instant> = None;
    loop {
        let ((frame, ready), route_revision) = {
            let mut q = inner.queue.lock();
            loop {
                if over() {
                    return;
                }
                let now = Instant::now();
                if q.expired(now, max_age) {
                    q.restart_at_keyframe(now, max_age, &inner.dropped);
                }
                if let Some(next) = q.frames.pop_front() {
                    if q.want_keyframe && !next.0.keyframe {
                        inner.dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if next.0.keyframe {
                        q.want_keyframe = false;
                    }
                    break (next, q.route_revision);
                }
                inner.queue_cv.wait_for(&mut q, Duration::from_millis(100));
            }
        };
        let start = Instant::now();
        let spare = inner.frames.spare();
        sample_time += 166667;
        if pending.len() == 64 {
            pending.pop_first();
            inner.stats.lock().decoder_discarded_frames += 1;
            if pending_warning.is_none_or(|at| start.duration_since(at) >= Duration::from_secs(5)) {
                tracing::warn!("decoder exceeded 64 unresolved inputs; discarding oldest identity");
                pending_warning = Some(start);
            }
        }
        pending.insert(
            sample_time,
            SubmittedFrame {
                identity: frame.frame,
                keyframe: frame.keyframe,
                started: start,
                ready,
                host_delay: frame.host_delay,
                assembly: frame.assembly,
                route_revision,
            },
        );
        let generation = decoder.generation();
        let decoded = decoder.decode_frames(&frame.data, frame.keyframe, sample_time, spare);
        if decoder.generation() != generation {
            let before = pending.len();
            pending.retain(|&time, _| time == sample_time);
            inner.stats.lock().decoder_discarded_frames += (before - pending.len()) as u64;
        }
        let mut discarded_on_error = 1;
        let decoded = decoded.and_then(|pictures| {
            if !pictures.is_empty() && pictures.iter().all(|(time, _)| !pending.contains_key(time))
            {
                discarded_on_error = pictures.len() as u64;
                anyhow::bail!("decoder returned pictures with no matching sample time");
            }
            Ok(pictures)
        });
        if decoded.is_err() {
            pending.remove(&sample_time);
            inner.stats.lock().decoder_discarded_frames += discarded_on_error;
        }
        #[cfg(test)]
        if let Some(probe) = &inner.pair_probe {
            probe.decode_call(frame.frame, &decoded, sample_time);
        }
        if over() {
            // The session may have finished without waiting for this.
            return;
        }
        if inner.relay.lock().revision() != route_revision {
            // A route committed during this call. Retire its returned
            // identities and any older unresolved inputs.
            if let Ok(pictures) = decoded {
                let discarded = pictures.len() as u64;
                let mut newest = None;
                for (time, _) in pictures {
                    if pending.remove(&time).is_some() {
                        newest = Some(newest.map_or(time, |previous: i64| previous.max(time)));
                    }
                }
                if let Some(time) = newest {
                    let before = pending.len();
                    pending = pending.split_off(&time);
                    inner.stats.lock().decoder_discarded_frames += (before - pending.len()) as u64;
                }
                inner.stats.lock().decoder_discarded_frames += discarded;
            }
            inner.stats.lock().decoder_pending_frames = pending.len() as u32;
            continue;
        }
        let service = start.elapsed();
        if let Some(fps) = load.sample(service, Duration::from_secs_f32(budget_ms / 1000.0)) {
            inner.stats.lock().decode_capacity_fps = fps;
            inner.emit(Event::Notice(format!("This machine decodes about {fps} fps at this size. Lower the frame rate in Stream settings.")));
        }
        match &decoded {
            Ok(pictures) if !pictures.is_empty() => (tries, errors) = (0, 0),
            Ok(_) => tries += 1,
            Err(_) => (tries, errors) = (tries + 1, errors + 1),
        }
        if decoded
            .as_ref()
            .is_ok_and(|pictures| !pictures.iter().any(|(time, _)| *time == sample_time))
        {
            inner.stats.lock().decoder_delayed_frames += 1;
        }
        if codec != Codec::H264Baseline
            && (tries >= HARDWARE_PROBATION
                || errors >= HARDWARE_ERRORS
                || decoded
                    .as_ref()
                    .is_err_and(|e| e.is::<video::HardwareFailed>()))
        {
            let why = match &decoded {
                Err(e) if errors >= HARDWARE_ERRORS || e.is::<video::HardwareFailed>() => {
                    format!(
                        "{} failed {errors} times without a picture: {e:#}",
                        decoder.name()
                    )
                }
                _ => format!("{} gave no picture for {tries} frames", decoder.name()),
            };
            *inner.renegotiate.lock() = Some((codec, why, video::FailureKind::Decode));
            inner.attempt_over.store(true, Ordering::Release);
            inner.queue_cv.notify_all();
            return;
        }
        match decoded {
            Ok(pictures) => {
                let mut newest = None;
                for (time, mut picture) in pictures {
                    let Some(submitted) = pending.remove(&time) else {
                        // Unknown and duplicate times affect only this output.
                        inner.stats.lock().decoder_discarded_frames += 1;
                        continue;
                    };
                    if newest.is_none_or(|(previous, _)| time > previous) {
                        newest = Some((time, submitted.keyframe));
                    }
                    if time <= last_published {
                        inner.stats.lock().decoder_discarded_frames += 1;
                        continue;
                    }
                    // Serialize publication with the TCP owner's route commit.
                    let route = inner.relay.lock();
                    if route.revision() != submitted.route_revision {
                        inner.stats.lock().decoder_discarded_frames += 1;
                        continue;
                    }
                    if picture.color.bit_depth != color.bit_depth {
                        // Pictures at another depth would be drawn wrongly;
                        // the stream starts again without this codec.
                        *inner.renegotiate.lock() = Some((
                            codec,
                            format!(
                                "{} gave {}-bit pictures for a {}-bit stream",
                                decoder.name(),
                                picture.color.bit_depth,
                                color.bit_depth
                            ),
                            video::FailureKind::Decode,
                        ));
                        inner.attempt_over.store(true, Ordering::Release);
                        inner.queue_cv.notify_all();
                        return;
                    }
                    picture.color = color;
                    let decoded = Instant::now();
                    picture.decoded_at = Some(decoded);
                    if decoder.name() != named {
                        named = decoder.name();
                        inner.stats.lock().decoder = named;
                    }
                    if picture.width > 0 && picture.height > 0 {
                        let mut st = inner.stats.lock();
                        st.width = picture.width;
                        st.height = picture.height;
                    }
                    let black = picture.is_black();
                    tracing::trace!(
                        frame = submitted.identity,
                        sample_time = time,
                        "decoded picture"
                    );
                    #[cfg(test)]
                    if let Some(probe) = &inner.pair_probe {
                        probe.picture(submitted.identity, &picture);
                    }
                    last_published = time;
                    inner.frames.publish(picture);
                    inner
                        .published_us
                        .store(inner.now_us().max(1), Ordering::Relaxed);
                    (inner.wake)();
                    {
                        let mut health = inner.video_health.lock();
                        health.connected_at.get_or_insert(decoded);
                        health.frame(decoded, black);
                    }
                    inner.connected.store(true, Ordering::Release);
                    if !inner.announced.swap(true, Ordering::AcqRel) {
                        inner.emit(Event::Connected);
                    }
                    let mut w = inner.decode.lock();
                    w.frames += 1;
                    w.decode_us += (decoded - submitted.started).as_micros() as u64;
                    w.samples_us
                        .push((decoded - submitted.started).as_micros() as u64);
                    w.queue_us += (submitted.started - submitted.ready).as_micros() as u64;
                    w.host_tenths += u64::from(submitted.host_delay);
                    w.assembly_us += submitted.assembly.as_micros() as u64;
                }
                // Retire only inputs absent from the entire batch. An older
                // returned picture was already counted if publication dropped it.
                if let Some((time, keyframe)) = newest {
                    let before = pending.len();
                    pending = pending.split_off(&time);
                    let missing = before - pending.len();
                    if missing > 0 {
                        inner.stats.lock().decoder_discarded_frames += missing as u64;
                        if !keyframe {
                            inner.queue.lock().want_keyframe = true;
                        }
                    }
                }
            }
            Err(e) => {
                tracing::debug!("decode: {e:#}");
                #[cfg(test)]
                if let Some(probe) = &inner.pair_probe {
                    probe
                        .decode_errors
                        .lock()
                        .push((frame.frame, format!("{e:#}")));
                }
                inner.video_health.lock().last_error = Some(format!("{e:#}"));
                inner.queue.lock().want_keyframe = true;
            }
        }
        inner.stats.lock().decoder_pending_frames = pending.len() as u32;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn receive_ready(
    ready: &mio::net::UdpSocket,
    batch: &mut latch_proto::transport::ReceiveBatch,
    udp: &UdpSocket,
    handle: impl FnMut(&[u8], SocketAddr),
) -> std::io::Result<usize> {
    // Mio must see WouldBlock even when I/O uses the standard-socket clone:
    // on Windows this rearms the interests disabled by the readable event.
    ready.try_io(|| batch.receive(udp, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ViewerRelay {
        inner: Arc<Inner>,
        events: mpsc::Receiver<Event>,
        tcp: TcpStream,
        _control_peer: TcpStream,
        peer: latch_relay::Transport,
        cancel: latch_relay::Cancel,
        daemon: Option<std::thread::JoinHandle<std::io::Result<()>>>,
        quota: std::path::PathBuf,
    }

    impl ViewerRelay {
        fn new() -> Self {
            use latch_relay::daemon::{Daemon, DaemonConfig};
            use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

            let quota = std::env::temp_dir().join(format!(
                "latch-viewer-failure-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let mut config = DaemonConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                vec![CertificateDer::from_pem_slice(include_bytes!(
                    "../../relay/tests/certs/server.pem"
                ))
                .unwrap()],
                PrivateKeyDer::from_pem_slice(include_bytes!(
                    "../../relay/tests/certs/server-key.pem"
                ))
                .unwrap(),
                quota.clone(),
                32 * 1024 * 1024,
            )
            .unwrap();
            config.initialize_quota = true;
            let daemon = Daemon::bind(config).unwrap();
            let endpoint =
                latch_relay::Endpoint::new("localhost", daemon.local_addr().unwrap().port())
                    .unwrap();
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(
                    CertificateDer::from_pem_slice(include_bytes!(
                        "../../relay/tests/certs/ca.pem"
                    ))
                    .unwrap(),
                )
                .unwrap();
            let mut config = latch_relay::ClientConfig::with_roots(endpoint, roots).unwrap();
            config.limits.priority_queue_bytes = 1280;
            let cancel = latch_relay::Cancel::new();
            let run_cancel = cancel.clone();
            let worker = std::thread::spawn(move || daemon.run(&run_cancel));
            let grant = latch_relay::create_grant(&config, &cancel).unwrap();
            let keys = latch_relay::SessionKeys::generate().unwrap();
            let peer =
                latch_relay::Transport::connect(config.clone(), grant.host, keys.clone()).unwrap();
            let viewer =
                Arc::new(latch_relay::Transport::connect(config, grant.viewer, keys).unwrap());
            for transport in [&peer, viewer.as_ref()] {
                assert!(matches!(
                    transport.recv_timeout(Duration::from_secs(5)),
                    Some(latch_relay::Event::Ready)
                ));
            }
            let (tx, events) = mpsc::channel();
            let inner = Arc::new(Inner::new(
                tx,
                Arc::new(FrameSlot::default()),
                Box::new(|| {}),
            ));
            let route = Arc::new(RelayRoute::new(7, latch_relay::Role::Viewer, None));
            route.state.lock().transport = Some(viewer);
            route.activate(&mut route.state.lock());
            *inner.relay.lock() = route;
            // Start at the established-session boundary, after first publication.
            inner.connected.store(true, Ordering::Release);
            inner.announced.store(true, Ordering::Release);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (control_peer, _) = listener.accept().unwrap();
            *inner.control_writer.lock() = Some(tcp.try_clone().unwrap());
            *inner.tcp.lock() = Some(tcp.try_clone().unwrap());
            Self {
                inner,
                events,
                tcp,
                _control_peer: control_peer,
                peer,
                cancel,
                daemon: Some(worker),
                quota,
            }
        }
    }

    impl Drop for ViewerRelay {
        fn drop(&mut self) {
            let _ = self.tcp.shutdown(Shutdown::Both);
            self.inner.relay.lock().shutdown();
            self.peer.shutdown();
            self.cancel.cancel();
            let _ = self.daemon.take().unwrap().join();
            let _ = std::fs::remove_file(&self.quota);
        }
    }

    #[test]
    fn viewer_relay_backpressure_retries_unless_stopped_or_renegotiating() {
        let accept: Accept = serde_json::from_value(serde_json::json!({
            "session": 7, "token": "00000000000000000000000000000000",
            "codec": "h264-baseline", "width": 64, "height": 64, "fps": 30,
            "bitrate_kbps": 2000, "encoder": "test", "audio": null, "relay": true
        }))
        .unwrap();
        for inbox_overflow in [false, true] {
            for action in ["recover", "stop", "codec fallback"] {
                let mut viewer = ViewerRelay::new();
                let route = viewer.inner.relay.lock().clone();
                if inbox_overflow {
                    let mut bytes = Vec::new();
                    control::write_message(&mut bytes, &Message::Keepalive).unwrap();
                    for _ in 0..=128 {
                        receive_relay_control(&viewer.inner, route.revision(), &bytes);
                    }
                    assert_eq!(viewer.inner.relay_messages.lock().len(), 128);
                } else {
                    // A single record exceeds this fixture's queue, so the
                    // actual TLS writer cannot race away the capacity failure.
                    let message = Message::Notice(control::Notice {
                        kind: "video".into(),
                        message: "x".repeat(2000),
                    });
                    assert!(!send_control(&viewer.inner, &message));
                }
                match action {
                    "stop" => Session {
                        inner: viewer.inner.clone(),
                    }
                    .stop(),
                    "codec fallback" => {
                        *viewer.inner.renegotiate.lock() = Some((
                            Codec::Hevc,
                            "test decoder failure".into(),
                            video::FailureKind::Decode,
                        ));
                        viewer.inner.attempt_over.store(true, Ordering::Release);
                    }
                    _ => {}
                }
                let started = Instant::now();
                let outcome = control_loop(&viewer.inner, &mut viewer.tcp, &accept);
                if let Some(event) = outcome.event() {
                    viewer.inner.emit(event);
                }
                assert!(started.elapsed() < Duration::from_secs(1));
                if action == "recover" {
                    assert!(
                        matches!(
                            viewer.events.try_recv(),
                            Ok(Event::Terminated { code, .. })
                                if code == control::end::TRANSPORT_FAILED as i32
                        ),
                        "inbox overflow: {inbox_overflow}"
                    );
                } else {
                    assert!(viewer.events.try_recv().is_err(), "{action}");
                }
            }
        }
    }

    #[test]
    fn invalid_control_data_stops_retry_without_echoing_the_reply() {
        let accept: Accept = serde_json::from_value(serde_json::json!({
            "session": 7, "token": "00000000000000000000000000000000",
            "codec": "h264-baseline", "width": 64, "height": 64, "fps": 30,
            "bitrate_kbps": 2000, "encoder": "test", "audio": null
        }))
        .unwrap();
        let (tx, _events) = mpsc::channel();
        let inner = Arc::new(Inner::new(
            tx,
            Arc::new(FrameSlot::default()),
            Box::new(|| {}),
        ));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut host, _) = listener.accept().unwrap();
        let invalid = b"\x02{\"code\":\"private-marker\"}";
        host.write_all(&(invalid.len() as u32).to_le_bytes())
            .unwrap();
        host.write_all(invalid).unwrap();
        let event = control_loop(&inner, &mut tcp, &accept).event();
        assert!(matches!(event, Some(Event::Failed {stage, message})
            if stage == "protocol" && message.contains("Update Latch") && !message.contains("private-marker")));
    }

    #[test]
    fn only_transport_loss_and_a_locked_desktop_retry_before_the_first_frame() {
        use control::end;
        let accept: Accept = serde_json::from_value(serde_json::json!({
            "session": 7, "token": "00000000000000000000000000000000",
            "codec": "h264-baseline", "width": 64, "height": 64, "fps": 30,
            "bitrate_kbps": 2000, "encoder": "test", "audio": null, "relay": true
        }))
        .unwrap();
        let locked = end::DESKTOP_UNAVAILABLE;
        let private = format!("{locked} private-marker");
        for (code, message, retry) in [
            (end::TRANSPORT_FAILED, private.as_str(), true),
            (end::ENDED, locked, false),
            (end::TAKEN_OVER, locked, false),
            (end::HOST_STOPPING, locked, false),
            (end::ENCODER_FAILED, locked, false),
            (end::CAPTURE_FAILED, private.as_str(), false),
            (end::CAPTURE_FAILED, locked, true),
        ] {
            let (tx, _events) = mpsc::channel();
            let inner = Arc::new(Inner::new(
                tx,
                Arc::new(FrameSlot::default()),
                Box::new(|| {}),
            ));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut host, _) = listener.accept().unwrap();
            control::write_message(
                &mut host,
                &Message::End(control::End {
                    code,
                    message: message.into(),
                }),
            )
            .unwrap();
            assert!(!inner.connected.load(Ordering::Acquire));
            let event = control_loop(&inner, &mut tcp, &accept).event();
            let _ = tcp.shutdown(Shutdown::Both);
            let shown = match event {
                Some(Event::Terminated {
                    code: actual,
                    message,
                }) if retry => {
                    assert_eq!(actual, code as i32);
                    message
                }
                Some(Event::Failed { stage, message }) if !retry => {
                    assert_eq!(stage, "starting");
                    message
                }
                other => panic!("unexpected end for {code}: {other:?}"),
            };
            assert!(!shown.contains("private-marker"));
            assert_eq!(shown == locked, retry && message == locked);
        }
    }

    #[test]
    fn terminal_and_cursor_controls_always_keep_original_ordered_connection() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.activate(&mut route.state.lock());
        for message in [
            Message::End(control::End {
                code: control::end::HOST_STOPPING,
                message: "stop".into(),
            }),
            Message::Cursor(control::Cursor {
                visible: true,
                shape: None,
            }),
        ] {
            assert!(!route.send_control(&message).unwrap());
        }
    }

    #[test]
    fn relay_close_before_direct_ready_is_a_healthy_handoff() {
        use control::{RelayAction as A, RelayControl};
        let host = RelayRoute::new(7, latch_relay::Role::Host, None);
        {
            let mut state = host.state.lock();
            state.number = 1;
            host.activate(&mut state);
            state.returning_direct = true;
            state.failures = 2;
        }
        host.failed.store(true, Ordering::Release);
        assert!(host.maintain(false, |_| true));
        assert!(!host.active());
        assert_eq!(host.state.lock().failures, 0);
        assert!(host.handle(
            RelayControl {
                session: 7,
                attempt: 1,
                action: A::DirectReady
            },
            |_| true
        ));
        assert_eq!(host.state.lock().failures, 0);
        assert!(
            host.state
                .lock()
                .retry_at
                .saturating_duration_since(Instant::now())
                <= Duration::from_secs(2)
        );
    }

    #[test]
    fn udp_reassessment_requires_full_capacity_and_counts_loss_and_duplicates() {
        use control::{RelayAction as A, RelayControl};
        for loss_pct in [0, 15, 18] {
            let host = RelayRoute::new(7, latch_relay::Role::Host, None);
            let viewer = RelayRoute::new(7, latch_relay::Role::Viewer, None);
            for route in [&host, &viewer] {
                let mut state = route.state.lock();
                state.number = 1;
                route.activate(&mut state);
            }
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = sink.local_addr().unwrap();
            assert!(host.reassess_udp(&udp, addr, 2000, |_| panic!("minimum dwell")));
            host.state.lock().next_probe = Instant::now();
            assert!(host.reassess_udp(&udp, addr, 2000, |message| {
                let Message::Relay(message) = message else {
                    panic!("control")
                };
                viewer.handle(message.clone(), |_| true)
            }));
            let mut bytes = Vec::new();
            let mut state = host.state.lock();
            let probe = state.udp_probe.as_mut().unwrap();
            let first = probe.first;
            let packets = probe.packets();
            probe.sent = packets;
            drop(state);
            let start = viewer.state.lock().udp_probe.as_ref().unwrap().started;
            for packet in 0..packets {
                if packet * 37 % 100 < loss_pct {
                    continue;
                }
                wire::write_probe(
                    &mut bytes,
                    7,
                    first.wrapping_add((packet / 16) as u16),
                    (packet % 16) as u8,
                    16,
                    latch_proto::MAX_DATAGRAM,
                );
                let datagram = wire::parse(&bytes).unwrap();
                let now = start + Duration::from_secs_f64(f64::from(packet) / f64::from(packets));
                // Duplicate traffic cannot hide the 15–18% erased positions.
                viewer.observe_udp_probe(&datagram, now);
                viewer.observe_udp_probe(&datagram, now);
            }
            viewer.state.lock().udp_probe.as_mut().unwrap().started -= UDP_PROBE_REPORT;
            let mut messages = Vec::new();
            assert!(viewer.maintain(false, |message| {
                messages.push(message.clone());
                true
            }));
            let Message::Relay(result) = messages.pop().unwrap() else {
                panic!("result")
            };
            let mut direct = false;
            assert!(host.handle(result, |message| {
                direct = matches!(
                    message,
                    Message::Relay(RelayControl {
                        action: A::Direct,
                        ..
                    })
                );
                true
            }));
            assert_eq!(direct, loss_pct == 0);
            assert!(
                host.active(),
                "host waits for the direct handoff acknowledgement"
            );
            assert!(host.state.lock().probe_delay >= Duration::from_secs(10));
            assert!(host.reassess_udp(&udp, addr, 2000, |_| panic!("backoff")));
            if direct {
                host.handle(
                    RelayControl {
                        session: 7,
                        attempt: 0,
                        action: A::DirectReady,
                    },
                    |_| true,
                );
                assert!(host.active(), "stale epoch ended relay");
                host.failed.store(true, Ordering::Release);
                host.handle(
                    RelayControl {
                        session: 7,
                        attempt: 1,
                        action: A::DirectReady,
                    },
                    |_| true,
                );
                assert!(!host.active());
                assert_eq!(host.state.lock().failures, 0, "healthy handoff failed");
                assert!(host.maintain(false, |_| panic!("consumed close reset Idle twice")));
            }
        }
        let mut probe = UdpProbe::new(0, 25_000);
        probe.sent = probe.packets();
        assert!(probe.healthy(probe.packets(), 1_000_000));
        for span in [0, 20_000, 2_000_000, u32::MAX] {
            assert!(
                !probe.healthy(probe.packets(), span),
                "unvalidated capacity {span}"
            );
        }
        assert!(!probe.healthy(probe.packets() + 1, 1_000_000));
        probe.sent -= 1;
        assert!(
            !probe.healthy(probe.packets(), 1_000_000),
            "incomplete local send"
        );
    }

    fn test_relay() -> control::RelaySettings {
        control::RelaySettings {
            enabled: true,
            host: "relay.example".into(),
            port: 443,
        }
    }

    #[test]
    fn no_relay_is_built_without_a_named_one_or_for_the_retired_host() {
        assert!(relay_config(&control::RelaySettings::default()).is_none());
        for host in ["", "  ", "relay.latch.rune.foo", "Relay.Latch.Rune.Foo."] {
            let settings = control::RelaySettings {
                host: host.into(),
                ..test_relay()
            };
            assert!(relay_config(&settings).is_none(), "{host:?}");
        }
        assert!(relay_config(&test_relay()).is_some());
    }

    #[test]
    fn host_cooldown_defers_a_fresh_request_without_stranding_the_viewer() {
        let config = relay_config(&test_relay()).unwrap();
        let host = RelayRoute::new(7, latch_relay::Role::Host, Some(config.clone()));
        let viewer = RelayRoute::new(7, latch_relay::Role::Viewer, Some(config));
        host.state.lock().retry_at = Instant::now() + Duration::from_secs(2);
        let mut responses = Vec::new();
        assert!(viewer.maintain(true, |request| {
            let Message::Relay(request) = request else {
                panic!("request")
            };
            host.handle(request.clone(), |response| {
                responses.push(response.clone());
                true
            })
        }));
        let Message::Relay(response) = responses.pop().expect("bounded deferral") else {
            panic!("response")
        };
        assert!(matches!(
            response.action,
            control::RelayAction::RetryAfter { millis: 250..=2000 }
        ));
        assert!(viewer.handle(response, |_| true));
        assert_eq!(
            viewer.state.lock().failures,
            0,
            "deferral counted as failure"
        );
        assert!(!viewer.pending());
        assert!(viewer.maintain(true, |_| panic!("hot retry")));
        assert!(!host.pending());
    }

    #[test]
    fn relay_retry_has_monotonic_attempts_cooldown_and_a_circuit_breaker() {
        let config = relay_config(&test_relay()).unwrap();
        let route = RelayRoute::new(7, latch_relay::Role::Viewer, Some(config));
        for attempt in 1..=3 {
            route.state.lock().retry_at = Instant::now();
            let mut requested = None;
            assert!(route.maintain(true, |message| {
                if let Message::Relay(control::RelayControl {
                    attempt,
                    action: control::RelayAction::Request,
                    ..
                }) = message
                {
                    requested = Some(*attempt);
                }
                true
            }));
            assert_eq!(requested, Some(attempt));
            if attempt > 1 {
                route.handle(
                    control::RelayControl {
                        session: 7,
                        attempt: attempt - 1,
                        action: control::RelayAction::Abort,
                    },
                    |_| true,
                );
                assert!(route.pending(), "stale Abort canceled the current attempt");
            }
            route.failed.store(true, Ordering::Release);
            assert!(route.maintain(false, |_| true));
            assert!(!route.pending());
            assert!(route.maintain(true, |_| panic!("cooldown was bypassed")));
        }
        assert!(
            route
                .state
                .lock()
                .retry_at
                .saturating_duration_since(Instant::now())
                > Duration::from_secs(29)
        );
        route.state.lock().retry_at = Instant::now();
        assert!(route.maintain(false, |_| panic!(
            "healthy UDP must cancel the need to retry"
        )));
        assert_eq!(route.number(), 3);
    }

    #[test]
    fn relay_can_help_busy_rate_limited_udp_even_when_fec_repairs_every_frame() {
        let mut stats = Stats {
            requested_bitrate_kbps: 20_000,
            wire_budget_kbps: 6000,
            applied_bitrate_kbps: 4000,
            mbps: 3.5,
            received_fps: 60.0,
            ..Stats::default()
        };
        assert!(relay_bandwidth_limited(&stats));
        stats.mbps = 0.1;
        stats.application_limited = true;
        assert!(!relay_bandwidth_limited(&stats), "quiet desktop");
        stats.application_limited = false;
        stats.raw_loss_pct = 17.0;
        assert!(
            relay_bandwidth_limited(&stats),
            "busy host with damaged delivery"
        );
        stats.application_limited = true;
        assert!(
            !relay_bandwidth_limited(&stats),
            "quiet host with incidental loss"
        );
        stats.mbps = 3.5;
        stats.wire_budget_kbps = 15_000;
        assert!(!relay_bandwidth_limited(&stats), "healthy path");
        stats.wire_budget_kbps = 0;
        assert!(!relay_bandwidth_limited(&stats), "no host telemetry yet");
        stats.requested_bitrate_kbps = 2000;
        stats.wire_budget_kbps = 1000;
        assert!(!relay_bandwidth_limited(&stats), "intentionally low rate");
    }

    #[test]
    fn input_backlog_is_bounded_before_enqueue_and_large_text_is_rejected() {
        let (tx, _) = mpsc::channel();
        let inner = Arc::new(Inner::new(tx, Arc::default(), Box::new(|| {})));
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let host = udp.local_addr().unwrap();
        *inner.link.lock() = Some(Link {
            udp,
            host,
            relay: inner.relay.lock().clone(),
            sender: InputSender::new(1),
            input_progress: None,
            input_failed: false,
            pads: PadSender::new(1),
            buf: Vec::new(),
        });
        inner.connected.store(true, Ordering::Release);
        let input = Input {
            inner: inner.clone(),
        };
        for _ in 0..MAX_PENDING_INPUT {
            input.key(65, true, 0);
        }
        assert_eq!(
            inner.link.lock().as_ref().unwrap().sender.unacked(),
            MAX_PENDING_INPUT
        );
        input.key(65, false, 0);
        input.release_all();
        {
            let mut guard = inner.link.lock();
            let link = guard.as_mut().unwrap();
            assert!(
                link.input_failed,
                "a key-up beyond the bound ends the session"
            );
            assert_eq!(link.sender.unacked(), MAX_PENDING_INPUT);
            link.sender = InputSender::new(1);
            link.input_progress = None;
            link.input_failed = false;
        }
        input.text(&"🎮".repeat(MAX_PENDING_INPUT * latch_proto::input::MAX_TEXT / 4 + 1));
        let guard = inner.link.lock();
        let link = guard.as_ref().unwrap();
        assert!(link.input_failed);
        assert_eq!(
            link.sender.unacked(),
            0,
            "oversized paste is rejected before splitting"
        );
    }

    #[test]
    fn portal_with_flowing_media_keeps_normal_host_stall_deadline() {
        let now = Instant::now();
        let mut health = VideoHealth::default();
        let mut status = crate::network::NetworkStatus {
            needs_sign_in: true,
            messages: vec!["This network needs a sign-in.".into()],
            ..Default::default()
        };
        health.last_encoded = Some(now);
        health.frame(now, false);
        assert!(!health.stalled(now + MEDIA_STALL_TIMEOUT - Duration::from_millis(1)));
        assert!(health.stalled(now + MEDIA_STALL_TIMEOUT));
        status.media_arrived(health.last_encoded.is_some());
        assert!(!status.needs_sign_in);
        assert!(status.messages.is_empty());
        assert!(health.stalled(now + MEDIA_STALL_TIMEOUT));
    }

    #[test]
    fn legacy_control_releases_feedback_before_waiting_for_receive_stats() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        let (events, _received) = mpsc::channel();
        let inner = Arc::new(Inner::new(events, Arc::default(), Box::new(|| {})));
        *inner.control_writer.lock() = Some(tcp.try_clone().unwrap());
        let accept: Accept = serde_json::from_value(serde_json::json!({
            "session": 7, "token": "00000000000000000000000000000000",
            "codec": "h264-baseline", "width": 64, "height": 64, "fps": 60,
            "bitrate_kbps": 1000, "encoder": "test", "audio": null,
            "relay": false, "media_path_policy": false
        }))
        .unwrap();
        // Model the receiver building feedback while it owns stats. It must
        // be able to publish that feedback before releasing the stats guard.
        let stats = inner.stats.lock();
        let (observed, observation) = mpsc::channel();
        let worker_inner = inner.clone();
        let worker = std::thread::spawn(move || {
            control_loop_observed(&worker_inner, &mut tcp, &accept, Instant::now, || {
                let _ = observed.send(worker_inner.feedback.try_lock().is_some());
            })
        });
        let feedback_free = observation.recv_timeout(Duration::from_secs(2));
        // Finish both sides before asserting, including with the old order.
        inner.stop.store(true, Ordering::Release);
        drop(stats);
        let _ = peer.shutdown(Shutdown::Both);
        assert!(matches!(worker.join().unwrap(), Outcome::Stopped));
        assert!(
            feedback_free.expect("control reached the legacy statistics read"),
            "control held feedback while waiting for receive-side stats"
        );
    }

    #[test]
    fn sign_in_recovery_keeps_the_first_relay_retry_requested() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (events, _received) = mpsc::channel();
        let inner = Arc::new(Inner::new(events, Arc::default(), Box::new(|| {})));
        *inner.control_writer.lock() = Some(tcp.try_clone().unwrap());
        let config = latch_relay::ClientConfig::production(
            latch_relay::Endpoint::new("localhost", 9).unwrap(),
        )
        .unwrap();
        let route = Arc::new(RelayRoute::new(7, latch_relay::Role::Viewer, Some(config)));
        route.enable_policy(true);
        {
            let mut state = route.state.lock();
            state.number = 1;
            state.failures = 1;
            state.failure = Some(latch_relay::Failure::CaptivePortal);
        }
        *inner.relay.lock() = route.clone();
        let accept: Accept = serde_json::from_value(serde_json::json!({
            "session": 7, "token": "00000000000000000000000000000000",
            "codec": "h264-baseline", "width": 64, "height": 64, "fps": 30,
            "bitrate_kbps": 2000, "encoder": "test", "audio": null,
            "relay": true, "media_path_policy": true
        }))
        .unwrap();
        // Drive the real control policy beyond startup grace on a virtual clock.
        // The portal opens at 500 ms and the retry stays requested through 1 s.
        let start = Instant::now();
        route.state.lock().retry_at = start;
        let mut turn = 0;
        control_loop_at(&inner, &mut tcp, &accept, || {
            let now = start + Duration::from_millis(turn * 50);
            if turn == 10 {
                route.state.lock().failure = None;
            }
            if turn == 20 {
                inner.stop.store(true, Ordering::Release);
            }
            turn += 1;
            now
        });
        let mut actions = Vec::new();
        loop {
            match control::read_message(&mut peer).unwrap() {
                Message::End(_) => break,
                Message::Relay(message) => actions.push((message.attempt, message.action)),
                _ => {}
            }
        }
        let _ = peer.shutdown(Shutdown::Both);
        assert_eq!(
            actions.len(),
            1,
            "post-sign-in retry was withdrawn: {actions:?}"
        );
        assert!(matches!(actions[0], (2, control::RelayAction::Request)));
    }

    #[test]
    fn a_picture_size_outside_the_protocol_never_reaches_a_decoder() {
        for (width, height) in [(64, 64), (control::MAX_SIDE, 8704)] {
            assert!(valid_picture(width, height));
        }
        for (width, height) in [
            (0, 64),
            (64, 0),
            (control::MAX_SIDE + 1, 64),
            (64, u32::MAX),
        ] {
            assert!(!valid_picture(width, height), "{width} x {height}");
        }
    }

    #[test]
    fn control_loop_reports_stall_after_media_despite_a_portal_and_receives_host_notice() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let (events, received) = mpsc::channel();
        let inner = Arc::new(Inner::new(
            events,
            Arc::new(FrameSlot::default()),
            Box::new(|| {}),
        ));
        *inner.control_writer.lock() = Some(tcp.try_clone().unwrap());
        inner.connected.store(true, Ordering::Release);
        inner.relay.lock().state.lock().failure = Some(latch_relay::Failure::CaptivePortal);
        let last_frame = Instant::now() - MEDIA_STALL_TIMEOUT;
        inner.video_health.lock().last_encoded = Some(last_frame);
        inner.video_health.lock().frame(last_frame, false);
        let notice = crate::network::host_notice(
            &crate::network::NetworkStatus {
                needs_sign_in: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        control::write_message(&mut peer, &Message::Notice(notice.clone())).unwrap();
        let accept: Accept = serde_json::from_value(serde_json::json!({
            "session": 7, "token": "00000000000000000000000000000000",
            "codec": "h264-baseline", "width": 64, "height": 64, "fps": 30,
            "bitrate_kbps": 2000, "encoder": "test", "audio": null, "relay": false
        }))
        .unwrap();
        let (done, timeout) = mpsc::channel();
        let stop_inner = inner.clone();
        let watchdog = std::thread::spawn(move || {
            if timeout.recv_timeout(Duration::from_secs(1)).is_err() {
                stop_inner.stop.store(true, Ordering::Release);
            }
        });
        let outcome = control_loop(&inner, &mut tcp, &accept);
        let _ = done.send(());
        watchdog.join().unwrap();
        let _ = tcp.shutdown(Shutdown::Both);
        assert!(
            matches!(outcome, Outcome::Ended(-1, ref message) if message.contains("Video stopped arriving"))
        );
        let events: Vec<_> = received.try_iter().collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::Notice(message) if message == &notice.message)));
        assert!(events.iter().all(|event| !matches!(event, Event::Network(status) if status.needs_sign_in || status.portal_url.is_some())));
    }

    #[test]
    fn policer_backoff_keeps_relay_preparation_needed_until_quality_recovers() {
        let mut stats = Stats {
            requested_bitrate_kbps: 20_000,
            wire_budget_kbps: 2009,
            applied_bitrate_kbps: 844,
            received_fps: 19.8,
            mbps: 1.16,
            application_limited: false,
            udp_damage: true,
            ..Default::default()
        };
        let report = Report {
            fps: 19.8,
            ..Default::default()
        };
        assert!(
            !udp_quality_recovered(&stats, &report),
            "a policer cut cleared packet loss while picture quality stayed limited"
        );
        stats.wire_budget_kbps = 20_000;
        assert!(
            !udp_quality_recovered(&stats, &report),
            "FEC still consumes the requested picture budget"
        );
        stats.applied_bitrate_kbps = 13_220;
        stats.mbps = 13.0;
        assert!(udp_quality_recovered(&stats, &report));
        stats.wire_budget_kbps = 2009;
        stats.applied_bitrate_kbps = 844;
        stats.application_limited = true;
        stats.mbps = 0.02;
        assert!(
            udp_quality_recovered(&stats, &report),
            "an idle desktop can withdraw a preparation"
        );
    }

    #[test]
    fn clean_capacity_limited_udp_recovers_after_damage_memory_expires() {
        let mut stats = Stats {
            requested_bitrate_kbps: 20_000,
            wire_budget_kbps: 2009,
            applied_bitrate_kbps: 844,
            received_fps: 19.8,
            mbps: 1.16,
            application_limited: false,
            udp_damage: true,
            ..Default::default()
        };
        let mut report = Report {
            fps: 19.8,
            ..Default::default()
        };
        assert!(!udp_quality_recovered(&stats, &report));
        stats.udp_damage = false;
        assert!(
            udp_quality_recovered(&stats, &report),
            "expired damage evidence kept relay preparation alive on clean slow UDP"
        );
        report.loss_pct = 5.0;
        assert!(!udp_quality_recovered(&stats, &report));
        report.loss_pct = 0.0;
        report.frames_lost = 1;
        assert!(!udp_quality_recovered(&stats, &report));
        report.frames_lost = 0;
        report.fps = 0.0;
        assert!(!udp_quality_recovered(&stats, &report));
    }

    #[test]
    fn slow_grant_survives_expired_policer_damage_but_clean_udp_withdraws_offer() {
        for recurring_damage in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let (events, _received) = mpsc::channel();
            let inner = Arc::new(Inner::new(events, Arc::default(), Box::new(|| {})));
            *inner.control_writer.lock() = Some(tcp.try_clone().unwrap());
            inner.connected.store(true, Ordering::Release);
            inner.udp_heard_us.store(1, Ordering::Relaxed);
            inner.udp_video_us.store(u64::MAX, Ordering::Relaxed);
            let config = latch_relay::ClientConfig::production(
                latch_relay::Endpoint::new("localhost", 9).unwrap(),
            )
            .unwrap();
            let route = Arc::new(RelayRoute::new(7, latch_relay::Role::Viewer, Some(config)));
            route.enable_policy(true);
            *inner.relay.lock() = route.clone();
            let accept: Accept = serde_json::from_value(serde_json::json!({
                "session": 7, "token": "00000000000000000000000000000000",
                "codec": "h264-baseline", "width": 64, "height": 64, "fps": 30,
                "bitrate_kbps": 20000, "encoder": "test", "audio": null,
                "relay": true, "media_path_policy": true
            }))
            .unwrap();
            let start = Instant::now();
            route.state.lock().retry_at = start;
            let mut turn = 0;
            control_loop_at(&inner, &mut tcp, &accept, || {
                let now = start + Duration::from_millis(turn * 100);
                // The controller backs below the policer, forgets damage at
                // three seconds, then its capacity probe meets it again.
                *inner.stats.lock() = Stats {
                    requested_bitrate_kbps: 20_000,
                    wire_budget_kbps: 2009,
                    applied_bitrate_kbps: 844,
                    received_fps: 30.0,
                    mbps: 0.8,
                    application_limited: false,
                    udp_damage: turn < 30 || recurring_damage && turn >= 40,
                    ..Default::default()
                };
                *inner.feedback.lock() = Report {
                    fps: 30.0,
                    window_ms: 100,
                    ..Default::default()
                };
                inner.video_health.lock().last_encoded = Some(now);
                inner.video_health.lock().frame(now, false);
                inner.feedback_revision.fetch_add(1, Ordering::Release);
                if turn == 35 {
                    assert_eq!(
                        route.state.lock().phase,
                        RelayPhase::Preparing,
                        "damage expiry withdrew the slow grant"
                    );
                }
                if turn == 45 {
                    // Model the grant arriving after 3.7 s in flight.
                    let mut state = route.state.lock();
                    assert_eq!(state.number, 1);
                    assert_eq!(state.phase, RelayPhase::Preparing);
                    state.phase = RelayPhase::Offered;
                }
                if turn == 50 {
                    inner.stop.store(true, Ordering::Release);
                }
                turn += 1;
                now
            });
            let mut actions = Vec::new();
            loop {
                match control::read_message(&mut peer).unwrap() {
                    Message::End(_) => break,
                    Message::Relay(message) => actions.push((message.attempt, message.action)),
                    _ => {}
                }
            }
            let _ = peer.shutdown(Shutdown::Both);
            assert!(matches!(actions[0], (1, control::RelayAction::Request)));
            if recurring_damage {
                assert_eq!(actions.len(), 1, "slow grant flapped: {actions:?}");
                assert_eq!(route.state.lock().phase, RelayPhase::Offered);
            } else {
                assert_eq!(actions.len(), 2, "clean UDP kept the offer: {actions:?}");
                assert!(matches!(actions[1], (1, control::RelayAction::Pause)));
                assert_eq!(route.state.lock().phase, RelayPhase::Idle);
            }
        }
    }

    #[test]
    fn slow_preparation_keeps_the_six_second_negotiation_bound() {
        let route = RelayRoute::new(7, latch_relay::Role::Viewer, None);
        route.enable_policy(true);
        let start = Instant::now();
        {
            let mut state = route.state.lock();
            state.number = 1;
            state.phase = RelayPhase::Preparing;
            state.started = start;
        }
        assert!(
            route.maintain_at(start + Duration::from_millis(5999), true, |_| {
                panic!("preparation ended before its negotiation deadline")
            })
        );
        let mut actions = Vec::new();
        assert!(
            route.maintain_at(start + Duration::from_secs(6), true, |message| {
                if let Message::Relay(message) = message {
                    actions.push((message.attempt, message.action.clone()));
                }
                true
            })
        );
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], (1, control::RelayAction::Abort)));
        assert_eq!(route.state.lock().phase, RelayPhase::Idle);
    }

    #[test]
    fn media_deadline_tracks_pictures_even_while_complete_frames_arrive() {
        let start = Instant::now();
        let mut health = VideoHealth::default();
        health.frame(start, false);
        let before = start + MEDIA_STALL_TIMEOUT - Duration::from_millis(1);
        health.last_encoded = Some(before);
        assert!(!health.stalled(before));
        assert!(health.stalled(start + MEDIA_STALL_TIMEOUT));
        assert!(health.stall_message().contains("decoding stopped"));
        health.frame(start + MEDIA_STALL_TIMEOUT, false);
        assert!(!health.stalled(start + MEDIA_STALL_TIMEOUT));
        assert!(health.stall_message().contains("including idle frames"));
    }

    #[test]
    fn queue_budget_tracks_frame_interval_with_bounds() {
        for (fps, ms) in [(30, 100), (60, 50), (120, 25), (240, 12), (500, 12)] {
            assert_eq!(decode_max_age(fps).as_millis(), ms);
        }
        assert_eq!(decode_max_age(0), Duration::from_millis(100));
    }

    #[test]
    fn a_slow_decoder_can_resume_at_the_newest_fresh_keyframe_in_its_backlog() {
        let start = Instant::now();
        for (count, interval) in [(DECODE_QUEUE + 1, 1), (4, 10)] {
            for fresh in [true, false] {
                let inner = Arc::new(Inner::new(
                    mpsc::channel().0,
                    Arc::default(),
                    Box::new(|| {}),
                ));
                inner.stats.lock().frame_budget_ms = 10.0;
                for i in 0..count {
                    let frame = InFrame {
                        frame: i as u32,
                        keyframe: i == 0 || (fresh && i == count - 2),
                        data: vec![],
                        recovery: false,
                        host_delay: 0,
                        assembly: Duration::ZERO,
                    };
                    deliver_frame(
                        &inner,
                        frame,
                        &mut Throughput::default(),
                        &mut Arrivals::default(),
                        &mut Losses::default(),
                        start + Duration::from_millis(i as u64 * interval),
                    );
                }
                let queue = inner.queue.lock();
                assert_eq!(queue.want_keyframe, !fresh);
                let remaining: Vec<_> = queue.frames.iter().map(|(f, _)| f.frame).collect();
                let keep = if fresh { 2 } else { 0 };
                assert_eq!(
                    remaining,
                    ((count - keep) as u32..count as u32).collect::<Vec<_>>()
                );
                assert_eq!(inner.dropped.load(Ordering::Relaxed), (count - keep) as u64);
            }
        }
    }

    #[test]
    fn slow_test_decoder_emits_capacity_notice_and_stats() {
        struct Slow;
        impl video::Decoder for Slow {
            fn name(&self) -> &'static str {
                "slow test decoder"
            }
            fn decode(
                &mut self,
                _: &[u8],
                _: bool,
                _: Option<video::Frame>,
            ) -> anyhow::Result<Option<video::Frame>> {
                std::thread::sleep(Duration::from_millis(12));
                Ok(Some(video::Frame::default()))
            }
        }
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(Inner::new(
            tx,
            Arc::new(FrameSlot::default()),
            Box::new(|| {}),
        ));
        inner.stats.lock().frame_budget_ms = 10.0;
        let worker = {
            let inner = inner.clone();
            std::thread::spawn(move || {
                decode(
                    &inner,
                    Box::new(Slow),
                    Codec::H264Baseline,
                    Default::default(),
                )
            })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        for frame in 0..60 {
            inner.queue.lock().frames.push_back((
                InFrame {
                    frame,
                    data: vec![],
                    keyframe: true,
                    recovery: false,
                    host_delay: 0,
                    assembly: Duration::ZERO,
                },
                Instant::now(),
            ));
            inner.queue_cv.notify_one();
            while inner.frames.seq() <= u64::from(frame) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        inner.stop.store(true, Ordering::Release);
        inner.queue_cv.notify_all();
        worker.join().unwrap();
        let capacity = inner.stats.lock().decode_capacity_fps;
        assert!(capacity > 0 && capacity <= 90, "{capacity}");
        assert!(rx
            .try_iter()
            .any(|e| matches!(e, Event::Notice(s) if s.contains("This machine decodes about"))));
    }

    #[test]
    fn sustained_slow_decoder_is_detected_once_and_bursts_are_not() {
        let budget = Duration::from_millis(10);
        let mut load = DecodeLoad::default();
        for _ in 0..59 {
            assert_eq!(load.sample(Duration::from_millis(20), budget), None);
        }
        assert_eq!(load.sample(Duration::from_millis(20), budget), Some(50));
        assert_eq!(load.sample(Duration::from_millis(20), budget), None);
        let mut load = DecodeLoad::default();
        for i in 0..120 {
            let ms = if i == 30 { 30 } else { 5 };
            assert_eq!(load.sample(Duration::from_millis(ms), budget), None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn batch_receive_rearms_after_a_drained_burst() {
        for offload in [false, true] {
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            udp.set_nonblocking(true).unwrap();
            let mut ready = mio::net::UdpSocket::from_std(udp.try_clone().unwrap());
            let mut poll = mio::Poll::new().unwrap();
            poll.registry()
                .register(&mut ready, mio::Token(0), mio::Interest::READABLE)
                .unwrap();
            let mut events = mio::Events::with_capacity(4);
            let mut batch = latch_proto::transport::ReceiveBatch::with_offload(offload);
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = udp.local_addr().unwrap();
            for burst in 0..4 {
                let sender = tx.try_clone().unwrap();
                let child = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(10));
                    for _ in 0..8 {
                        sender.send_to(&[burst], addr).unwrap();
                    }
                });
                let start = Instant::now();
                poll.poll(&mut events, Some(Duration::from_secs(1)))
                    .unwrap();
                assert!(
                    events.iter().any(|event| event.is_readable()),
                    "missed burst {burst}, offload={offload}"
                );
                assert!(
                    start.elapsed() < Duration::from_millis(200),
                    "timer-driven receive"
                );
                child.join().unwrap();
                let mut count = 0;
                loop {
                    match receive_ready(&ready, &mut batch, &udp, |bytes, _| {
                        assert_eq!(bytes, &[burst]);
                        count += 1;
                    }) {
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("{e}"),
                    }
                }
                assert_eq!(count, 8);
            }
        }
    }

    #[test]
    fn arrivals_count_frames_and_how_unevenly_they_come() {
        let mut a = Arrivals::default();
        let t = Instant::now();
        for ms in [0, 10, 20, 30, 40] {
            a.frame(t + Duration::from_millis(ms));
        }
        let (fps, jitter) = a.take(0.05);
        assert_eq!(fps, 100.0);
        assert!(jitter < 0.01, "even gaps: {jitter}");
        for ms in [50, 52, 70, 72, 90] {
            a.frame(t + Duration::from_millis(ms));
        }
        let (_, jitter) = a.take(0.05);
        assert!(
            (jitter - 6.4).abs() < 0.01,
            "gaps 10, 2, 18, 2, 18 ms: {jitter}"
        );
        assert_eq!(a.take(1.0), (0.0, 0.0), "a new window");
    }

    #[test]
    fn video_health_distinguishes_missing_black_frozen_and_recovered_video() {
        let start = Instant::now();
        let mut h = VideoHealth::default();
        assert_eq!(h.problem(start), None);
        h.connected_at = Some(start);
        let later = start + Duration::from_secs(6);
        assert!(h.problem(later).unwrap().contains("no video has arrived"));
        h.frame(later, true);
        assert_eq!(h.problem(later), None);
        let black = later + Duration::from_secs(6);
        h.frame(black, true);
        assert!(h.problem(black).unwrap().contains("black picture"));
        h.frame(black, false);
        assert_eq!(h.problem(black), None);
        let frozen = black + Duration::from_secs(6);
        assert!(h.problem(frozen).unwrap().contains("stopped arriving"));
        h.last_error = Some("bad slice".into());
        assert!(h
            .problem(frozen)
            .unwrap()
            .contains("cannot be decoded: bad slice"));
    }

    #[test]
    fn loss_is_the_share_of_packets_fec_could_not_save() {
        let before = ReassemblyStats::default();
        let after = ReassemblyStats {
            shards_received: 90,
            shards_recovered: 8,
            shards_missing: 2,
            ..Default::default()
        };
        let (loss, recovered, raw) = loss_in_window(&before, &after);
        assert!((loss - 2.0).abs() < 1e-3);
        assert_eq!(recovered, 8);
        assert!((raw - 10.0).abs() < 1e-3);
        assert_eq!(loss_in_window(&after, &after), (0.0, 0, 0.0));
    }

    #[test]
    fn a_decoder_stuck_in_the_os_does_not_hold_the_session_open() {
        let (release, stuck) = mpsc::channel::<()>();
        let decoding = Worker::spawn("stuck-decode", move || {
            let _ = stuck.recv();
        })
        .unwrap();
        assert!(!decoding.join_within(Duration::from_millis(50)));
        drop(release);
        let decoding = Worker::spawn("decode", || {}).unwrap();
        assert!(decoding.join_within(Duration::from_secs(10)));
        let decoding = Worker::spawn("panicking-decode", || panic!("decoder bug")).unwrap();
        assert!(decoding.join_within(Duration::from_secs(10)));
    }

    #[test]
    fn the_bitrate_is_encoded_video_and_received_counts_fec_and_audio() {
        use latch_proto::audio::AudioPacketizer;
        use latch_proto::video::{OutFrame, Packetizer};
        let mut datagrams = Vec::new();
        let mut video = Packetizer::new(1);
        video.set_fec_percent(50);
        let frame = OutFrame {
            data: &[7; 100_000],
            keyframe: true,
            host_delay: 0,
        };
        video
            .packetize(&frame, |dg| datagrams.push(dg.to_vec()))
            .unwrap();
        let mut audio = AudioPacketizer::new(1);
        for seq in 0..8 {
            audio.packetize(seq * 5000, &[1; 500], |dg| datagrams.push(dg.to_vec()));
        }
        let now = Instant::now();
        let mut reassembler = Reassembler::new(1);
        let mut throughput = Throughput::default();
        for dg in &datagrams {
            let datagram = wire::parse(dg).unwrap();
            throughput.datagram(&datagram, dg.len());
            if let Datagram::Video { shard, .. } = datagram {
                reassembler.push(&shard, now);
            }
        }
        let mut hello = Vec::new();
        wire::write_hello(&mut hello, 1, None);
        throughput.datagram(&wire::parse(&hello).unwrap(), hello.len());
        while let Some(Reassembled::Frame(f)) = reassembler.poll(now) {
            throughput.frame(&f);
        }
        let (mbps, received) = throughput.take(1.0);
        assert_eq!(mbps, 0.8, "100 000 bytes of video in one second");
        let all: usize = datagrams.iter().map(Vec::len).sum();
        assert_eq!(received, all as f32 * 8.0 / 1e6);
        assert!(
            received > 1.5 * mbps,
            "parity, headers and audio: {received}"
        );
        assert_eq!(throughput.take(1.0), (0.0, 0.0), "a new window");
    }

    #[test]
    fn refusal_does_not_echo_private_host_details() {
        let reason = refusal(403, r#"{"error":"private-marker /Users/example/debug"}"#);
        assert!(reason.contains("403") && reason.contains("Sharing"));
        assert!(!reason.contains("private-marker"));
        let locked = control::end::DESKTOP_UNAVAILABLE;
        let body = |message: &str| serde_json::json!({"error": message}).to_string();
        assert_eq!(refusal(503, &body(locked)), locked);
        assert_ne!(refusal(403, &body(locked)), locked);
        assert_eq!(
            refusal(503, &body(&format!("{locked} private-marker"))),
            refusal(503, "not json")
        );
    }

    #[test]
    fn refusals_read_the_hosts_sentence() {
        assert_eq!(
            refusal(406, r#"{"ok":false,"error":"this host encodes HEVC"}"#),
            "this host encodes HEVC"
        );
        assert_eq!(refusal(500, "not json"), "the host answered HTTP 500");
    }

    #[test]
    fn hevc_is_offered_only_when_the_settings_allow_it() {
        let mut s = Settings {
            prefer_color: false,
            color: Default::default(),
            cursor: false,
            gamepads: false,
            mic: false,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            hevc: false,
            av1: false,
            audio: true,
            name: "test".into(),
            display: None,
        };
        assert!(!offer(&s).contains(&Codec::Hevc));
        assert!(offer(&s).contains(&Codec::H264Baseline));
        s.hevc = true;
        assert_eq!(
            offer(&s).contains(&Codec::Hevc),
            video::decodable().contains(&Codec::Hevc)
        );
    }

    #[test]
    fn stop_interrupts_blocked_upgrade() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let session = Session::start(
            Server {
                address: "127.0.0.1".parse().unwrap(),
                port,
            },
            Settings {
                prefer_color: false,
                color: Default::default(),
                cursor: false,
                gamepads: false,
                mic: false,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 10_000,
                hevc: false,
                av1: false,
                audio: false,
                name: "test".into(),
                display: None,
            },
            Arc::new(FrameSlot::default()),
            std::sync::mpsc::channel().0,
            || {},
        );
        let (mut server_sock, _) = listener.accept().unwrap();
        server_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        use std::io::Read;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            server_sock.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let start = Instant::now();
        session.stop();
        while !session.finished() {
            if start.elapsed() > Duration::from_secs(3) {
                panic!("session did not finish within 3 seconds of stop");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(server_sock);
    }

    #[test]
    fn transient_pre_accept_end_keeps_automatic_reconnect() {
        for (code, stage) in [
            (control::end::TRANSPORT_FAILED, "connecting"),
            (control::end::CAPTURE_FAILED, "starting"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let host = std::thread::spawn(move || {
                use std::io::Read;
                let (mut tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    tcp.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                // Consume the request body before closing, preserving the End on Windows.
                let head = String::from_utf8(head).unwrap();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                tcp.read_exact(&mut vec![0; length]).unwrap();
                tcp.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {}\r\n\r\n", control::UPGRADE).as_bytes()).unwrap();
                control::write_message(
                    &mut tcp,
                    &Message::End(control::End {
                        code,
                        message: "preparation refused".into(),
                    }),
                )
                .unwrap();
                // The viewer may retain the failed session for the retry overlay.
                // The host must see EOF even before Stop or Drop.
                assert_eq!(tcp.read(&mut [0]).unwrap(), 0);
            });
            let (tx, events) = mpsc::channel();
            let session = Session::start_with_relay(
                Server {
                    address: address.ip(),
                    port: address.port(),
                },
                Settings {
                    prefer_color: false,
                    color: Default::default(),
                    cursor: false,
                    gamepads: false,
                    mic: false,
                    width: 64,
                    height: 64,
                    fps: 30,
                    bitrate_kbps: 1000,
                    hevc: false,
                    av1: false,
                    audio: false,
                    name: "test".into(),
                    display: None,
                },
                Arc::new(FrameSlot::default()),
                tx,
                || {},
                None,
            );
            let failed = events
                .iter()
                .find(|event| matches!(event, Event::Failed { .. }))
                .unwrap();
            host.join().unwrap();
            session.stop();
            assert!(matches!(failed, Event::Failed { stage: actual, .. } if actual == stage));
        }
    }

    #[test]
    fn decoded_picture_updates_session_stats_dimensions() {
        let (tx, _rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel();
        let frames = Arc::new(FrameSlot::default());
        let inner = Arc::new(Inner::new(
            tx,
            frames,
            Box::new(move || {
                let _ = wake_tx.send(());
            }),
        ));
        {
            let mut stats = inner.stats.lock();
            stats.width = 64;
            stats.height = 64;
        }

        struct FakeDecoder;
        impl video::Decoder for FakeDecoder {
            fn decode(
                &mut self,
                _annexb: &[u8],
                _idr: bool,
                spare: Option<video::Frame>,
            ) -> anyhow::Result<Option<video::Frame>> {
                let mut f = spare.unwrap_or_default();
                f.width = 128;
                f.height = 64;
                Ok(Some(f))
            }
            fn name(&self) -> &'static str {
                "fake"
            }
        }

        let in_frame = InFrame {
            frame: 1,
            data: vec![0, 0, 0, 1],
            keyframe: true,
            recovery: false,
            host_delay: 0,
            assembly: Duration::ZERO,
        };
        inner
            .queue
            .lock()
            .frames
            .push_back((in_frame, Instant::now()));

        let inner_clone = inner.clone();
        let handle = std::thread::spawn(move || {
            decode(
                &inner_clone,
                Box::new(FakeDecoder),
                Codec::H264Baseline,
                Default::default(),
            );
        });

        let decoded = wake_rx.recv_timeout(Duration::from_secs(10));
        inner.stop.store(true, Ordering::Release);
        inner.queue_cv.notify_all();
        handle.join().unwrap();

        decoded.expect("decoder did not publish a frame");
        assert_eq!(inner.stats.lock().width, 128);
        assert_eq!(inner.stats.lock().height, 64);
    }

    /// Feeds `decoder` `frames` access units, every one a keyframe, as a
    /// stream of `codec`, and returns what the session would renegotiate.
    fn give_up_on(
        codec: Codec,
        decoder: Box<dyn video::Decoder>,
        frames: u32,
    ) -> Option<(Codec, String)> {
        let (tx, _rx) = mpsc::channel();
        let inner = Arc::new(Inner::new(
            tx,
            Arc::new(FrameSlot::default()),
            Box::new(|| {}),
        ));
        // Exercise call-count probation with the frame budget of a 30 fps stream.
        inner.stats.lock().frame_budget_ms = 1000.0 / 30.0;
        let worker = {
            let inner = inner.clone();
            std::thread::spawn(move || {
                // Keep thread startup outside the queued-frame age.
                for frame in 0..frames {
                    inner.queue.lock().frames.push_back((
                        InFrame {
                            frame,
                            data: vec![0, 0, 0, 1],
                            keyframe: true,
                            recovery: false,
                            host_delay: 0,
                            assembly: Duration::ZERO,
                        },
                        Instant::now(),
                    ));
                }
                decode(&inner, decoder, codec, Default::default());
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        // An empty queue can still have a decode in progress. Completion or a
        // waiter on the empty queue proves the last result has been handled.
        while !worker.is_finished() && !inner.queue_cv.notify_one() {
            assert!(
                Instant::now() < deadline,
                "decoder did not finish its inputs"
            );
            std::thread::yield_now();
        }
        inner.stop.store(true, Ordering::Release);
        inner.queue_cv.notify_all();
        worker.join().unwrap();
        assert_eq!(inner.dropped.load(Ordering::Relaxed), 0);
        let given_up = inner.renegotiate.lock().take().map(|(c, why, _)| (c, why));
        given_up
    }

    #[test]
    fn all_unmatched_batches_request_keyframes_and_renegotiate() {
        struct OwnTimes(Arc<Mutex<Vec<u8>>>);
        impl video::Decoder for OwnTimes {
            fn decode(
                &mut self,
                _: &[u8],
                _: bool,
                _: Option<video::Frame>,
            ) -> anyhow::Result<Option<video::Frame>> {
                unreachable!("timestamped session interface")
            }
            fn decode_frames(
                &mut self,
                bytes: &[u8],
                _: bool,
                _: i64,
                _: Option<video::Frame>,
            ) -> anyhow::Result<Vec<(i64, video::Frame)>> {
                let mut inputs = self.0.lock();
                inputs.push(bytes[0]);
                // A decoder deriving its own clock never echoes our input times.
                let time = inputs.len() as i64 * 166666;
                Ok(vec![(time, video::Frame::default())])
            }
            fn name(&self) -> &'static str {
                "decoder with its own sample clock"
            }
        }
        let (events, _) = mpsc::channel();
        let inner = Arc::new(Inner::new(
            events,
            Arc::new(FrameSlot::default()),
            Box::new(|| {}),
        ));
        for frame in 0..HARDWARE_ERRORS * 2 {
            inner.queue.lock().frames.push_back((
                InFrame {
                    frame,
                    data: vec![frame as u8],
                    keyframe: frame % 2 == 0,
                    recovery: false,
                    host_delay: 0,
                    assembly: Duration::ZERO,
                },
                Instant::now(),
            ));
        }
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let (done, finished) = mpsc::channel();
        let worker = {
            let inner = inner.clone();
            let inputs = inputs.clone();
            std::thread::spawn(move || {
                decode(
                    &inner,
                    Box::new(OwnTimes(inputs)),
                    Codec::Hevc,
                    Default::default(),
                );
                let _ = done.send(());
            })
        };
        let recovered = finished.recv_timeout(Duration::from_secs(5));
        inner.stop.store(true, Ordering::Release);
        inner.queue_cv.notify_all();
        worker.join().unwrap();
        recovered.expect("all-unmatched output must trigger decoder recovery");
        let (codec, why, kind) = inner.renegotiate.lock().take().expect("renegotiation");
        assert_eq!(codec, Codec::Hevc);
        assert_eq!(kind, video::FailureKind::Decode);
        assert!(
            why.contains(&format!("failed {HARDWARE_ERRORS} times")),
            "{why}"
        );
        assert!(why.contains("no matching sample time"), "{why}");
        assert_eq!(
            *inputs.lock(),
            (0..HARDWARE_ERRORS)
                .map(|i| (i * 2) as u8)
                .collect::<Vec<_>>(),
            "keyframe requests must skip the queued P pictures"
        );
        assert_eq!(
            inner.dropped.load(Ordering::Relaxed),
            u64::from(HARDWARE_ERRORS - 1)
        );
        assert_eq!(
            inner.stats.lock().decoder_discarded_frames,
            u64::from(HARDWARE_ERRORS)
        );
        assert_eq!(inner.stats.lock().decoder_pending_frames, 0);
        assert_eq!(inner.frames.seq(), 0);
    }

    struct Failing(bool);
    impl video::Decoder for Failing {
        fn decode(
            &mut self,
            _: &[u8],
            _: bool,
            _: Option<video::Frame>,
        ) -> anyhow::Result<Option<video::Frame>> {
            anyhow::ensure!(self.0, "the driver fell over");
            Ok(None)
        }
        fn name(&self) -> &'static str {
            "test hardware"
        }
    }

    #[test]
    fn a_fatal_device_failure_renegotiates_without_repeated_driver_calls() {
        struct Removed;
        impl video::Decoder for Removed {
            fn decode(
                &mut self,
                _: &[u8],
                _: bool,
                _: Option<video::Frame>,
            ) -> anyhow::Result<Option<video::Frame>> {
                Err(video::HardwareFailed("device removed".into()).into())
            }
            fn name(&self) -> &'static str {
                "removed hardware"
            }
        }
        let (codec, why) = give_up_on(Codec::Hevc, Box::new(Removed), 1).expect("renegotiation");
        assert_eq!(codec, Codec::Hevc);
        assert!(why.contains("device removed"));
    }

    #[test]
    fn a_failing_hardware_decoder_is_given_up_for_another_codec() {
        let (codec, why) = give_up_on(Codec::Hevc, Box::new(Failing(false)), 3).expect("gave up");
        assert_eq!(codec, Codec::Hevc);
        assert!(why.contains("the driver fell over"), "{why}");
        let (codec, why) = give_up_on(Codec::Av1, Box::new(Failing(true)), 10).expect("gave up");
        assert_eq!(codec, Codec::Av1);
        assert!(why.contains("no picture for 10"), "{why}");
        // Short of the limits it is still trusted.
        assert!(give_up_on(Codec::H264High, Box::new(Failing(false)), 2).is_none());
        assert!(give_up_on(Codec::H264High, Box::new(Failing(true)), 9).is_none());
        // Baseline has latch-codec behind it, not another codec.
        assert!(give_up_on(Codec::H264Baseline, Box::new(Failing(false)), 12).is_none());

        struct Healthy;
        impl video::Decoder for Healthy {
            fn decode(
                &mut self,
                _: &[u8],
                _: bool,
                spare: Option<video::Frame>,
            ) -> anyhow::Result<Option<video::Frame>> {
                Ok(Some(spare.unwrap_or_default()))
            }
            fn name(&self) -> &'static str {
                "healthy hardware"
            }
        }
        assert!(give_up_on(Codec::Hevc, Box::new(Healthy), 12).is_none());
    }
}

#[cfg(test)]
mod media_policy_tests {
    use super::*;

    #[test]
    fn coarse_control_turns_complete_return_probes_within_the_probe_window() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        for turn_ms in [16, 30] {
            for kbps in [2000, 22_000, 60_000] {
                let route = RelayRoute::new(7, latch_relay::Role::Host, None);
                route.enable_policy(true);
                let start = Instant::now();
                {
                    let mut state = route.state.lock();
                    route.activate(&mut state);
                    let mut probe = UdpProbe::policy(0, kbps, 1200);
                    probe.started = start;
                    probe.paced_at = start;
                    state.udp_probe = Some(probe);
                }
                let mut finished = None;
                let mut previous = 0;
                for elapsed_ms in (0..=950).step_by(turn_ms) {
                    let now = start + Duration::from_millis(elapsed_ms);
                    assert!(route.reassess_udp_at(now, &udp, target, kbps, |_| true));
                    let state = route.state.lock();
                    let probe = state.udp_probe.as_ref().unwrap();
                    let burst_bytes = u64::from(probe.sent - previous) * 1280;
                    assert!(burst_bytes <= u64::from(kbps) * 40 / 8 + 1280);
                    previous = probe.sent;
                    if probe.sent == probe.packets() {
                        finished = Some(elapsed_ms);
                        break;
                    }
                }
                let state = route.state.lock();
                let probe = state.udp_probe.as_ref().unwrap();
                assert!(
                    finished.is_some(),
                    "{turn_ms} ms turns at {kbps} kbps sent {}/{} packets",
                    probe.sent,
                    probe.packets()
                );
                eprintln!(
                    "{turn_ms} ms turns at {kbps} kbps completed {} packets in {} ms",
                    probe.sent,
                    finished.unwrap()
                );
            }
        }
    }

    #[test]
    fn legacy_high_rate_probe_keeps_the_original_batch_and_coarse_turn_delivery() {
        let mut probe = UdpProbe::new(0, 50_000);
        let start = probe.started;
        let now = start + UDP_PROBE_SETTLE + Duration::from_millis(500);
        assert_eq!(probe.send_until(now), 2048);
        probe.sent = 0;
        for elapsed_ms in (0..=1250).step_by(16) {
            probe.sent =
                probe.send_until(start + UDP_PROBE_SETTLE + Duration::from_millis(elapsed_ms));
        }
        assert_eq!(probe.sent, probe.packets());
        assert!(probe.healthy(probe.sent, 1_000_000));
    }

    #[test]
    fn return_delivery_must_reach_ninety_percent_of_the_relay_mean() {
        let mut probe = UdpProbe::policy(0, 22_000, 1200);
        probe.relay_kbps = 20_000;
        probe.sent = probe.packets();
        assert!(
            !probe.healthy(probe.sent, 960_000),
            "buffered 12 Mbps UDP displaced a 20 Mbps relay"
        );
        assert!(!probe.healthy(probe.sent, 650_000));
        assert!(probe.healthy(probe.sent, 630_000));
        assert!(probe.healthy(probe.sent, 600_000));
    }

    #[test]
    fn sized_probe_wire_limits_accept_one_million_two_hundred_fifty_thousand_kbps() {
        for kbps in [1999, 2000, 1_250_000, 1_250_001] {
            let route = RelayRoute::new(7, latch_relay::Role::Viewer, None);
            route.enable_policy(true);
            {
                let mut state = route.state.lock();
                state.number = 1;
                route.activate(&mut state);
            }
            let message = route.message(
                1,
                control::RelayAction::UdpProbeSized {
                    first: 0,
                    kbps,
                    datagram_size: 576,
                },
            );
            let mut bytes = Vec::new();
            control::write_message(&mut bytes, &message).unwrap();
            let Message::Relay(message) = control::read_message(&mut bytes.as_slice()).unwrap()
            else {
                panic!("relay control");
            };
            let mut ready = false;
            route.handle(message, |_| {
                ready = true;
                true
            });
            assert_eq!(ready, (2000..=1_250_000).contains(&kbps), "{kbps} kbps");
        }
    }

    #[test]
    fn statistics_do_not_discard_pending_delivery_feedback() {
        let mut throughput = Throughput {
            received: 1000,
            feedback_received: 1000,
            video: 1000,
            ..Default::default()
        };
        throughput.take(0.25);
        assert_eq!(throughput.feedback_received, 1000);
        throughput.received += 2000;
        throughput.feedback_received += 2000;
        throughput.take(0.25);
        assert_eq!(std::mem::take(&mut throughput.feedback_received), 3000);
        assert_eq!(throughput.take(0.25), (0.0, 0.0));
    }

    #[test]
    fn first_relay_ack_has_setup_and_large_frame_allowances_then_uses_progress() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.enable_policy(true);
        let mut state = route.state.lock();
        route.activate(&mut state);
        state.ack_rtt = Duration::from_millis(400);
        state.frame_send_time = Duration::from_millis(150);
        assert_eq!(route.ack_deadline(&state), Duration::from_millis(1050));
        state.ack_rtt = Duration::ZERO;
        assert_eq!(route.ack_deadline(&state), Duration::from_millis(900));
        state.ack_rtt = Duration::from_millis(10);
        state.ack_base = state.ack_rtt;
        state.frame_send_time = Duration::ZERO;
        assert_eq!(route.ack_deadline(&state), Duration::from_millis(350));
    }

    #[test]
    fn first_relay_ack_deadline_caps_slow_setup_and_frame_serialization() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.enable_policy(true);
        {
            let mut state = route.state.lock();
            route.activate(&mut state);
            state.ack_rtt = Duration::from_secs(20);
            state.frame_send_time = Duration::from_secs(4);
            assert_eq!(route.ack_deadline(&state), Duration::from_secs(3));
            state.frame_pending = Some(Instant::now() - Duration::from_secs(3));
        }
        let mut aborted = false;
        assert!(route.maintain(false, |message| {
            aborted |= matches!(
                message,
                Message::Relay(control::RelayControl {
                    action: control::RelayAction::Abort,
                    ..
                })
            );
            true
        }));
        assert!(aborted);
        assert!(!route.active());
        assert_eq!(
            route.path_state().reason,
            PathReason::RelayUnavailable(RelayFailure::Stalled)
        );
    }

    #[test]
    fn network_diagnoses_refine_path_reason_and_clear_after_network_change() {
        let route = RelayRoute::new(7, latch_relay::Role::Viewer, None);
        let since = route.path_state().since;
        for (failure, reason) in [
            (
                latch_relay::Failure::CaptivePortal,
                PathReason::CaptivePortal,
            ),
            (
                latch_relay::Failure::TlsInterception {
                    issuer: "Test CA".into(),
                },
                PathReason::TlsInterception,
            ),
            (
                latch_relay::Failure::ProxyAuthenticationRequired,
                PathReason::ProxyAuth,
            ),
            (
                latch_relay::Failure::ProxyRefused { status: 403 },
                PathReason::ProxyRequired,
            ),
        ] {
            {
                let mut state = route.state.lock();
                state.failure = Some(failure);
                state.phase = RelayPhase::Preparing;
                state.path.reason = PathReason::DatagramSize { bytes: 576 };
            }
            assert_eq!(route.display_path_state().reason, reason);
            assert_eq!(
                route.path_state().reason,
                PathReason::DatagramSize { bytes: 576 }
            );
            assert_eq!(route.display_path_state().since, since);
            route.state.lock().phase = RelayPhase::Idle;
            assert_eq!(
                route.display_path_state().reason,
                PathReason::DatagramSize { bytes: 576 }
            );
        }
        route.retry_after_network_change();
        assert_eq!(
            route.display_path_state().reason,
            PathReason::DatagramSize { bytes: 576 }
        );
    }

    #[test]
    fn activation_preserves_carrier_and_proxy_and_reset_clears_connection_info() {
        let route = RelayRoute::new(7, latch_relay::Role::Viewer, None);
        for (relay_carrier, carrier) in [
            (latch_relay::Carrier::Native, Carrier::Tls),
            (latch_relay::Carrier::WebSocket, Carrier::WebSocket),
        ] {
            for via_proxy in [false, true] {
                {
                    let mut state = route.state.lock();
                    state.connection_info = Some(latch_relay::ConnectionInfo {
                        carrier: relay_carrier,
                        via_proxy,
                        reduced_mss: false,
                        reduced_mss_reason: None,
                        reduced_mss_value: None,
                        earlier_failures: Vec::new(),
                    });
                    state.failure = Some(latch_relay::Failure::ProxyAuthenticationRequired);
                    route.activate(&mut state);
                }
                assert_eq!(route.display_path_state().reason, PathReason::UdpStalled);
                assert_eq!(route.path_state().carrier, Some(carrier));
                assert_eq!(route.path_state().via_proxy, via_proxy);
                route.reset(&mut route.state.lock());
                assert!(route.connection_info().is_none());
                assert_eq!(route.path_state().carrier, None);
                assert!(!route.path_state().via_proxy);
            }
        }
    }

    #[test]
    fn network_diagnosis_is_cached_across_policy_and_display_reads() {
        let config = latch_relay::ClientConfig::production(
            latch_relay::Endpoint::new("localhost", 9).unwrap(),
        )
        .unwrap();
        let route = RelayRoute::new(7, latch_relay::Role::Viewer, Some(config));
        let checked = Instant::now();
        *route.diagnosis.lock() = Some((checked, Default::default()));
        for _ in 0..10 {
            route.path_state();
            route.display_path_state();
            route.network_status();
        }
        assert_eq!(route.diagnosis.lock().as_ref().unwrap().0, checked);
    }

    #[test]
    fn status_reports_local_preparation_probe_and_committed_path_age() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.enable_policy(true);
        let since = Instant::now() - Duration::from_secs(2);
        {
            let mut state = route.state.lock();
            state.phase = RelayPhase::Preparing;
            state.path.since = since;
        }
        let path = route.path_state();
        assert_eq!(path.activity, Some(PathActivity::PreparingRelay));
        assert_eq!(path.path, MediaPath::TailscaleUdp(UdpPath::Unknown));
        assert!(path.age() >= Duration::from_secs(2));
        assert_eq!(path.since, since);
        {
            let mut state = route.state.lock();
            route.activate(&mut state);
            state.udp_probe = Some(UdpProbe::policy(0, 2000, 1200));
        }
        assert_eq!(route.path_state().activity, Some(PathActivity::TestingUdp));
        assert_eq!(route.path_state().udp_probe_kbps, Some(2000));
        route.state.lock().udp_probe = None;
        assert_eq!(route.path_state().activity, None);
    }

    #[test]
    fn probe_rate_uses_delivery_and_reserves_budget_with_bounded_pacing_credit() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.enable_policy(true);
        {
            let mut state = route.state.lock();
            state.number = 1;
            route.activate(&mut state);
            state.next_probe = Instant::now();
            state.relay_delivery.push_back((Instant::now(), 20_000));
        }
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        route.reassess_udp(&udp, udp.local_addr().unwrap(), 1_000_000, |_| true);
        let first = {
            let mut state = route.state.lock();
            let probe = state.udp_probe.as_mut().unwrap();
            assert_eq!(probe.kbps, 22_000);
            assert!(usize::from(probe.first) + probe.seen.len() < 0x8000);
            probe.first
        };
        route.handle(
            control::RelayControl {
                session: 7,
                attempt: 1,
                action: control::RelayAction::UdpProbeReady { first },
            },
            |_| true,
        );
        {
            let mut state = route.state.lock();
            let probe = state.udp_probe.as_mut().unwrap();
            probe.started -= Duration::from_millis(300);
            probe.paced_at -= Duration::from_secs(1);
        }
        let budget = route.relay_media_budget(50_000);
        assert!(
            budget <= 2_000,
            "UDP reservation did not lower relay budget {budget}"
        );
        route.reassess_udp(&udp, udp.local_addr().unwrap(), 1_000_000, |_| true);
        let state = route.state.lock();
        let probe = state.udp_probe.as_ref().unwrap();
        assert!(
            probe.sent > 0 && probe.sent <= 86,
            "late control turn dumped {} packets",
            probe.sent
        );
        assert!(state.next_probe >= probe.started + Duration::from_secs(29));
    }

    #[test]
    fn relay_ack_growth_cancels_a_return_probe_and_datagram_changes_do_not_change_route_revision() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.enable_policy(true);
        {
            let mut state = route.state.lock();
            state.number = 1;
            route.activate(&mut state);
            state.udp_probe = Some(UdpProbe::policy(0, 20_000, 1200));
            state.ack_base = Duration::from_millis(10);
            state.ack_rtt = Duration::from_millis(200);
        }
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut cancelled = false;
        route.reassess_udp(&udp, udp.local_addr().unwrap(), 50_000, |message| {
            cancelled = matches!(
                message,
                Message::Relay(control::RelayControl {
                    action: control::RelayAction::UdpProbeCancel { first: 0 },
                    ..
                })
            );
            true
        });
        assert!(cancelled);
        assert!(route.state.lock().next_probe >= Instant::now() + Duration::from_secs(59));
        // Once sending finishes, ACK jitter cannot invalidate the already
        // received measurement while its report crosses the control lane.
        {
            let mut state = route.state.lock();
            let mut probe = UdpProbe::policy(16, 20_000, 1200);
            probe.sent = probe.packets();
            state.udp_probe = Some(probe);
        }
        route.reassess_udp(&udp, udp.local_addr().unwrap(), 50_000, |_| {
            panic!("completed probe was cancelled")
        });
        assert!(route.state.lock().udp_probe.is_some());
        assert_eq!(route.relay_media_budget(25_000), 25_000);
        route.state.lock().video_backpressure = Some(Instant::now());
        assert!(route.video_backpressured());
        route.state.lock().video_backpressure = Some(Instant::now() - Duration::from_millis(400));
        assert!(route.video_backpressured());
        route.state.lock().video_backpressure = Some(Instant::now() - Duration::from_secs(1));
        assert!(!route.video_backpressured());
        let revision = route.revision();
        route.set_datagram_size(800);
        assert_eq!(route.revision(), revision);
        assert_eq!(route.audio_datagram_size(), 1000);
        let now = Instant::now();
        {
            let mut state = route.state.lock();
            state.priority_since = now - Duration::from_millis(100);
            state.priority_bytes = 10_000;
        }
        assert_eq!(route.priority_budget_kbps(now), Some(944));
        assert_eq!(
            route.priority_budget_kbps(now + Duration::from_millis(100)),
            Some(856)
        );
        route.shutdown();
        assert_eq!(route.audio_datagram_size(), 800);
    }

    #[test]
    fn negotiated_grant_starts_are_bounded_to_sixty_per_rolling_hour() {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(
                CertificateDer::from_pem_slice(include_bytes!("../../relay/tests/certs/ca.pem"))
                    .unwrap(),
            )
            .unwrap();
        let config = latch_relay::ClientConfig::with_roots(
            latch_relay::Endpoint::new("localhost", 1).unwrap(),
            roots,
        )
        .unwrap();
        let route = RelayRoute::new(7, latch_relay::Role::Host, Some(config));
        route.enable_policy(true);
        route.state.lock().grant_starts.extend([Instant::now(); 60]);
        let mut delayed = false;
        route.handle(
            control::RelayControl {
                session: 7,
                attempt: 1,
                action: control::RelayAction::Request,
            },
            |message| {
                delayed = matches!(
                    message,
                    Message::Relay(control::RelayControl {
                        action: control::RelayAction::RetryAfter { millis: 30_000 },
                        ..
                    })
                );
                true
            },
        );
        assert!(delayed);
        assert!(!route.pending());
    }

    #[test]
    fn old_peers_in_both_roles_keep_legacy_dwell_backoff_cooldown_and_uncancelled_preparation() {
        for role in [latch_relay::Role::Host, latch_relay::Role::Viewer] {
            let route = RelayRoute::new(7, role, None);
            assert!(!route.policy_enabled());
            assert_eq!(route.state.lock().probe_delay, Duration::from_secs(60));
            assert_eq!(route.handoff_cooldown(), Duration::from_secs(2));
            {
                let mut state = route.state.lock();
                route.activate(&mut state);
                assert!(state.next_probe >= state.started + Duration::from_secs(60));
                state.switchbacks.extend([Instant::now(); 3]);
                route.reset(&mut state);
                assert!(
                    state.retry_at.saturating_duration_since(Instant::now())
                        > Duration::from_millis(1900)
                );
                state.phase = RelayPhase::Preparing;
            }
            route.maintain(false, |_| panic!("legacy preparation was cancelled"));
            assert!(route.pending());
        }
    }

    #[test]
    fn an_old_host_keeps_one_second_stalls_two_second_damage_and_five_second_limiting() {
        let start = Instant::now();
        for (damage, limited, threshold) in [
            (false, false, 1000),
            (true, false, 2000),
            (false, true, 5000),
        ] {
            let mut fallback = LegacyFallback::default();
            for ms in (0..=threshold).step_by(50) {
                let report = Report {
                    fps: 60.0,
                    frames_lost: u64::from(damage),
                    ..Default::default()
                };
                assert_eq!(
                    fallback.wanted(
                        start + Duration::from_millis(ms),
                        if damage || limited {
                            Duration::ZERO
                        } else {
                            Duration::from_millis(ms)
                        },
                        &report,
                        limited
                    ),
                    ms == threshold
                );
            }
        }
    }

    #[test]
    fn cleared_preparation_cancels_before_offer_without_changing_the_media_state_and_backs_off() {
        let route = RelayRoute::new(7, latch_relay::Role::Viewer, None);
        route.enable_policy(true);
        let initial = route.path_state();
        for expected_seconds in [2, 4, 8, 16, 30] {
            route.state.lock().phase = RelayPhase::Preparing;
            let mut paused = false;
            route.maintain(false, |message| {
                paused = matches!(
                    message,
                    Message::Relay(control::RelayControl {
                        action: control::RelayAction::Pause,
                        ..
                    })
                );
                true
            });
            assert!(paused);
            assert!(!route.pending());
            assert_eq!(route.path_state(), initial);
            let remaining = route
                .state
                .lock()
                .retry_at
                .saturating_duration_since(Instant::now());
            assert!(remaining > Duration::from_millis(expected_seconds * 1000 - 100));
        }
    }

    #[test]
    fn high_rtt_video_stall_and_recovery_graces_allow_keyframe_round_trips() {
        let start = Instant::now();
        let health = VideoHealth {
            last_encoded: Some(start),
            ..Default::default()
        };
        for one_way in [150, 300] {
            let rtt = Duration::from_millis(one_way * 2);
            let grace =
                Duration::from_millis(700).max(rtt * 2 + Duration::from_secs_f64(2.0 / 30.0));
            assert!(!health.network_stalled(
                start,
                start + grace - Duration::from_millis(1),
                30,
                rtt
            ));
            assert!(health.network_stalled(start, start + grace, 30, rtt));
        }
    }

    #[test]
    fn sized_udp_padding_waits_for_ready_and_reports_from_first_arrival() {
        let host = RelayRoute::new(7, latch_relay::Role::Host, None);
        let viewer = RelayRoute::new(7, latch_relay::Role::Viewer, None);
        for route in [&host, &viewer] {
            route.enable_policy(true);
            let mut state = route.state.lock();
            state.number = 1;
            route.activate(&mut state);
            state.relay_delivery.push_back((Instant::now(), 2000));
            state.next_probe = Instant::now();
        }
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut announced = None;
        host.reassess_udp(&udp, udp.local_addr().unwrap(), 2000, |message| {
            if let Message::Relay(message) = message {
                announced = Some(message.clone());
            }
            true
        });
        {
            let mut state = host.state.lock();
            let probe = state.udp_probe.as_mut().unwrap();
            assert!(!probe.ready);
            probe.started -= Duration::from_millis(500);
        }
        host.reassess_udp(&udp, udp.local_addr().unwrap(), 2000, |_| true);
        assert_eq!(host.state.lock().udp_probe.as_ref().unwrap().sent, 0);
        let mut ready = None;
        viewer.handle(announced.unwrap(), |message| {
            if let Message::Relay(message) = message {
                assert!(matches!(
                    message.action,
                    control::RelayAction::UdpProbeReady { .. }
                ));
                ready = Some(message.clone());
            }
            true
        });
        host.handle(ready.unwrap(), |_| true);
        {
            let mut state = host.state.lock();
            let probe = state.udp_probe.as_mut().unwrap();
            assert!(probe.ready);
            probe.started -= Duration::from_millis(200);
            probe.paced_at = Instant::now() - Duration::from_millis(5);
            probe.credit = 1280.0;
        }
        host.reassess_udp(&udp, udp.local_addr().unwrap(), 2000, |_| true);
        assert!(host.state.lock().udp_probe.as_ref().unwrap().sent > 0);

        {
            let mut state = viewer.state.lock();
            let probe = state.udp_probe.as_mut().unwrap();
            probe.started = Instant::now() - Duration::from_secs(3);
            probe.first_received = Some(Instant::now());
        }
        viewer.maintain(false, |_| {
            panic!("reported before its receive window ended")
        });
        assert!(viewer.state.lock().udp_probe.is_some());
        {
            let mut state = viewer.state.lock();
            state.udp_probe.as_mut().unwrap().first_received =
                Some(Instant::now() - Duration::from_millis(2100));
        }
        let mut reported = false;
        viewer.maintain(false, |message| {
            reported = matches!(
                message,
                Message::Relay(control::RelayControl {
                    action: control::RelayAction::UdpProbeResult { .. },
                    ..
                })
            );
            true
        });
        assert!(reported);
    }

    #[test]
    fn flapping_udp_has_at_most_three_measured_returns_per_minute() {
        let route = RelayRoute::new(7, latch_relay::Role::Host, None);
        route.enable_policy(true);
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        for attempt in 1..=4 {
            {
                let mut state = route.state.lock();
                state.number = attempt;
                route.activate(&mut state);
                state.relay_delivery.push_back((Instant::now(), 60_000));
                state.next_probe = Instant::now();
            }
            let mut messages = Vec::new();
            route.reassess_udp(&udp, target, 60_000, |message| {
                messages.push(message.clone());
                true
            });
            if attempt == 4 {
                assert!(messages.is_empty(), "flapping bypassed the switch limit");
                assert!(route.active());
                break;
            }
            let first = {
                let mut state = route.state.lock();
                let probe = state.udp_probe.as_mut().expect("high-rate probe");
                probe.sent = probe.packets();
                probe.first
            };
            let packets = route.state.lock().udp_probe.as_ref().unwrap().packets();
            let mut direct = false;
            route.handle(
                control::RelayControl {
                    session: 7,
                    attempt,
                    action: control::RelayAction::UdpProbeResult {
                        first,
                        received: packets,
                        span_us: 600_000,
                    },
                },
                |message| {
                    direct = matches!(
                        message,
                        Message::Relay(control::RelayControl {
                            action: control::RelayAction::Direct,
                            ..
                        })
                    );
                    true
                },
            );
            assert!(direct);
            route.handle(
                control::RelayControl {
                    session: 7,
                    attempt,
                    action: control::RelayAction::DirectReady,
                },
                |_| true,
            );
            assert!(!route.active());
        }
    }

    #[test]
    fn udp_reassessment_covers_the_protocols_maximum_requested_rate() {
        for requested in [60_000, control::MAX_BITRATE_KBPS] {
            let host = RelayRoute::new(7, latch_relay::Role::Host, None);
            host.enable_policy(true);
            {
                let mut state = host.state.lock();
                host.activate(&mut state);
                state.relay_delivery.push_back((Instant::now(), requested));
                state.next_probe = Instant::now();
            }
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut sent = false;
            host.reassess_udp(&udp, udp.local_addr().unwrap(), requested, |message| {
                if let Message::Relay(control::RelayControl {
                    action: control::RelayAction::UdpProbeSized { kbps, .. },
                    ..
                }) = message
                {
                    assert_eq!(*kbps, requested.saturating_mul(11).div_ceil(10));
                    sent = true;
                }
                true
            });
            assert!(sent);
        }
    }

    #[test]
    fn decoder_stalls_and_low_frame_rates_do_not_allocate_a_relay() {
        let accepted = Instant::now();
        let mut health = VideoHealth {
            last_encoded: Some(accepted + Duration::from_secs(2)),
            ..Default::default()
        };
        assert!(!health.network_stalled(
            accepted,
            accepted + Duration::from_millis(2600),
            60,
            Duration::ZERO
        ));
        assert!(health.network_stalled(
            accepted,
            accepted + Duration::from_millis(2700),
            60,
            Duration::ZERO
        ));
        health.last_encoded = Some(accepted);
        assert!(!health.network_stalled(
            accepted,
            accepted + Duration::from_secs(1),
            1,
            Duration::ZERO
        ));
        assert!(health.network_stalled(
            accepted,
            accepted + Duration::from_secs(2),
            1,
            Duration::ZERO
        ));
    }
}
