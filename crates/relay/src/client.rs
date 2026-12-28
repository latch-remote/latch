use crate::{
    crypto::{ensure_supported_cpu, Cipher},
    invalid, timeout,
    wire::{self, TlsSocket, CHUNK, TICK},
    Attachment, AttemptFailure, Cancel, Carrier, ConnectError, ConnectionInfo, Failure, Grant,
    Lane, MssReason, ProxyConfig, SessionKeys,
};
use latch_proto::video::{InFrame, MAX_FRAME_LEN};
use rustls::pki_types::ServerName;
use std::{
    collections::VecDeque,
    fmt,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{mpsc, Arc, Condvar, Mutex, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Validated TLS hostname and public TCP port. Supply a public relay DNS hostname.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "EndpointWire", into = "EndpointWire")]
pub struct Endpoint {
    host: String,
    port: u16,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct EndpointWire {
    host: String,
    port: u16,
}
impl From<Endpoint> for EndpointWire {
    fn from(e: Endpoint) -> Self {
        Self {
            host: e.host,
            port: e.port,
        }
    }
}
impl TryFrom<EndpointWire> for Endpoint {
    type Error = io::Error;
    fn try_from(e: EndpointWire) -> io::Result<Self> {
        Self::new(e.host, e.port)
    }
}
impl Endpoint {
    pub fn new(host: impl Into<String>, port: u16) -> io::Result<Self> {
        let host = host.into();
        if port == 0
            || host.is_empty()
            || host.len() > 253
            || !host.is_ascii()
            || host.contains(['/', ':', '@', '\\'])
            || host.bytes().any(|c| c.is_ascii_whitespace())
        {
            return Err(invalid(
                "relay requires a TLS DNS hostname and nonzero port",
            ));
        }
        match ServerName::try_from(host.clone()) {
            Ok(ServerName::DnsName(_)) => Ok(Self { host, port }),
            _ => Err(invalid("relay requires a TLS DNS hostname")),
        }
    }
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
}

#[derive(Clone, Debug)]
pub struct TransportLimits {
    pub priority_queue_bytes: usize,
    pub video_queue_bytes: usize,
    pub event_queue_bytes: usize,
    pub max_frame_bytes: usize,
    pub setup_timeout: Duration,
    /// Hard frame/write/queue deadline; also the floor for the adaptive video
    /// ACK deadline, which uses that lane's RTT and is capped at five seconds.
    pub stall_timeout: Duration,
    pub idle_timeout: Duration,
}
impl Default for TransportLimits {
    fn default() -> Self {
        Self {
            priority_queue_bytes: 256 * 1024,
            video_queue_bytes: 8 * 1024 * 1024,
            event_queue_bytes: 9 * 1024 * 1024,
            max_frame_bytes: (8 * 1024 * 1024).min(MAX_FRAME_LEN),
            setup_timeout: Duration::from_secs(10),
            stall_timeout: Duration::from_millis(750),
            idle_timeout: Duration::from_secs(30),
        }
    }
}
impl TransportLimits {
    fn validate(&self) -> io::Result<()> {
        if self.priority_queue_bytes < 1280
            || self.priority_queue_bytes > 16 * 1024 * 1024
            || self.max_frame_bytes == 0
            || self.max_frame_bytes > MAX_FRAME_LEN
            || self.video_queue_bytes == 0
            || self.video_queue_bytes > MAX_FRAME_LEN
            || self.event_queue_bytes < self.max_frame_bytes + 64
            || self.event_queue_bytes > MAX_FRAME_LEN + 16 * 1024 * 1024
            || self.setup_timeout.is_zero()
            || self.setup_timeout > Duration::from_secs(60)
            || self.stall_timeout.is_zero()
            || self.stall_timeout > Duration::from_secs(5)
            || self.idle_timeout < Duration::from_millis(30)
            || self.idle_timeout > Duration::from_secs(300)
        {
            return Err(invalid("invalid relay transport limits"));
        }
        Ok(())
    }
}

/// Route preference for settings supplied by asynchronous proxy discovery.
#[derive(Clone, Copy, Debug)]
pub enum ProxyOrder {
    /// Allow direct access while reusing a recently successful proxy first.
    Automatic,
    ProxyFirst,
    /// Probe direct access before a retained proxy, including a cached winner.
    DirectFirst,
}

type ProxyDiscovery = dyn Fn() -> (Option<ProxyConfig>, ProxyOrder) + Send + Sync;
type ProxyConnected = dyn Fn(&ProxyConfig) + Send + Sync;

#[derive(Clone)]
pub struct ClientConfig {
    pub endpoint: Endpoint,
    pub limits: TransportLimits,
    pub proxy: Option<ProxyConfig>,
    /// Restrict diagnostics to one carrier. None retains automatic fallback.
    pub carrier: Option<Carrier>,
    tls: Arc<rustls::ClientConfig>,
    public_only: bool,
    verifier: Arc<dyn rustls::client::danger::ServerCertVerifier>,
    hints: Arc<Mutex<PathHints>>,
    opening: Arc<Mutex<()>>,
    proxy_discovery: Option<Arc<ProxyDiscovery>>,
    proxy_connected: Option<Arc<ProxyConnected>>,
}
impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("endpoint", &self.endpoint)
            .field("limits", &self.limits)
            .field("proxy", &self.proxy)
            .field("carrier", &self.carrier)
            .finish()
    }
}
impl ClientConfig {
    /// Refresh discovered CONNECT settings at each connection, without waiting on OS discovery.
    /// The boolean says the environment allows DIRECT. Explicit `proxy` callers keep their semantics.
    pub fn set_proxy_discovery(
        &mut self,
        discover: impl Fn() -> (Option<ProxyConfig>, bool) + Send + Sync + 'static,
    ) {
        self.proxy = discover().0;
        self.proxy_discovery = Some(Arc::new(move || {
            let (proxy, direct) = discover();
            (
                proxy,
                if direct {
                    ProxyOrder::Automatic
                } else {
                    ProxyOrder::ProxyFirst
                },
            )
        }));
        self.proxy_connected = None;
    }

    /// Select discovery route order and observe successful verified proxy connections.
    /// Clones use these callbacks for grants, renewals, and both attachment lanes.
    pub fn set_proxy_discovery_policy(
        &mut self,
        discover: impl Fn() -> (Option<ProxyConfig>, ProxyOrder) + Send + Sync + 'static,
        connected: impl Fn(&ProxyConfig) + Send + Sync + 'static,
    ) {
        self.proxy = discover().0;
        self.proxy_discovery = Some(Arc::new(discover));
        self.proxy_connected = Some(Arc::new(connected));
    }

    /// Step down to 1200, then 512 bytes for 30 seconds after a path-MTU stall.
    /// Clones share this expiring hint. Start a fresh grant after partial media.
    pub fn reduce_mss_after_stall(&self) {
        let used = self
            .hints
            .lock()
            .unwrap()
            .reduced_mss
            .filter(|(until, _, _)| *until > Instant::now())
            .map(|(_, _, mss)| mss);
        self.remember_mss_stall(MssReason::ExplicitStall, used);
    }
    fn remember_mss_stall(&self, reason: MssReason, used: Option<u32>) {
        let now = Instant::now();
        let mut hints = self.hints.lock().unwrap();
        let mss = next_mss(used);
        hints.reduced_mss = Some((now + Duration::from_secs(30), reason, mss));
    }
    pub fn production(endpoint: Endpoint) -> io::Result<Self> {
        let mut config = Self::with_roots(
            endpoint,
            rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            },
        )?;
        config.public_only = true;
        Ok(config)
    }
    /// Replace trust anchors while preserving endpoint, address policy and transport settings.
    /// Private-PKI measurement callers can use the production configuration path.
    pub fn with_tls_roots(mut self, roots: rustls::RootCertStore) -> io::Result<Self> {
        let replacement = Self::with_roots(self.endpoint.clone(), roots)?;
        self.tls = replacement.tls;
        // Certificates are checked by this verifier, not by the roots inside `tls`.
        self.verifier = replacement.verifier;
        Ok(self)
    }
    /// Explicit trust anchors for private PKI and tests. Hostname verification remains enabled.
    pub fn with_roots(endpoint: Endpoint, roots: rustls::RootCertStore) -> io::Result<Self> {
        ensure_supported_cpu()?;
        let provider = Arc::new(rustls_graviola::default_provider());
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots.clone()),
            provider.clone(),
        )
        .build()
        .map_err(|_| invalid("invalid TLS roots"))?;
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid("TLS versions unavailable"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![wire::ALPN.to_vec()];
        Ok(Self {
            endpoint,
            limits: TransportLimits::default(),
            tls: Arc::new(tls),
            public_only: false,
            proxy: None,
            carrier: None,
            verifier,
            hints: Arc::new(Mutex::new(PathHints::default())),
            opening: Arc::new(Mutex::new(())),
            proxy_discovery: None,
            proxy_connected: None,
        })
    }
}

#[derive(Default)]
struct PathHints {
    winning: Option<WinningPath>,
    reduced_mss: Option<(Instant, MssReason, u32)>,
}
fn next_mss(used: Option<u32>) -> u32 {
    if used.is_some() {
        512
    } else {
        1200
    }
}

// Retain the socket's applied MSS with silent TLS deadline evidence. A refusal,
// reset, policy denial or TCP-connect timeout never creates this marker.
#[derive(Debug)]
struct HandshakeStall {
    used_mss: Option<u32>,
}
impl fmt::Display for HandshakeStall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("relay TLS handshake stopped responding")
    }
}
impl std::error::Error for HandshakeStall {}
fn handshake_stall(error: &io::Error) -> Option<&HandshakeStall> {
    error.get_ref()?.downcast_ref()
}

// Expose certificate substitution before proxy policy refusals because it is
// security evidence the user must see. Prefer actionable policy evidence over
// ambiguous reachability failures. Proxy credentials can be corrected first,
// then CONNECT policy, then certificate trust. A block carries more evidence than a deadline. Cancellation and CPU
// support remain terminal, as do security failures that prohibit another route.
fn failure_priority(failure: &Failure) -> u8 {
    match failure {
        Failure::ProxyAuthenticationRequired => 6,
        Failure::ProxyRefused { .. } => 5,
        Failure::TlsInterception { .. } => 7,
        Failure::TlsRejected => 4,
        Failure::CaptivePortal => 3,
        Failure::Timeout => 0,
        Failure::ConnectionBlocked | Failure::ClosedBeforeHandshake => 1,
        _ => 2,
    }
}
#[derive(Clone)]
struct WinningPath {
    host: String,
    port: u16,
    proxy: Option<(String, u16)>,
    address: Option<SocketAddr>,
    carrier: Carrier,
    local_ip: Option<IpAddr>,
    expires: Instant,
}
impl WinningPath {
    fn matches(&self, config: &ClientConfig) -> bool {
        self.expires > Instant::now()
            && config.carrier.is_none_or(|carrier| carrier == self.carrier)
            && self.local_ip == self.address.and_then(route_source)
            && self.host == config.endpoint.host()
            && self.port == config.endpoint.port()
            && self
                .proxy
                .as_ref()
                .map(|(host, port)| (host.as_str(), *port))
                == config.proxy.as_ref().map(|p| (p.host(), p.port()))
    }
}
// UDP connect selects a route without sending packets or doing DNS.
fn route_source(address: SocketAddr) -> Option<IpAddr> {
    let bind = if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(address).ok()?;
    socket.local_addr().ok().map(|a| a.ip())
}
fn mss_stall(error: &io::Error) -> Option<MssReason> {
    error.get_ref()?.downcast_ref::<wire::Stall>()?.mss_reason
}

struct Resolve {
    host: String,
    port: u16,
    cancel: Cancel,
    deadline: Instant,
    reply: mpsc::SyncSender<io::Result<Vec<SocketAddr>>>,
    refresh: bool,
}
fn enqueue_resolve(resolver: &mpsc::SyncSender<Resolve>, mut request: Resolve) -> io::Result<()> {
    loop {
        request.cancel.check()?;
        let remaining = request.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout());
        }
        match resolver.try_send(request) {
            Ok(()) => return Ok(()),
            Err(mpsc::TrySendError::Full(pending)) => {
                request = pending;
                thread::sleep(TICK.min(remaining));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                return Err(io::Error::other("relay DNS worker stopped"));
            }
        }
    }
}
fn dns_worker(discovery: bool) -> io::Result<&'static mpsc::SyncSender<Resolve>> {
    // ponytail: one relay worker plus one discovery worker bound stuck OS DNS.
    // Caller cancellation never joins this OS-owned blocking operation.
    static DISCOVERY: OnceLock<io::Result<mpsc::SyncSender<Resolve>>> = OnceLock::new();
    static RESOLVER: OnceLock<io::Result<mpsc::SyncSender<Resolve>>> = OnceLock::new();
    let worker = if discovery { &DISCOVERY } else { &RESOLVER };
    worker
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Resolve>(16);
            thread::Builder::new()
                .name(
                    if discovery {
                        "relay-dns64"
                    } else {
                        "relay-dns"
                    }
                    .into(),
                )
                .spawn(move || {
                    // Reuse relay answers for one second across lanes/ports. Optional
                    // translation discovery has a separate five-minute cache.
                    let mut cache: VecDeque<(String, Instant, Vec<SocketAddr>)> = VecDeque::new();
                    for r in rx {
                        let now = Instant::now();
                        if r.cancel.is_cancelled() || now >= r.deadline {
                            continue;
                        }
                        cache.retain(|(host, expires, _)| {
                            *expires > now && !(r.refresh && host == &r.host)
                        });
                        let addrs = match cache.iter().find(|(host, _, _)| host == &r.host) {
                            Some((_, _, addresses)) => Ok(addresses.clone()),
                            None => {
                                let result = (r.host.as_str(), 0)
                                    .to_socket_addrs()
                                    .map(|a| a.take(8).collect::<Vec<_>>());
                                if let Ok(addresses) = &result {
                                    if !addresses.is_empty() {
                                        if cache.len() == 16 {
                                            cache.pop_front();
                                        }
                                        cache.push_back((
                                            r.host,
                                            Instant::now()
                                                + if discovery {
                                                    Duration::from_secs(300)
                                                } else {
                                                    Duration::from_secs(1)
                                                },
                                            addresses.clone(),
                                        ));
                                    }
                                }
                                result
                            }
                        }
                        .map(|mut addresses| {
                            for address in &mut addresses {
                                address.set_port(r.port);
                            }
                            addresses
                        });
                        let _ = r.reply.try_send(addrs);
                    }
                })?;
            Ok(tx)
        })
        .as_ref()
        .map_err(|e| io::Error::new(e.kind(), "relay DNS worker creation failed"))
}
fn resolve(
    host: &str,
    port: u16,
    cancel: &Cancel,
    deadline: Instant,
    refresh: bool,
) -> io::Result<Vec<SocketAddr>> {
    resolve_on(
        dns_worker(host == "ipv4only.arpa")?,
        host,
        port,
        cancel,
        deadline,
        refresh,
    )
}
fn resolve_on(
    resolver: &mpsc::SyncSender<Resolve>,
    host: &str,
    port: u16,
    cancel: &Cancel,
    deadline: Instant,
    refresh: bool,
) -> io::Result<Vec<SocketAddr>> {
    cancel.check()?;
    let (reply, rx) = mpsc::sync_channel(1);
    enqueue_resolve(
        resolver,
        Resolve {
            host: host.to_owned(),
            port,
            cancel: cancel.clone(),
            deadline,
            reply,
            refresh,
        },
    )?;
    loop {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        match rx.recv_timeout(TICK) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(_) => return Err(io::Error::other("relay DNS worker stopped")),
        }
    }
}
fn public_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_broadcast()
                && !ip.is_multicast()
                && !ip.is_documentation()
                && a != 0
                && a < 240
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 192 && b == 0 && c == 0)
        }
        std::net::IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public_address(v4.into());
            }
            let s = ip.segments();
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                // DNS64's well-known NAT64 prefix still targets this IPv4
                // address. Apply the same public-address restrictions to it.
                return public_address(
                    std::net::Ipv4Addr::from((u32::from(s[6]) << 16) | u32::from(s[7])).into(),
                );
            }
            s[0] & 0xe000 == 0x2000 && !(s[0] == 0x2001 && s[1] == 0x0db8)
        }
    }
}
// The u octet is reserved even for /96 (RFC 6052 section 2.2).
fn translated_v4(ip: Ipv6Addr, prefix_len: usize) -> Option<Ipv4Addr> {
    let bytes = ip.octets();
    let positions = match prefix_len {
        32 => [4, 5, 6, 7],
        40 => [5, 6, 7, 9],
        48 => [6, 7, 9, 10],
        56 => [7, 9, 10, 11],
        64 => [9, 10, 11, 12],
        96 => [12, 13, 14, 15],
        _ => return None,
    };
    if bytes[8] != 0 {
        return None;
    }
    Some(Ipv4Addr::new(
        bytes[positions[0]],
        bytes[positions[1]],
        bytes[positions[2]],
        bytes[positions[3]],
    ))
}
fn allowed_address(ip: IpAddr, discovery: &[SocketAddr]) -> bool {
    let IpAddr::V6(v6) = ip else {
        return public_address(ip);
    };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return public_address(v4.into());
    }
    // Never let resolver-controlled discovery override private/ULA/tailnet filtering.
    // This also denies Tailscale's fd7a:115c:a1e0::/48 and 4via6 /64.
    let s = v6.segments();
    let well_known = s[..6] == [0x64, 0xff9b, 0, 0, 0, 0];
    if !public_address(ip) {
        return false;
    }
    let public_v4 = |v4: Ipv4Addr| public_address(v4.into());
    if well_known {
        return translated_v4(v6, 96).is_some_and(public_v4);
    }
    for answer in discovery {
        let IpAddr::V6(first) = answer.ip() else {
            continue;
        };
        for length in [32, 40, 48, 56, 64, 96] {
            let prefix = &first.octets()[..length / 8];
            if v6.octets()[..length / 8] != *prefix {
                continue;
            }
            let Some(first_v4) = translated_v4(first, length) else {
                continue;
            };
            if !matches!(first_v4.octets(), [192, 0, 0, 170 | 171]) {
                continue;
            }
            // RFC 7050 requires both known IPv4 addresses under one legal prefix.
            let other = Ipv4Addr::new(
                192,
                0,
                0,
                if first_v4.octets()[3] == 170 {
                    171
                } else {
                    170
                },
            );
            let paired = discovery.iter().any(|a| {
                matches!(a.ip(), IpAddr::V6(second)
                if second.octets()[..length / 8] == *prefix
                    && translated_v4(second, length) == Some(other))
            });
            // /96 embedding has fixed IPv4 positions. Shorter layouts must be
            // safe under every RFC 6052 interpretation, independent of DNS claims.
            if !paired {
                continue;
            }
            return if length == 96 {
                translated_v4(v6, 96).is_some_and(public_v4)
            } else {
                [32, 40, 48, 56, 64, 96]
                    .into_iter()
                    .all(|layout| translated_v4(v6, layout).is_some_and(public_v4))
            };
        }
    }
    public_address(ip)
}
// A UDP route probe is local and sends no traffic. Well-known translations
// are self-validating. Only IPv6-only routes with other global answers need discovery.
fn needs_dns64(addresses: &[SocketAddr], ipv4_route: bool) -> bool {
    !ipv4_route
        && addresses.iter().any(|a| {
            matches!(a.ip(), IpAddr::V6(ip)
        if public_address(ip.into()) && ip.segments()[..6] != [0x64, 0xff9b, 0, 0, 0, 0])
        })
}
fn connect_tcp(
    config: &ClientConfig,
    cancel: &Cancel,
    deadline: Instant,
    reduced_mss: Option<u32>,
    preferred: Option<SocketAddr>,
    refresh: bool,
) -> io::Result<(TcpStream, bool)> {
    let (host, port) = config
        .proxy
        .as_ref()
        .map_or((config.endpoint.host(), config.endpoint.port()), |p| {
            (p.host(), p.port())
        });
    // A verified successful path lives for 30 seconds and is scoped to this endpoint/proxy.
    let mut addresses = if let Some(address) = preferred {
        vec![address]
    } else {
        resolve(host, port, cancel, deadline, refresh)?
    };
    if preferred.is_none() && config.proxy.is_none() && config.public_only {
        let ipv4_route = matches!(route_source(SocketAddr::from(([192, 0, 0, 170], 9))),
            Some(IpAddr::V4(ip)) if !ip.is_link_local() && !ip.is_unspecified() && !ip.is_loopback());
        let discovery = if needs_dns64(&addresses, ipv4_route) {
            // The separate bounded worker cannot hold up normal relay DNS or its
            // cache hits, even if getaddrinfo never returns. Missing discovery
            // never overrides an address's independent public-address check.
            resolve(
                "ipv4only.arpa",
                0,
                cancel,
                deadline.min(Instant::now() + Duration::from_millis(150)),
                false,
            )
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        addresses.retain(|addr| allowed_address(addr.ip(), &discovery));
    }
    if addresses.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "relay DNS returned no allowed addresses",
        ));
    }
    // Try the other address family next. A failed IPv6 path must not hold a
    // working IPv4 path behind the OS's multi-second SYN/refusal timer.
    if let Some(other) = addresses
        .iter()
        .position(|addr| addr.is_ipv4() != addresses[0].is_ipv4())
    {
        addresses.swap(1, other);
    }
    let mut remaining = addresses.into_iter();
    let mut next = remaining.next();
    let mut start_next = Instant::now();
    let mut pending: Vec<(TcpStream, Instant, bool)> = Vec::new();
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "relay has no reachable address");
    loop {
        cancel.check()?;
        let now = Instant::now();
        if now >= deadline {
            return Err(timeout());
        }
        if next.is_some() && (pending.is_empty() || now >= start_next) {
            let addr = next.take().unwrap();
            let result = (|| {
                let socket = socket2::Socket::new(
                    socket2::Domain::for_address(addr),
                    socket2::Type::STREAM,
                    Some(socket2::Protocol::TCP),
                )?;
                socket.set_nonblocking(true)?;
                #[cfg(unix)]
                let mss_applied = reduced_mss.is_some_and(|mss| socket.set_tcp_mss(mss).is_ok());
                #[cfg(not(unix))]
                let mss_applied = {
                    let _ = reduced_mss;
                    false
                };
                match socket.connect(&addr.into()) {
                    Ok(()) => (),
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || matches!(
                                e.raw_os_error(),
                                Some(36 | 115 | 10035 | 10036 | 10037)
                            ) => {}
                    Err(e) => return Err(e),
                }
                Ok::<_, io::Error>((TcpStream::from(socket), mss_applied))
            })();
            match result {
                Ok((tcp, mss)) => pending.push((tcp, now + Duration::from_secs(3), mss)),
                Err(error) => last_error = error,
            }
            next = remaining.next();
            start_next = now + Duration::from_millis(250);
        }
        let mut index = 0;
        while index < pending.len() {
            match latch_proto::transport::tcp_connect_ready(&pending[index].0, Duration::ZERO) {
                Ok(true) => {
                    let (tcp, _, mut mss) = pending.swap_remove(index);
                    // Darwin accepts TCP_MAXSEG only after connect. Apply it
                    // before CONNECT/TLS emits application bytes there.
                    #[cfg(unix)]
                    if !mss {
                        mss = reduced_mss.is_some_and(|value| {
                            socket2::SockRef::from(&tcp).set_tcp_mss(value).is_ok()
                        });
                    }
                    #[cfg(not(unix))]
                    let _ = &mut mss;
                    return Ok((tcp, mss));
                }
                Ok(false) if now < pending[index].1 => {
                    index += 1;
                    continue;
                }
                Ok(false) => last_error = timeout(),
                Err(error) => last_error = error,
            }
            pending.swap_remove(index);
        }
        if pending.is_empty() && next.is_none() {
            return Err(last_error);
        }
        thread::sleep(TICK);
    }
}

fn direct_first(order: ProxyOrder, proxy_won: bool) -> bool {
    match order {
        ProxyOrder::Automatic => !proxy_won,
        ProxyOrder::ProxyFirst => false,
        ProxyOrder::DirectFirst => true,
    }
}
fn rung_budget(budget_ms: u64, mss_hint: Option<(Instant, MssReason, u32)>) -> Duration {
    // Both lanes share this intermediate probe. A concurrent lane must not
    // spend its full normal handshake budget on the already suspect 1200 MSS.
    let milliseconds = if matches!(mss_hint, Some((_, MssReason::TlsHandshakeStall, 1200))) {
        budget_ms.min(150)
    } else {
        budget_ms
    };
    Duration::from_millis(milliseconds)
}
fn bounded_deadline(deadline: Instant, now: Instant, budget: Duration) -> Instant {
    deadline.min(now + budget)
}

/// Discovery paths share the caller deadline. Each route has the existing two-second ladder.
fn open(
    config: &ClientConfig,
    cancel: &Cancel,
    deadline: Instant,
) -> io::Result<(TlsSocket, ConnectionInfo)> {
    let deadline = bounded_deadline(deadline, Instant::now(), Duration::from_secs(4));
    let Some(discover) = &config.proxy_discovery else {
        return open_carriers(config, cancel, deadline);
    };
    let (proxy, order) = discover();
    let mut direct = config.clone();
    direct.proxy = None;
    let mut proxied = config.clone();
    proxied.proxy = proxy;
    if proxied.proxy.is_none() {
        return open_carriers(&direct, cancel, deadline);
    }
    let proxy_won = config
        .hints
        .lock()
        .unwrap()
        .winning
        .as_ref()
        .is_some_and(|path| path.matches(&proxied));
    let paths = if direct_first(order, proxy_won) {
        [&direct, &proxied]
    } else {
        [&proxied, &direct]
    };
    let mut attempts = Vec::new();
    let mut best_failure = None;
    for path in paths {
        match open_carriers(path, cancel, deadline) {
            Ok((socket, mut info)) => {
                if let (Some(proxy), Some(connected)) = (&path.proxy, &config.proxy_connected) {
                    connected(proxy);
                }
                attempts.append(&mut info.earlier_failures);
                info.earlier_failures = attempts;
                return Ok((socket, info));
            }
            Err(error) => {
                let mut typed = ConnectError::from_io(&error);
                for failure in typed
                    .attempts
                    .iter()
                    .map(|attempt| &attempt.failure)
                    .chain(std::iter::once(&typed.failure))
                {
                    if best_failure
                        .as_ref()
                        .is_none_or(|best| failure_priority(failure) > failure_priority(best))
                    {
                        best_failure = Some(failure.clone());
                    }
                }
                attempts.append(&mut typed.attempts);
                if matches!(
                    typed.failure,
                    Failure::TlsInterception { .. }
                        | Failure::CaptivePortal
                        | Failure::ProxyAuthenticationRequired
                        | Failure::Cancelled
                        | Failure::Unsupported
                ) || std::ptr::eq(path, paths[1])
                {
                    if !matches!(typed.failure, Failure::Cancelled | Failure::Unsupported) {
                        typed.failure = best_failure.unwrap();
                    }
                    typed.attempts = attempts;
                    return Err(typed.into_io());
                }
            }
        }
    }
    unreachable!()
}

/// Two bounded carrier rungs, followed by MSS recovery only when both TLS handshakes stall.
fn open_carriers(
    config: &ClientConfig,
    cancel: &Cancel,
    deadline: Instant,
) -> io::Result<(TlsSocket, ConnectionInfo)> {
    ensure_supported_cpu()?;
    // Only the initial discovery is serialized. Once its path is published,
    // waiting lanes open concurrently using that winner.
    let _initial_open = loop {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        if config
            .hints
            .lock()
            .unwrap()
            .winning
            .as_ref()
            .is_some_and(|p| p.matches(config))
        {
            break None;
        }
        match config.opening.try_lock() {
            Ok(guard) => break Some(guard),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(TICK),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(io::Error::other("relay path discovery stopped"))
            }
        }
    };
    let mut end = deadline.min(Instant::now() + Duration::from_secs(2));
    let (winning, mut refresh_dns) = {
        let mut hints = config.hints.lock().unwrap();
        let changed = hints.winning.as_ref().is_some_and(|p| !p.matches(config));
        if changed {
            hints.winning = None;
        }
        (hints.winning.clone(), changed)
    };
    let mut rungs = VecDeque::new();
    if let Some(path) = &winning {
        rungs.push_back((
            path.carrier,
            path.address,
            if path.carrier == Carrier::Native {
                750
            } else {
                1250
            },
        ));
    }
    rungs.push_back((Carrier::Native, None, 750));
    rungs.push_back((Carrier::WebSocket, None, 2000));
    rungs.retain(|(carrier, _, _)| config.carrier.is_none_or(|forced| forced == *carrier));
    let mut attempts = Vec::new();
    let mut mss_recovery = false;
    let mut silent_handshakes = 0;
    let mut cached_probe = winning.is_some();
    while let Some((carrier, preferred, budget)) = rungs.pop_front() {
        let mss_reason = config
            .hints
            .lock()
            .unwrap()
            .reduced_mss
            .filter(|(until, _, _)| *until > Instant::now());
        let reduced_mss = mss_reason.map(|(_, _, value)| value);
        let rung_end = bounded_deadline(end, Instant::now(), rung_budget(budget, mss_reason));
        match open_carrier(
            config,
            cancel,
            rung_end,
            carrier,
            reduced_mss,
            preferred,
            refresh_dns,
        ) {
            Ok((socket, mss)) => {
                config.hints.lock().unwrap().winning = Some(WinningPath {
                    host: config.endpoint.host().to_owned(),
                    port: config.endpoint.port(),
                    proxy: config
                        .proxy
                        .as_ref()
                        .map(|p| (p.host().to_owned(), p.port())),
                    address: Some(socket.tcp.peer_addr()?),
                    carrier,
                    local_ip: route_source(socket.tcp.peer_addr()?),
                    expires: Instant::now() + Duration::from_secs(30),
                });
                return Ok((
                    socket,
                    ConnectionInfo {
                        carrier,
                        via_proxy: config.proxy.is_some(),
                        reduced_mss: mss,
                        reduced_mss_reason: if mss {
                            mss_reason.map(|(_, reason, _)| reason)
                        } else {
                            None
                        },
                        reduced_mss_value: if mss { reduced_mss } else { None },
                        earlier_failures: attempts,
                    },
                ));
            }
            Err(error) => {
                if let Some(reason) = mss_stall(&error) {
                    config.remember_mss_stall(reason, reduced_mss);
                }
                config.hints.lock().unwrap().winning = None;
                if handshake_stall(&error).is_some() {
                    silent_handshakes += 1;
                }
                let typed = ConnectError::from_io(&error);
                let failure = typed.failure;
                let terminal = matches!(
                    failure,
                    Failure::TlsInterception { .. }
                        | Failure::CaptivePortal
                        | Failure::ProxyAuthenticationRequired
                        | Failure::ProxyRefused { .. }
                        | Failure::Cancelled
                        | Failure::Unsupported
                );
                attempts.push(AttemptFailure {
                    carrier,
                    via_proxy: config.proxy.is_some(),
                    failure: failure.clone(),
                });
                if cached_probe && !terminal {
                    // A stale shortcut gets its own bounded probe. Restart with fresh
                    // DNS and both cold rungs under the remaining caller deadline.
                    end = deadline.min(Instant::now() + Duration::from_secs(2));
                    cached_probe = false;
                    refresh_dns = true;
                }
                if !terminal
                    && carrier == Carrier::Native
                    && config.carrier.is_none()
                    && _initial_open.is_some()
                {
                    // Waiting lanes can start fallback together as soon as native fails.
                    // This short-lived scheduling hint grants no address/TLS exception.
                    config.hints.lock().unwrap().winning = Some(WinningPath {
                        host: config.endpoint.host().to_owned(),
                        port: config.endpoint.port(),
                        proxy: config
                            .proxy
                            .as_ref()
                            .map(|p| (p.host().to_owned(), p.port())),
                        address: None,
                        carrier: Carrier::WebSocket,
                        local_ip: None,
                        expires: end,
                    });
                }
                // A single silent ALPN drop must preserve normal MSS on WebSocket.
                // Only two stalled TLS handshakes justify probing the smaller packet budget.
                if cfg!(unix)
                    && !terminal
                    && rungs.is_empty()
                    && !mss_recovery
                    && attempts.len() >= 2
                    && silent_handshakes == attempts.len()
                {
                    mss_recovery = true;
                    config.remember_mss_stall(
                        MssReason::TlsHandshakeStall,
                        handshake_stall(&error).unwrap().used_mss,
                    );
                    end = deadline.min(Instant::now() + Duration::from_millis(500));
                    let retry_carrier = config.carrier.unwrap_or(Carrier::Native);
                    rungs.push_back((retry_carrier, None, 150));
                    rungs.push_back((retry_carrier, None, 350));
                } else if mss_recovery && !rungs.is_empty() {
                    if let Some(stall) = handshake_stall(&error) {
                        config.remember_mss_stall(MssReason::TlsHandshakeStall, stall.used_mss);
                    }
                }
                if terminal || rungs.is_empty() {
                    // Preserve the original I/O kind for existing callers.
                    return Err(io::Error::new(
                        error.kind(),
                        ConnectError { failure, attempts },
                    ));
                }
            }
        }
    }
    unreachable!()
}
fn proxy_connect(
    tcp: &mut TcpStream,
    config: &ClientConfig,
    cancel: &Cancel,
    deadline: Instant,
) -> io::Result<()> {
    let Some(proxy) = &config.proxy else {
        return Ok(());
    };
    let request = proxy.connect_request(config.endpoint.host(), config.endpoint.port());
    let mut written = 0;
    let mut headers = crate::carrier::Headers::default();
    loop {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        if written < request.len() {
            match tcp.write(&request[written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
        } else if let Some(bytes) = headers.read_response(tcp)? {
            let (status, portal) = crate::carrier::response_status(&bytes)?;
            return match status {
                407 => Err(Failure::ProxyAuthenticationRequired.error()),
                400..=599 => Err(Failure::ProxyRefused { status }.error()),
                200..=299 if !portal => Ok(()),
                _ if portal => Err(Failure::CaptivePortal.error()),
                _ => Err(Failure::ProxyRefused { status }.error()),
            };
        }
        thread::sleep(TICK);
    }
}
fn open_carrier(
    config: &ClientConfig,
    cancel: &Cancel,
    deadline: Instant,
    carrier: Carrier,
    reduced_mss: Option<u32>,
    preferred: Option<SocketAddr>,
    refresh: bool,
) -> io::Result<(TlsSocket, bool)> {
    let (mut tcp, mss) = connect_tcp(config, cancel, deadline, reduced_mss, preferred, refresh)?;
    proxy_connect(&mut tcp, config, cancel, deadline)?;
    let name = ServerName::try_from(config.endpoint.host.clone())
        .map_err(|_| invalid("invalid TLS hostname"))?;
    let verification_failure = Arc::new(Mutex::new(None));
    let mut tls = (*config.tls).clone();
    tls.dangerous()
        .set_certificate_verifier(Arc::new(crate::diagnostics::Verifier {
            inner: config.verifier.clone(),
            failure: verification_failure.clone(),
        }));
    if carrier == Carrier::WebSocket {
        tls.alpn_protocols = vec![b"h2".to_vec(), crate::carrier::HTTP_ALPN.to_vec()];
    }
    let conn = rustls::ClientConnection::new(Arc::new(tls), name)
        .map_err(|_| invalid("TLS connection setup failed"))?;
    let mut socket = TlsSocket::new(conn.into(), tcp)?;
    if carrier == Carrier::WebSocket {
        let (state, request) =
            crate::carrier::State::client(config.endpoint.host(), config.endpoint.port())?;
        socket.carrier = state;
        socket.set_pending(request);
    }
    while !socket.ready() {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err(if socket.conn.is_handshaking() && socket.transferred > 0 {
                io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    HandshakeStall {
                        used_mss: if mss { reduced_mss } else { None },
                    },
                )
            } else {
                timeout()
            });
        }
        if let Err(error) = socket.pump(None) {
            if let Some(failure) = verification_failure.lock().unwrap().take() {
                return Err(failure.error());
            }
            return Err(error);
        }
        thread::sleep(TICK);
    }
    Ok((socket, mss))
}

fn exchange(
    socket: &mut TlsSocket,
    request: &[u8],
    cancel: &Cancel,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    socket.queue(request)?;
    loop {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        socket.pump(None)?;
        if let Some(reply) = socket.read_record()? {
            return Ok(reply);
        }
        thread::sleep(TICK);
    }
}
/// Cancellable create, including DNS, TCP connect and TLS handshake.
pub fn create_grant(config: &ClientConfig, cancel: &Cancel) -> io::Result<Grant> {
    create_grant_with_info(config, cancel).map(|(grant, _)| grant)
}
/// Create a grant and report the selected carrier and failed earlier rungs.
pub fn create_grant_with_info(
    config: &ClientConfig,
    cancel: &Cancel,
) -> io::Result<(Grant, ConnectionInfo)> {
    config.limits.validate()?;
    let deadline = Instant::now() + config.limits.setup_timeout;
    let (mut socket, info) = open(config, cancel, deadline)?;
    let reply = exchange(&mut socket, &[1], cancel, deadline)?;
    if reply == [0] {
        return Err(Failure::RelayRejected.error());
    }
    Ok((Grant::decode(&reply)?, info))
}

/// Incoming records contain application data. Debug output omits their contents.
pub enum Event {
    Ready,
    Datagram(Vec<u8>),
    Frame(InFrame),
    Control(Vec<u8>),
    Closed {
        kind: io::ErrorKind,
        message: String,
    },
}
impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => f.write_str("Ready"),
            Self::Datagram(b) => f.debug_tuple("Datagram bytes").field(&b.len()).finish(),
            Self::Control(b) => f.debug_tuple("Control bytes").field(&b.len()).finish(),
            Self::Frame(frame) => f
                .debug_struct("Frame")
                .field("frame", &frame.frame)
                .field("bytes", &frame.data.len())
                .finish(),
            Self::Closed { kind, message } => f
                .debug_struct("Closed")
                .field("kind", kind)
                .field("message", message)
                .finish(),
        }
    }
}
impl Event {
    fn cost(&self) -> usize {
        64 + match self {
            Self::Datagram(b) | Self::Control(b) => b.len(),
            Self::Frame(f) => f.data.len(),
            _ => 0,
        }
    }
}
// The lanes confirm independently. A fast lane can already have queued data
// while the other is still connecting. Only Streaming may deliver that data.
#[derive(Default)]
enum Phase {
    #[default]
    Connecting,
    Confirmed(Lane),
    Ready,
    Streaming,
    Closed {
        kind: io::ErrorKind,
        message: String,
    },
    Drained,
}

impl Phase {
    fn terminal(&self) -> bool {
        matches!(self, Self::Closed { .. } | Self::Drained)
    }
}

#[derive(Default)]
struct State {
    priority: VecDeque<(Vec<u8>, Instant)>,
    priority_bytes: usize,
    frame: Option<(InFrame, Instant)>,
    events: VecDeque<Event>,
    event_bytes: usize,
    phase: Phase,
    frame_ack_elapsed: Option<Duration>,
    setup_rtt: [Option<Duration>; 2],
    connections: [Option<ConnectionInfo>; 2],
    failure: Option<ConnectError>,
}
struct Shared {
    setup_deadline: Instant,
    state: Mutex<State>,
    wake: Condvar,
    cancel: Cancel,
    lane_wakes: [Arc<crate::readiness::Wake>; 2],
    limits: TransportLimits,
}
impl Shared {
    fn close(&self, e: io::Error, lane: Option<Lane>) {
        let mut state = self.state.lock().unwrap();
        if state.phase.terminal() {
            return;
        }
        let failure = ConnectError::from_io(&e);
        let message = lane.map_or_else(
            || failure.to_string(),
            |lane| format!("relay {lane:?}: {failure}"),
        );
        state.failure = Some(failure);
        state.phase = Phase::Closed {
            kind: e.kind(),
            message,
        };
        self.cancel.cancel();
        state.priority.clear();
        state.priority_bytes = 0;
        state.frame = None;
        state.events.clear();
        state.event_bytes = 0;
        self.wake.notify_all();
    }
    fn event(&self, event: Event) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.phase.terminal() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let cost = event.cost();
        if cost > self.limits.event_queue_bytes - state.event_bytes {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "relay receive queue full",
            ));
        }
        state.event_bytes += cost;
        state.events.push_back(event);
        self.wake.notify_all();
        Ok(())
    }
    fn ready(&self, lane: Lane) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        match state.phase {
            Phase::Connecting | Phase::Confirmed(_) if Instant::now() >= self.setup_deadline => {
                return Err(timeout());
            }
            Phase::Connecting => state.phase = Phase::Confirmed(lane),
            Phase::Confirmed(first) if first != lane => {
                state.phase = Phase::Ready;
                self.wake.notify_all();
            }
            Phase::Confirmed(_) | Phase::Ready | Phase::Streaming => (),
            Phase::Closed { .. } | Phase::Drained => return Err(io::ErrorKind::BrokenPipe.into()),
        }
        Ok(())
    }
}
/// Thread-safe, byte-bounded transport with one nonblocking TLS owner per lane.
pub struct Transport {
    shared: Arc<Shared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}
impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Transport { .. }")
    }
}
impl Transport {
    /// Returns immediately. Await Ready or Closed using recv_timeout.
    pub fn connect(
        config: ClientConfig,
        attachment: Attachment,
        keys: SessionKeys,
    ) -> io::Result<Self> {
        ensure_supported_cpu()?;
        config.limits.validate()?;
        if !(1..=86400).contains(&attachment.session_seconds)
            || attachment.session_bytes < 1024 * 1024
        {
            return Err(invalid("invalid attachment lifetime"));
        }
        let shared = Arc::new(Shared {
            setup_deadline: Instant::now() + config.limits.setup_timeout,
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            cancel: Cancel::new(),
            lane_wakes: [
                Arc::new(crate::readiness::Wake::new()),
                Arc::new(crate::readiness::Wake::new()),
            ],
            limits: config.limits.clone(),
        });
        for wake in &shared.lane_wakes {
            shared.cancel.register(wake);
        }
        let result = Self {
            shared,
            workers: Mutex::new(Vec::new()),
        };
        for lane in [Lane::Priority, Lane::Video] {
            let (config, attachment, keys, shared) = (
                config.clone(),
                attachment.clone(),
                keys.clone(),
                result.shared.clone(),
            );
            let worker = thread::Builder::new()
                .name(format!("relay-{lane:?}"))
                .spawn(move || {
                    if let Err(e) = run_lane(&config, &attachment, &keys, lane, &shared) {
                        // Capabilities cannot be replayed after partial media. A fresh
                        // application attempt using a cloned config learns this stall.
                        if let Some(reason) = mss_stall(&e) {
                            let used = shared.state.lock().unwrap().connections[lane as usize]
                                .as_ref()
                                .and_then(|info| info.reduced_mss_value);
                            config.remember_mss_stall(reason, used);
                        }
                        shared.close(e, Some(lane));
                    }
                })?;
            result.workers.lock().unwrap().push(worker);
        }
        Ok(result)
    }
    /// Cumulative wait and local-notification timing across both lanes.
    pub fn wait_stats(&self) -> crate::WaitStats {
        let mut stats = crate::WaitStats::default();
        for wake in &self.shared.lane_wakes {
            stats.merge(wake.stats());
        }
        stats
    }
    /// Selected carrier and ladder diagnostics for a lane, available after setup.
    pub fn connection_info(&self, lane: Lane) -> Option<ConnectionInfo> {
        self.shared.state.lock().unwrap().connections[lane as usize].clone()
    }
    /// Conservative initial RTT estimate from TLS, attachment and key setup.
    /// Includes peer setup waits, allowing for slow start on fresh lanes.
    /// Available after Ready, before the first video acknowledgment.
    pub fn setup_rtt(&self) -> Option<Duration> {
        self.shared
            .state
            .lock()
            .unwrap()
            .setup_rtt
            .iter()
            .flatten()
            .copied()
            .max()
    }
    /// Typed terminal connection failure, including failed ladder attempts.
    pub fn failure(&self) -> Option<ConnectError> {
        self.shared.state.lock().unwrap().failure.clone()
    }
    pub fn try_send_datagram(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > 1200 {
            return Err(invalid("priority datagram must contain 1..1200 bytes"));
        }
        self.send_priority(1, bytes)
    }
    pub fn try_send_control(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() >= CHUNK {
            return Err(invalid("control exceeds encrypted record bound"));
        }
        self.send_priority(2, bytes)
    }
    fn send_priority(&self, kind: u8, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.shared.state.lock().unwrap();
        self.can_send(&state)?;
        let cost = bytes.len() + 65;
        if cost > self.shared.limits.priority_queue_bytes - state.priority_bytes {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut packet = Vec::with_capacity(bytes.len() + 1);
        packet.push(kind);
        packet.extend_from_slice(bytes);
        state.priority.push_back((packet, Instant::now()));
        state.priority_bytes += cost;
        self.shared.lane_wakes[Lane::Priority as usize].notify();
        Ok(())
    }
    pub fn try_send_frame(&self, frame: &InFrame) -> io::Result<()> {
        if frame.data.len() > self.shared.limits.max_frame_bytes {
            return Err(invalid("frame exceeds configured limit"));
        }
        let mut state = self.shared.state.lock().unwrap();
        self.can_send(&state)?;
        if state.frame.is_some() || frame.data.len() > self.shared.limits.video_queue_bytes {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        state.frame = Some((frame.clone(), Instant::now()));
        self.shared.lane_wakes[Lane::Video as usize].notify();
        Ok(())
    }
    /// Age of the whole unsent frame, or zero when that queue is empty.
    pub fn queued_frame_age(&self) -> Duration {
        self.shared
            .state
            .lock()
            .unwrap()
            .frame
            .as_ref()
            .map_or(Duration::ZERO, |(_, queued)| queued.elapsed())
    }

    /// Longest enqueue-to-authenticated-video-ACK duration since the last call.
    /// Includes queue residence, transmission and the peer's acknowledgment.
    /// Compare with this lane's own baseline; the priority socket can have a different RTT.
    pub fn take_frame_ack_elapsed(&self) -> Option<Duration> {
        self.shared.state.lock().unwrap().frame_ack_elapsed.take()
    }

    /// Discard a queued whole frame. An in-flight frame always finishes or closes.
    pub fn discard_queued_frame(&self) -> bool {
        self.shared.state.lock().unwrap().frame.take().is_some()
    }
    fn can_send(&self, state: &State) -> io::Result<()> {
        if state.phase.terminal() || self.shared.cancel.is_cancelled() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if !matches!(state.phase, Phase::Ready | Phase::Streaming) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }
    /// Returns None on timeout or after Closed has already been consumed.
    pub fn recv_timeout(&self, duration: Duration) -> Option<Event> {
        let started = Instant::now();
        let mut state = self.shared.state.lock().unwrap();
        loop {
            match &mut state.phase {
                Phase::Connecting | Phase::Confirmed(_) => (),
                Phase::Ready => {
                    state.phase = Phase::Streaming;
                    return Some(Event::Ready);
                }
                Phase::Streaming => {
                    if let Some(event) = state.events.pop_front() {
                        state.event_bytes -= event.cost();
                        return Some(event);
                    }
                }
                Phase::Closed { kind, message } => {
                    let event = Event::Closed {
                        kind: *kind,
                        message: std::mem::take(message),
                    };
                    state.phase = Phase::Drained;
                    return Some(event);
                }
                Phase::Drained => return None,
            }
            let remaining = duration.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return None;
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, remaining.min(Duration::from_secs(60)))
                .unwrap()
                .0;
        }
    }
    /// Idempotent. Joins only bounded, cancellable network workers.
    pub fn shutdown(&self) {
        self.shared.close(
            io::Error::new(io::ErrorKind::Interrupted, "relay shut down"),
            None,
        );
        for worker in self.workers.lock().unwrap().drain(..) {
            let _ = worker.join();
        }
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct OutgoingFrame {
    frame: InFrame,
    queued: Instant,
    offset: usize,
    complete: bool,
}
struct IncomingFrame {
    frame: InFrame,
    total: usize,
    started: Instant,
}
fn application_record(
    lane: Lane,
    plaintext: &[u8],
    incoming: &mut Option<IncomingFrame>,
    shared: &Shared,
) -> io::Result<Option<u32>> {
    match (lane, plaintext[0]) {
        (_, 5) if plaintext.len() == 1 => Ok(None),
        (Lane::Priority, 1) if (2..=1201).contains(&plaintext.len()) => shared
            .event(Event::Datagram(plaintext[1..].to_vec()))
            .map(|_| None),
        (Lane::Priority, 2) => shared
            .event(Event::Control(plaintext[1..].to_vec()))
            .map(|_| None),
        (Lane::Video, 3) if plaintext.len() >= 12 && incoming.is_none() => {
            let total = u32::from_be_bytes(plaintext[1..5].try_into().unwrap()) as usize;
            if total > shared.limits.max_frame_bytes
                || plaintext[9] > 3
                || plaintext.len() - 12 > total
            {
                return Err(invalid("invalid complete-frame header"));
            }
            let mut data = Vec::with_capacity(total);
            data.extend_from_slice(&plaintext[12..]);
            *incoming = Some(IncomingFrame {
                frame: InFrame {
                    frame: u32::from_be_bytes(plaintext[5..9].try_into().unwrap()),
                    data,
                    keyframe: plaintext[9] & 1 != 0,
                    recovery: plaintext[9] & 2 != 0,
                    host_delay: u16::from_be_bytes(plaintext[10..12].try_into().unwrap()),
                    assembly: Duration::ZERO,
                },
                total,
                started: Instant::now(),
            });
            finish_frame(incoming, shared)
        }
        (Lane::Video, 4) if plaintext.len() > 1 && incoming.is_some() => {
            let pending = incoming.as_mut().unwrap();
            if plaintext.len() - 1 > pending.total - pending.frame.data.len() {
                return Err(invalid("video chunk exceeds frame length"));
            }
            pending.frame.data.extend_from_slice(&plaintext[1..]);
            finish_frame(incoming, shared)
        }
        _ => Err(invalid("unexpected authenticated record type or lane")),
    }
}
fn finish_frame(incoming: &mut Option<IncomingFrame>, shared: &Shared) -> io::Result<Option<u32>> {
    if incoming
        .as_ref()
        .is_some_and(|p| p.frame.data.len() == p.total)
    {
        let mut pending = incoming.take().unwrap();
        pending.frame.assembly = pending.started.elapsed();
        let number = pending.frame.frame;
        shared.event(Event::Frame(pending.frame))?;
        return Ok(Some(number));
    }
    Ok(None)
}
fn run_lane(
    config: &ClientConfig,
    attachment: &Attachment,
    keys: &SessionKeys,
    lane: Lane,
    shared: &Shared,
) -> io::Result<()> {
    let setup_started = Instant::now();
    let setup_deadline = shared.setup_deadline;
    let (mut socket, info) = open(config, &shared.cancel, setup_deadline)?;
    shared.state.lock().unwrap().connections[lane as usize] = Some(info);
    if exchange(
        &mut socket,
        &attachment.request(lane),
        &shared.cancel,
        setup_deadline,
    )? != [3]
    {
        return Err(Failure::RelayRejected.error());
    }
    while !socket.idle_write() {
        shared.cancel.check()?;
        if Instant::now() >= setup_deadline {
            return Err(timeout());
        }
        socket.pump(None)?;
        thread::sleep(TICK);
    }
    let mut tx = Cipher::new(keys, &attachment.id, lane, attachment.role)?;
    let mut rx = Cipher::new(keys, &attachment.id, lane, attachment.role.peer())?;
    socket.queue(&tx.seal(&[0])?)?;
    let mut confirmed = false;
    let mut incoming = None;
    let mut outgoing: Option<OutgoingFrame> = None;
    // Bound ACK metadata without imposing an eight-frames-per-RTT ceiling on
    // long paths. Byte-bounded frame queues still limit stale media; ACK
    // metadata can outlive a delivered frame when the return path is delayed.
    const ACK_WINDOW: usize = 256;
    let mut unacked: VecDeque<(u32, Instant)> = VecDeque::new();
    let mut video_rtt = latch_proto::rtt::RttEstimator::new();
    let mut pending_acks: VecDeque<u32> = VecDeque::new();
    let mut last_sent = Instant::now();
    let mut last_peer = Instant::now();
    let mut last_video_ack = Instant::now();
    let lifetime = Instant::now() + Duration::from_secs(attachment.session_seconds as u64);
    loop {
        shared.cancel.check()?;
        let now = Instant::now();
        if now >= lifetime
            || (!confirmed && now >= setup_deadline)
            || last_peer.elapsed() >= config.limits.idle_timeout
        {
            return Err(timeout());
        }
        let before = socket.transferred;
        let mut application_work = false;
        socket.pump(None)?;
        socket.check_deadlines(config.limits.stall_timeout, config.limits.idle_timeout)?;
        if let Some(record) = socket.read_record()? {
            application_work = true;
            let plaintext = rx.open(&record)?;
            last_peer = Instant::now();
            if !confirmed {
                if plaintext != [0] {
                    return Err(invalid("relay key confirmation required"));
                }
                confirmed = true;
                let setup_rtt = setup_started.elapsed();
                shared.state.lock().unwrap().setup_rtt[lane as usize] = Some(setup_rtt);
                video_rtt.sample(setup_rtt);
                shared.ready(lane)?;
            } else if lane == Lane::Video && plaintext[0] == 6 {
                if plaintext.len() != 5 {
                    return Err(invalid("invalid video acknowledgment"));
                }
                let number = u32::from_be_bytes(plaintext[1..].try_into().unwrap());
                let Some((frame, queued)) = unacked.pop_front() else {
                    return Err(invalid("unexpected video acknowledgment"));
                };
                if frame != number {
                    return Err(invalid("unexpected video acknowledgment"));
                }
                let elapsed = queued.elapsed();
                last_video_ack = Instant::now();
                video_rtt.sample(elapsed);
                let mut state = shared.state.lock().unwrap();
                state.frame_ack_elapsed = Some(
                    state
                        .frame_ack_elapsed
                        .map_or(elapsed, |old| old.max(elapsed)),
                );
            } else if let Some(number) =
                application_record(lane, &plaintext, &mut incoming, shared)?
            {
                if pending_acks.len() == ACK_WINDOW {
                    return Err(invalid("video acknowledgment window exceeded"));
                }
                pending_acks.push_back(number);
            }
        }
        if unacked.front().is_some_and(|(_, queued)| {
            video_ack_stalled(
                &video_rtt,
                config.limits.stall_timeout,
                *queued,
                last_video_ack,
                Instant::now(),
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "video acknowledgment deadline expired",
            ));
        }
        if incoming
            .as_ref()
            .is_some_and(|p: &IncomingFrame| p.started.elapsed() >= config.limits.stall_timeout)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "incoming video frame deadline expired",
            ));
        }
        if outgoing
            .as_ref()
            .is_some_and(|p| p.queued.elapsed() >= config.limits.stall_timeout)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "outgoing video frame deadline expired",
            ));
        }
        if confirmed && socket.idle_write() {
            let mut state = shared.state.lock().unwrap();
            if lane == Lane::Video
                && state
                    .frame
                    .as_ref()
                    .is_some_and(|(_, queued)| queued.elapsed() >= config.limits.stall_timeout)
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "queued video frame deadline expired",
                ));
            }
            let plaintext = match lane {
                Lane::Priority => {
                    if let Some((packet, queued)) = state.priority.pop_front() {
                        state.priority_bytes -= packet.len() + 64;
                        if queued.elapsed() >= config.limits.stall_timeout {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "priority send queue deadline expired",
                            ));
                        }
                        Some(packet)
                    } else {
                        None
                    }
                }
                Lane::Video => {
                    if outgoing.as_ref().is_some_and(|p| p.complete) {
                        outgoing = None;
                    }
                    if outgoing.is_none() && unacked.len() < ACK_WINDOW {
                        outgoing = state.frame.take().map(|(frame, queued)| OutgoingFrame {
                            frame,
                            queued,
                            offset: 0,
                            complete: false,
                        });
                    }
                    if let Some(number) = pending_acks.pop_front() {
                        let mut packet = vec![6];
                        packet.extend(number.to_be_bytes());
                        Some(packet)
                    } else if let Some(pending) = outgoing.as_mut() {
                        let frame = &pending.frame;
                        if pending.queued.elapsed() >= config.limits.stall_timeout {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "outgoing video frame deadline expired",
                            ));
                        }
                        let mut packet = if pending.offset == 0 {
                            let mut b = vec![3];
                            b.extend((frame.data.len() as u32).to_be_bytes());
                            b.extend(frame.frame.to_be_bytes());
                            b.push(u8::from(frame.keyframe) | u8::from(frame.recovery) << 1);
                            b.extend(frame.host_delay.to_be_bytes());
                            b
                        } else {
                            vec![4]
                        };
                        let end = frame.data.len().min(pending.offset + CHUNK - packet.len());
                        packet.extend_from_slice(&frame.data[pending.offset..end]);
                        pending.offset = end;
                        pending.complete = end == frame.data.len();
                        if pending.complete {
                            unacked.push_back((frame.frame, pending.queued));
                        }
                        Some(packet)
                    } else {
                        None
                    }
                }
            };
            drop(state);
            if let Some(plaintext) = plaintext {
                application_work = true;
                socket.queue(&tx.seal(&plaintext)?)?;
                last_sent = Instant::now();
            } else if last_sent.elapsed() >= config.limits.idle_timeout / 3 {
                socket.queue(&tx.seal(&[5])?)?;
                last_sent = Instant::now();
            }
        }
        if !application_work && before == socket.transferred && !socket.buffered_read() {
            shared.lane_wakes[lane as usize].wait(vec![socket.interest()], TICK)?;
        }
    }
}

fn video_ack_stalled(
    rtt: &latch_proto::rtt::RttEstimator,
    floor: Duration,
    queued: Instant,
    progress: Instant,
    now: Instant,
) -> bool {
    // ACKs are ordered. Recent authenticated progress proves the lane is
    // delivering, even when earlier queueing has aged the next pending frame.
    now.saturating_duration_since(queued.max(progress)) >= video_ack_deadline(rtt, floor)
}

fn video_ack_deadline(rtt: &latch_proto::rtt::RttEstimator, floor: Duration) -> Duration {
    // An authenticated ACK proves that the frame arrived. Use that lane's
    // measured round trip and variation for later ACKs, rather than closing a
    // healthy forward path because its return traffic briefly took longer.
    // Frame queues, partial records and writes retain the configured deadline.
    rtt.srtt()
        .map_or(floor, |srtt| {
            srtt.saturating_add(rtt.rttvar().saturating_mul(4))
                .max(floor)
        })
        .min(Duration::from_secs(5))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn resolution_request(cancel: Cancel, deadline: Instant) -> Resolve {
        let (reply, _) = mpsc::sync_channel(1);
        Resolve {
            host: "localhost".into(),
            port: 443,
            cancel,
            deadline,
            reply,
            refresh: false,
        }
    }

    #[test]
    fn ordered_video_ack_progress_keeps_an_aged_frame_alive_until_progress_stops() {
        let start = Instant::now();
        let rtt = latch_proto::rtt::RttEstimator::new();
        let floor = Duration::from_millis(750);
        let progress = start + Duration::from_secs(1);
        assert!(!video_ack_stalled(
            &rtt,
            floor,
            start,
            progress,
            progress + Duration::from_millis(10)
        ));
        assert!(video_ack_stalled(
            &rtt,
            floor,
            start,
            progress,
            progress + floor
        ));
        assert!(!video_ack_stalled(
            &rtt,
            floor,
            progress,
            start,
            progress + Duration::from_millis(10)
        ));
    }

    #[test]
    fn resolver_queue_waits_for_capacity_and_observes_deadline_and_cancel() {
        let (tx, rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(tx
            .try_send(resolution_request(Cancel::new(), deadline))
            .is_ok());
        let (done, result) = mpsc::sync_channel(1);
        let producer = tx.clone();
        let worker = thread::spawn(move || {
            done.send(enqueue_resolve(
                &producer,
                resolution_request(Cancel::new(), deadline),
            ))
            .unwrap();
        });
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        rx.recv().unwrap();
        result
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert_eq!(
            enqueue_resolve(
                &tx,
                resolution_request(Cancel::new(), Instant::now() + Duration::from_millis(10)),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
        let cancel = Cancel::new();
        let pending = cancel.clone();
        let worker =
            thread::spawn(move || enqueue_resolve(&tx, resolution_request(pending, deadline)));
        cancel.cancel();
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(rx.try_iter().count(), 1);
    }

    #[test]
    fn resolver_reuses_hostname_addresses_with_each_requested_port() {
        let cancel = Cancel::new();
        for port in [12345, 23456, 34567] {
            let endpoint = Endpoint::new("localhost", port).unwrap();
            let addresses = resolve(
                endpoint.host(),
                endpoint.port(),
                &cancel,
                Instant::now() + Duration::from_secs(5),
                false,
            )
            .unwrap();
            assert!(!addresses.is_empty());
            assert!(addresses.iter().all(|address| address.port() == port));
        }
    }

    #[test]
    fn acknowledgment_deadline_tracks_video_rtt_and_is_always_bounded() {
        let mut rtt = latch_proto::rtt::RttEstimator::new();
        let floor = Duration::from_millis(750);
        assert_eq!(video_ack_deadline(&rtt, floor), floor);
        for _ in 0..100 {
            rtt.sample(Duration::from_millis(180));
        }
        assert_eq!(video_ack_deadline(&rtt, floor), floor);
        rtt.sample(Duration::from_millis(725));
        assert!(video_ack_deadline(&rtt, floor) > floor);
        for _ in 0..100 {
            rtt.sample(Duration::from_secs(10));
            assert!(video_ack_deadline(&rtt, floor) <= Duration::from_secs(5));
        }
        for _ in 0..200 {
            rtt.sample(Duration::from_millis(180));
        }
        assert_eq!(video_ack_deadline(&rtt, floor), floor);
    }

    fn shared() -> Shared {
        let limits = TransportLimits {
            max_frame_bytes: 64,
            video_queue_bytes: 64,
            priority_queue_bytes: 1280,
            event_queue_bytes: 2048,
            ..TransportLimits::default()
        };
        Shared {
            setup_deadline: Instant::now() + limits.setup_timeout,
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            cancel: Cancel::new(),
            lane_wakes: [
                Arc::new(crate::readiness::Wake::new()),
                Arc::new(crate::readiness::Wake::new()),
            ],
            limits,
        }
    }
    fn header(total: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut b = vec![3];
        b.extend(total.to_be_bytes());
        b.extend(99u32.to_be_bytes());
        b.push(flags);
        b.extend(17u16.to_be_bytes());
        b.extend(data);
        b
    }
    #[test]
    fn incomplete_oversized_and_wrong_lane_frames_never_deliver() {
        let shared = shared();
        let mut incoming = None;
        assert!(
            application_record(Lane::Video, &header(65, 0, &[]), &mut incoming, &shared).is_err()
        );
        assert!(
            application_record(Lane::Video, &header(4, 4, &[]), &mut incoming, &shared).is_err()
        );
        assert!(
            application_record(Lane::Priority, &header(4, 0, &[]), &mut incoming, &shared).is_err()
        );
        application_record(Lane::Video, &header(4, 3, &[1, 2]), &mut incoming, &shared).unwrap();
        assert!(shared.state.lock().unwrap().events.is_empty());
        assert!(
            application_record(Lane::Video, &header(4, 0, &[]), &mut incoming, &shared).is_err()
        );
        assert!(application_record(Lane::Video, &[4, 3, 4, 5], &mut incoming, &shared).is_err());
        application_record(Lane::Video, &[4, 3, 4], &mut incoming, &shared).unwrap();
        match shared.state.lock().unwrap().events.pop_front().unwrap() {
            Event::Frame(f) => {
                assert_eq!(f.data, [1, 2, 3, 4]);
                assert_eq!(f.frame, 99);
                assert!(f.keyframe && f.recovery);
                assert_eq!(f.host_delay, 17);
            }
            e => panic!("{e:?}"),
        }
        assert!(incoming.is_none());
    }
    fn local_transport() -> Transport {
        Transport {
            shared: Arc::new(shared()),
            workers: Mutex::new(Vec::new()),
        }
    }

    #[test]
    fn late_second_confirmation_cannot_publish_ready() {
        let mut transport = local_transport();
        transport.shared.ready(Lane::Video).unwrap();
        Arc::get_mut(&mut transport.shared).unwrap().setup_deadline = Instant::now();
        let error = transport.shared.ready(Lane::Priority).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        transport.shared.close(error, Some(Lane::Priority));
        assert!(matches!(
            transport.recv_timeout(Duration::ZERO),
            Some(Event::Closed {
                kind: io::ErrorKind::TimedOut,
                ..
            })
        ));
        assert!(transport.recv_timeout(Duration::ZERO).is_none());
    }

    #[test]
    fn either_lane_can_finish_first_but_ready_always_precedes_payloads() {
        for (first, second) in [(Lane::Priority, Lane::Video), (Lane::Video, Lane::Priority)] {
            let transport = local_transport();
            let shared = &transport.shared;
            shared.ready(first).unwrap();
            shared.ready(first).unwrap();
            let early = if first == Lane::Priority {
                vec![2, 7]
            } else {
                header(1, 0, &[7])
            };
            application_record(first, &early, &mut None, shared).unwrap();
            assert!(transport.recv_timeout(Duration::ZERO).is_none());
            assert_eq!(
                transport.try_send_control(&[9]).unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
            shared.ready(second).unwrap();
            shared.ready(second).unwrap();
            assert!(matches!(
                transport.recv_timeout(Duration::ZERO),
                Some(Event::Ready)
            ));
            match transport.recv_timeout(Duration::ZERO) {
                Some(Event::Control(bytes)) if first == Lane::Priority => assert_eq!(bytes, [7]),
                Some(Event::Frame(frame)) if first == Lane::Video => assert_eq!(frame.data, [7]),
                _ => panic!("missing early payload"),
            }
            shared.ready(first).unwrap();
            assert!(transport.recv_timeout(Duration::ZERO).is_none());
            assert_eq!(shared.state.lock().unwrap().event_bytes, 0);
        }
    }

    #[test]
    fn cancellation_at_each_setup_boundary_is_terminal_and_isolated() {
        for stop_after in 0..=5 {
            let old = local_transport();
            let shared = &old.shared;
            for step in 0..stop_after {
                match step {
                    0 => shared.ready(Lane::Priority).unwrap(),
                    1 => shared.event(Event::Control(vec![7])).unwrap(),
                    2 => shared.ready(Lane::Video).unwrap(),
                    3 => assert!(matches!(
                        old.recv_timeout(Duration::ZERO),
                        Some(Event::Ready)
                    )),
                    _ => old.try_send_control(&[8]).unwrap(),
                }
            }
            old.shutdown();
            let next = local_transport();
            next.shared.ready(Lane::Video).unwrap();
            // Late callbacks and a second shutdown cannot revive the old attempt,
            // replace its first result, or cancel the replacement.
            assert!(shared.ready(Lane::Video).is_err());
            assert!(shared.event(Event::Control(vec![9])).is_err());
            shared.close(io::ErrorKind::UnexpectedEof.into(), Some(Lane::Priority));
            assert!(matches!(
                old.recv_timeout(Duration::ZERO),
                Some(Event::Closed {
                    kind: io::ErrorKind::Interrupted,
                    ..
                })
            ));
            old.shutdown();
            assert!(old.recv_timeout(Duration::ZERO).is_none());
            assert_eq!(
                old.try_send_control(&[1]).unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
            let state = shared.state.lock().unwrap();
            assert!(state.events.is_empty() && state.priority.is_empty());
            assert_eq!((state.event_bytes, state.priority_bytes), (0, 0));
            drop(state);
            next.shared.ready(Lane::Priority).unwrap();
            assert!(matches!(
                next.recv_timeout(Duration::ZERO),
                Some(Event::Ready)
            ));
            assert!(next.recv_timeout(Duration::ZERO).is_none());
        }
    }

    #[test]
    fn a_half_open_attempt_discards_early_data_and_reports_only_the_failure_category() {
        let transport = local_transport();
        transport.shared.ready(Lane::Priority).unwrap();
        transport.shared.event(Event::Datagram(vec![1])).unwrap();
        transport.shared.close(
            io::Error::new(io::ErrorKind::UnexpectedEof, "private-marker"),
            Some(Lane::Video),
        );
        let Some(Event::Closed { kind, message }) = transport.recv_timeout(Duration::ZERO) else {
            panic!("expected terminal close");
        };
        assert_eq!(kind, io::ErrorKind::UnexpectedEof);
        assert!(message.contains("Video") && !message.contains("private-marker"));
        assert!(transport.recv_timeout(Duration::ZERO).is_none());
    }

    #[test]
    fn priority_backpressure_and_whole_unsent_frame_discard() {
        let transport = local_transport();
        assert_eq!(
            transport.try_send_datagram(&[1]).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        transport.shared.ready(Lane::Priority).unwrap();
        transport.shared.ready(Lane::Video).unwrap();
        transport.try_send_datagram(&[1; 1200]).unwrap();
        assert_eq!(
            transport.try_send_datagram(&[2; 1200]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(transport.shared.state.lock().unwrap().priority.len(), 1);
        let f = InFrame {
            frame: 1,
            data: vec![0; 64],
            keyframe: true,
            recovery: false,
            host_delay: 0,
            assembly: Duration::ZERO,
        };
        transport.try_send_frame(&f).unwrap();
        assert_eq!(
            transport.try_send_frame(&f).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(transport.discard_queued_frame());
        assert!(!transport.discard_queued_frame());
        transport.try_send_frame(&f).unwrap();
        transport.shutdown();
        assert!(matches!(
            transport.recv_timeout(Duration::ZERO),
            Some(Event::Closed { .. })
        ));
    }
    #[test]
    fn production_resolution_rejects_tailnet_and_private_addresses() {
        use rustls::pki_types::{pem::PemObject, CertificateDer};

        let mut config =
            ClientConfig::production(Endpoint::new("relay.example", 443).unwrap()).unwrap();
        config.limits.max_frame_bytes = 12345;
        assert_eq!(
            config
                .clone()
                .with_tls_roots(rustls::RootCertStore::empty())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData,
        );
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(include_bytes!("../tests/certs/ca.pem")).unwrap())
            .unwrap();
        let config = config.with_tls_roots(roots).unwrap();
        assert!(config.public_only);
        assert_eq!(config.limits.max_frame_bytes, 12345);
        for address in [
            "100.64.0.1",
            "100.127.255.255",
            "10.1.2.3",
            "127.0.0.1",
            "169.254.1.2",
            "192.168.1.2",
            "::1",
            "fd7a:115c:a1e0::1",
            "2001:db8::1",
            "64:ff9b::a01:203",
            "64:ff9b::6440:1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!public_address(address.parse().unwrap()), "{address}");
        }
        for address in [
            "1.1.1.1",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "64:ff9b::808:808",
            "2001:4860:64::808:808",
        ] {
            assert!(public_address(address.parse().unwrap()));
        }
        assert!(
            serde_json::from_str::<Endpoint>(r#"{"host":"https://relay.example","port":443}"#)
                .is_err()
        );
    }
    #[test]
    fn dns64_network_specific_prefixes_preserve_public_destination_filtering() {
        // RFC 6052 Table 1 layout examples, with a public network-specific prefix.
        let prefixes = [
            (
                32,
                "2001:4860:c000:aa::",
                "2001:4860:c000:ab::",
                "2001:4860:808:808::",
                "2001:4860:a01:203::",
            ),
            (
                40,
                "2001:4860:1c0:0:aa::",
                "2001:4860:1c0:0:ab::",
                "2001:4860:108:808:8::",
                "2001:4860:10a:102:3::",
            ),
            (
                48,
                "2001:4860:122:c000:0:aa00::",
                "2001:4860:122:c000:0:ab00::",
                "2001:4860:122:808:8:800::",
                "2001:4860:122:a01:2:300::",
            ),
            (
                56,
                "2001:4860:122:3c0:0:aa::",
                "2001:4860:122:3c0:0:ab::",
                "2001:4860:122:308:8:808::",
                "2001:4860:122:30a:1:203::",
            ),
            (
                64,
                "2001:4860:122:344:c0:0:aa00:0",
                "2001:4860:122:344:c0:0:ab00:0",
                "2001:4860:122:344:8:808:800:0",
                "2001:4860:122:344:a:102:300:0",
            ),
            (
                96,
                "2001:4860:122:344::c000:aa",
                "2001:4860:122:344::c000:ab",
                "2001:4860:122:344::808:808",
                "2001:4860:122:344::a01:203",
            ),
        ];
        for (length, first, second, public, private) in prefixes {
            let discovery = [
                SocketAddr::new(first.parse().unwrap(), 0),
                SocketAddr::new(second.parse().unwrap(), 0),
            ];
            assert_eq!(
                translated_v4(first.parse().unwrap(), length)
                    .unwrap()
                    .octets(),
                [192, 0, 0, 170]
            );
            assert_eq!(
                allowed_address(public.parse().unwrap(), &discovery),
                length == 96
                    || [32, 40, 48, 56, 64, 96]
                        .into_iter()
                        .all(|layout| translated_v4(public.parse().unwrap(), layout)
                            .is_some_and(|v4| public_address(v4.into()))),
                "{length}"
            );
            assert!(
                !allowed_address(private.parse().unwrap(), &discovery),
                "{length}"
            );
            let positions = match length {
                32 => [4, 5, 6, 7],
                40 => [5, 6, 7, 9],
                48 => [6, 7, 9, 10],
                56 => [7, 9, 10, 11],
                64 => [9, 10, 11, 12],
                96 => [12, 13, 14, 15],
                _ => unreachable!(),
            };
            for embedded in [
                [127, 0, 0, 1],
                [100, 64, 0, 1],
                [169, 254, 1, 1],
                [192, 168, 1, 1],
            ] {
                let mut bytes = public.parse::<Ipv6Addr>().unwrap().octets();
                for (position, byte) in positions.into_iter().zip(embedded) {
                    bytes[position] = byte;
                }
                assert!(!allowed_address(Ipv6Addr::from(bytes).into(), &discovery));
            }
            if length < 96 {
                // RFC 6052 receivers ignore reserved suffix bits, while enforcing the u octet.
                let mut bytes = public.parse::<Ipv6Addr>().unwrap().octets();
                bytes[15] = 1;
                let address = Ipv6Addr::from(bytes);
                let all_public = [32, 40, 48, 56, 64, 96].into_iter().all(|layout| {
                    translated_v4(address, layout).is_some_and(|v4| public_address(v4.into()))
                });
                assert_eq!(allowed_address(address.into(), &discovery), all_public);
            }
            let mut invalid = public.parse::<Ipv6Addr>().unwrap().octets();
            invalid[8] = 1;
            assert_eq!(translated_v4(Ipv6Addr::from(invalid), length), None);
            if length < 96 {
                assert!(!allowed_address(Ipv6Addr::from(invalid).into(), &discovery));
            }
        }
        // Every RFC 8215 local-use layout remains denied, including public embeddings.
        for (length, first, second, public, private) in
            prefixes.into_iter().filter(|(length, ..)| *length >= 48)
        {
            let substitute = |s: &str| {
                let mut bytes = s.parse::<Ipv6Addr>().unwrap().octets();
                bytes[..6].copy_from_slice(&[0, 0x64, 0xff, 0x9b, 0, 1]);
                Ipv6Addr::from(bytes)
            };
            let discovery = [
                SocketAddr::new(substitute(first).into(), 0),
                SocketAddr::new(substitute(second).into(), 0),
            ];
            assert!(
                !allowed_address(substitute(public).into(), &discovery),
                "{length}"
            );
            assert!(!allowed_address(substitute(private).into(), &discovery));
            assert!(!allowed_address(substitute(public).into(), &discovery[..1]));
            assert!(!allowed_address(substitute(public).into(), &[]));
        }
        for address in ["64:ff9b::808:808", "::ffff:8.8.8.8"] {
            assert!(allowed_address(address.parse().unwrap(), &[]));
        }
        for address in ["64:ff9b::a01:203", "64:ff9b::6440:1", "64:ff9b::7f00:1"] {
            assert!(!allowed_address(address.parse().unwrap(), &[]));
        }
    }
    #[test]
    fn hostile_dns64_discovery_never_opens_private_or_tailnet_destinations() {
        for prefix in [
            "fd7a:115c:c000:aa::",
            "fd7a:115c:c000:ab::",
            "fd12:3456:c000:aa::",
            "fd12:3456:c000:ab::",
        ] {
            let discovery = [SocketAddr::new(prefix.parse().unwrap(), 0)];
            for destination in [
                "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240",
                "fd7a:115c:a1e0:b1a::808:808",
                "fd12:3456:808:808::",
                "fc00::808:808",
                "::1",
                "fe80::808:808",
                "100.64.0.1",
                "10.1.2.3",
            ] {
                assert!(!allowed_address(destination.parse().unwrap(), &discovery));
            }
        }
        // Even a consistent pair under ULA cannot override the destination filter.
        let discovery = ["fd12:3456:c000:aa::", "fd12:3456:c000:ab::"]
            .map(|s| SocketAddr::new(s.parse().unwrap(), 0));
        assert!(!allowed_address(
            "fd12:3456:808:808::".parse().unwrap(),
            &discovery
        ));
        // Single answers, mismatched prefixes, nonzero u octets and illegal layouts fail closed.
        for answers in [
            ["64:ff9b:1::c000:aa", "64:ff9b:2::c000:ab"],
            ["64:ff9b:1:0:100::c000:aa", "64:ff9b:1:0:100::c000:ab"],
            ["64:ff9b:1:0:c000:aa::", "64:ff9b:1:0:c000:ab::"],
        ] {
            let discovery = answers.map(|s| SocketAddr::new(s.parse().unwrap(), 0));
            assert!(!allowed_address(
                "64:ff9b:1::808:808".parse().unwrap(),
                &discovery
            ));
        }
    }
    #[test]
    fn local_use_nat64_is_denied_under_every_layout_and_suffix() {
        use std::net::Ipv6Addr;
        // N1's forged /96 discovery decodes 8.8.8.8 while /48 routes to 10.0.8.8.
        assert!(!public_address(
            "64:ff9b:1:a00:8:800:808:808".parse().unwrap()
        ));
        for positions in [
            [4, 5, 6, 7],
            [5, 6, 7, 9],
            [6, 7, 9, 10],
            [7, 9, 10, 11],
            [9, 10, 11, 12],
            [12, 13, 14, 15],
        ] {
            for embedded in [
                [8, 8, 8, 8],
                [10, 0, 8, 8],
                [127, 0, 0, 1],
                [100, 64, 0, 1],
                [169, 254, 1, 1],
                [192, 168, 1, 1],
            ] {
                for suffix in [0, 1, 255] {
                    let mut bytes = [suffix; 16];
                    for (position, byte) in positions.into_iter().zip(embedded) {
                        bytes[position] = byte;
                    }
                    bytes[..6].copy_from_slice(&[0, 0x64, 0xff, 0x9b, 0, 1]);
                    assert!(!public_address(Ipv6Addr::from(bytes).into()));
                }
            }
        }
    }
    #[test]
    fn dns64_answers_work_without_a_records_or_discovery() {
        // Even when discovery is absent (or times out), standalone public
        // addresses remain usable without relay A answers.
        for answers in [
            vec!["8.8.8.8"],                         // IPv4-only
            vec!["8.8.8.8", "2606:4700:4700::1111"], // dual-stack
            vec!["64:ff9b::808:808"],                // IPv6-only, well-known /96
            vec!["2001:4860:122:344::808:808"],      // global network-specific /96
        ] {
            let addresses: Vec<_> = answers
                .iter()
                .map(|a| SocketAddr::new(a.parse().unwrap(), 443))
                .collect();
            assert!(
                !needs_dns64(&addresses, true),
                "IPv4 route must skip discovery"
            );
            assert!(addresses.iter().all(|a| allowed_address(a.ip(), &[])));
            let expected = answers.last().unwrap().starts_with("2001:");
            // Ordinary global IPv6 also benefits from optional discovery on IPv6-only hosts.
            assert_eq!(
                needs_dns64(&addresses, false),
                expected || answers.last().unwrap().starts_with("2606:")
            );
        }
        for address in [
            "64:ff9b::a01:203",
            "64:ff9b::6440:1",
            "64:ff9b::7f00:1",
            "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240",
            "fd7a:115c:a1e0:b1a::808:808",
            "fd12:3456:808:808::",
            "fc00::808:808",
            "::1",
            "fe80::808:808",
            "100.64.0.1",
            "10.1.2.3",
        ] {
            assert!(!public_address(address.parse().unwrap()), "{address}");
        }
    }
    #[test]
    fn unresponsive_discovery_is_bounded_and_cannot_block_relay_dns() {
        assert!(!std::ptr::eq(
            dns_worker(false).unwrap(),
            dns_worker(true).unwrap()
        ));
        let (blocked, requests) = mpsc::sync_channel(1);
        let started = Instant::now();
        let worker = thread::spawn(move || {
            resolve_on(
                &blocked,
                "ipv4only.arpa",
                0,
                &Cancel::new(),
                Instant::now() + Duration::from_millis(150),
                false,
            )
        });
        // Keep the reply alive without answering, just like a stuck OS resolver.
        let _request = requests.recv_timeout(Duration::from_secs(1)).unwrap();
        let addresses = resolve(
            "localhost",
            443,
            &Cancel::new(),
            Instant::now() + Duration::from_secs(1),
            false,
        )
        .unwrap();
        assert!(!addresses.is_empty());
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(allowed_address("64:ff9b::808:808".parse().unwrap(), &[]));
    }
    #[test]
    fn shorter_discovered_layout_requires_public_ipv4_under_all_six_interpretations() {
        let discovery = ["2001:4860:c000:aa::", "2001:4860:c000:ab::"]
            .map(|a| SocketAddr::new(a.parse().unwrap(), 0));
        assert!(allowed_address(
            "2001:4860:808:808:8:808:808:808".parse().unwrap(),
            &discovery
        ));
        assert!(!allowed_address(
            "2001:4860:808:808::a00:808".parse().unwrap(),
            &discovery
        ));
        // Exact N1 forged /96 pair remains denied independently of its claim.
        let forged = ["64:ff9b:1:a00:8:800:c000:aa", "64:ff9b:1:a00:8:800:c000:ab"]
            .map(|a| SocketAddr::new(a.parse().unwrap(), 0));
        assert!(!allowed_address(
            "64:ff9b:1:a00:8:800:808:808".parse().unwrap(),
            &forged
        ));
    }
    #[test]
    fn absent_discovery_never_rejects_independently_public_addresses() {
        for address in [
            "64:ff9b::808:808",
            "2001:4860:122:344::808:808",
            "2606:4700:4700::1111",
        ] {
            assert!(allowed_address(address.parse().unwrap(), &[]));
        }
        let discovery = ["2001:4860:122:344::c000:aa", "2001:4860:122:344::c000:ab"]
            .map(|a| SocketAddr::new(a.parse().unwrap(), 0));
        assert!(allowed_address(
            "2001:4860:122:344::808:808".parse().unwrap(),
            &discovery
        ));
        assert!(allowed_address(
            "2001:4860:122:344::808:808".parse().unwrap(),
            &discovery[..1]
        ));
        assert!(!allowed_address(
            "2001:4860:122:344::a00:808".parse().unwrap(),
            &discovery
        ));
    }
    #[test]
    fn replaced_tls_roots_also_replace_the_certificate_verifier() {
        use rustls::pki_types::{pem::PemObject, CertificateDer, UnixTime};

        let server =
            CertificateDer::from_pem_slice(include_bytes!("../tests/certs/server.pem")).unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let verify = |config: &ClientConfig| {
            config
                .verifier
                .verify_server_cert(&server, &[], &name, &[], UnixTime::now())
                .is_ok()
        };
        let production =
            ClientConfig::production(Endpoint::new("localhost", 443).unwrap()).unwrap();
        assert!(!verify(&production));
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(include_bytes!("../tests/certs/ca.pem")).unwrap())
            .unwrap();
        let private = production.with_tls_roots(roots).unwrap();
        assert!(private.public_only);
        assert!(verify(&private));
    }
    #[test]
    fn cached_path_is_invalidated_when_local_route_source_changes() {
        let mut roots = rustls::RootCertStore::empty();
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        roots
            .add(CertificateDer::from_pem_slice(include_bytes!("../tests/certs/ca.pem")).unwrap())
            .unwrap();
        let config =
            ClientConfig::with_roots(Endpoint::new("localhost", 443).unwrap(), roots).unwrap();
        let address = "127.0.0.1:443".parse().unwrap();
        let mut path = WinningPath {
            host: "localhost".into(),
            port: 443,
            proxy: None,
            address: Some(address),
            local_ip: route_source(address),
            carrier: Carrier::Native,
            expires: Instant::now() + Duration::from_secs(30),
        };
        assert!(path.matches(&config));
        path.local_ip = Some("192.0.2.1".parse().unwrap());
        assert!(!path.matches(&config));
    }
    #[test]
    fn mss_hints_expire_and_ignore_unrelated_timeouts() {
        for message in [
            "relay deadline expired",
            "TLS socket idle deadline expired",
            "video acknowledgment deadline expired",
            "queued video frame deadline expired",
        ] {
            assert_eq!(
                mss_stall(&io::Error::new(io::ErrorKind::TimedOut, message)),
                None
            );
        }
        for reason in [MssReason::WriteStall, MssReason::RecordStall] {
            assert_eq!(
                mss_stall(
                    &wire::Stall {
                        mss_reason: Some(reason),
                        write: true
                    }
                    .error()
                ),
                Some(reason)
            );
            assert_eq!(
                mss_stall(
                    &wire::Stall {
                        mss_reason: None,
                        write: true
                    }
                    .error()
                ),
                None
            );
        }
        let mut roots = rustls::RootCertStore::empty();
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        roots
            .add(CertificateDer::from_pem_slice(include_bytes!("../tests/certs/ca.pem")).unwrap())
            .unwrap();
        let config =
            ClientConfig::with_roots(Endpoint::new("localhost", 443).unwrap(), roots).unwrap();
        config.reduce_mss_after_stall();
        let clone = config.clone();
        assert!(clone
            .hints
            .lock()
            .unwrap()
            .reduced_mss
            .is_some_and(
                |(until, reason, _)| until > Instant::now() && reason == MssReason::ExplicitStall
            ));
        clone.hints.lock().unwrap().reduced_mss = Some((
            Instant::now() - Duration::from_secs(1),
            MssReason::ExplicitStall,
            1200,
        ));
        assert!(!config
            .hints
            .lock()
            .unwrap()
            .reduced_mss
            .is_some_and(|(until, _, _)| until > Instant::now()));
    }
    #[test]
    fn concurrent_default_mss_failures_keep_the_working_1200_hint() {
        let config = ClientConfig::production(Endpoint::new("localhost", 443).unwrap()).unwrap();
        config.remember_mss_stall(MssReason::TlsHandshakeStall, None);
        config.remember_mss_stall(MssReason::TlsHandshakeStall, None);
        assert_eq!(config.hints.lock().unwrap().reduced_mss.unwrap().2, 1200);
        config.remember_mss_stall(MssReason::TlsHandshakeStall, Some(1200));
        assert_eq!(config.hints.lock().unwrap().reduced_mss.unwrap().2, 512);
    }
    #[test]
    fn refused_tcp_connections_do_not_start_mss_recovery() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut config =
            ClientConfig::production(Endpoint::new("localhost", port).unwrap()).unwrap();
        config.public_only = false;
        let error = open(
            &config,
            &Cancel::new(),
            Instant::now() + Duration::from_secs(4),
        )
        .err()
        .unwrap();
        assert_eq!(ConnectError::from_io(&error).attempts.len(), 2);
        assert!(config.hints.lock().unwrap().reduced_mss.is_none());
    }
    #[test]
    fn mss_step_down_uses_failed_socket_and_ignores_other_errors() {
        assert_eq!(next_mss(None), 1200);
        // Two default-MSS lanes independently choose 1200, even after the first
        // lane has published its hint. Only a socket using 1200 can choose 512.
        assert_eq!(next_mss(None), 1200);
        assert_eq!(next_mss(Some(1200)), 512);
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::TimedOut,
        ] {
            assert!(handshake_stall(&io::Error::from(kind)).is_none());
        }
    }
    #[test]
    fn policy_failures_outrank_reachability_failures() {
        let failures = [
            Failure::Timeout,
            Failure::ConnectionBlocked,
            Failure::TlsRejected,
            Failure::ProxyRefused { status: 403 },
            Failure::ProxyAuthenticationRequired,
        ];
        for pair in failures.windows(2) {
            assert!(failure_priority(&pair[0]) < failure_priority(&pair[1]));
        }
        assert!(
            failure_priority(&Failure::TlsInterception {
                issuer: "Test CA".into()
            }) > failure_priority(&Failure::ProxyRefused { status: 403 })
        );
    }
    #[test]
    fn discovery_order_and_total_budget_use_injected_clock() {
        assert!(direct_first(ProxyOrder::Automatic, false));
        assert!(!direct_first(ProxyOrder::ProxyFirst, false));
        assert!(!direct_first(ProxyOrder::Automatic, true));
        assert!(direct_first(ProxyOrder::DirectFirst, true));
        assert!(direct_first(ProxyOrder::DirectFirst, false));
        assert!(!direct_first(ProxyOrder::ProxyFirst, true));
        let now = Instant::now();
        let end = bounded_deadline(now + Duration::from_secs(10), now, Duration::from_secs(4));
        assert_eq!(end, now + Duration::from_secs(4));
        assert_eq!(
            bounded_deadline(
                end,
                now + Duration::from_millis(3900),
                Duration::from_millis(750)
            ),
            end
        );
    }
    #[test]
    fn concurrent_lanes_share_the_short_intermediate_mss_probe_budget() {
        let until = Instant::now() + Duration::from_secs(30);
        assert_eq!(
            rung_budget(750, Some((until, MssReason::TlsHandshakeStall, 1200))),
            Duration::from_millis(150)
        );
        assert_eq!(
            rung_budget(750, Some((until, MssReason::ExplicitStall, 1200))),
            Duration::from_millis(750)
        );
        assert_eq!(
            rung_budget(750, Some((until, MssReason::TlsHandshakeStall, 512))),
            Duration::from_millis(750)
        );
        assert_eq!(rung_budget(750, None), Duration::from_millis(750));
    }
}
