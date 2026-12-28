# Changelog

The release workflow publishes the section that matches the tag as the
GitHub release notes, so each version gets a heading of the form
`## X.Y.Z (date)`.

## Unreleased

- Windows viewers can submit the next queued frame sooner when a decoder
  holds the first picture until it receives more input.
- Release downloads no longer include a source archive.
- Latch 4.x and 5.x no longer update themselves, because the repository they
  check is private. Install the current version once from the release page.
- Remove the default relay. The shared relay at `relay.latch.rune.foo` was
  shut down, so automatic relay recovery is now off until you name a relay you
  run, and older settings that still point to it are ignored.
- When **Start Latch when you log in** is on, a sign-in task retries every five
  minutes if Windows skips the Run key or the host crashes. Choosing Stop
  keeps the host off until you start it again or sign in again.
- Keep Windows streams running through administrator prompts and the lock
  screen. To see and control these screens, enable **Control windows that
  run as administrator** and rerun **Set up as administrator**. Without
  the helper, Latch explains the interruption and retries the connection
  without disabling the video encoder.
- Restore the Windows display size after an administrator prompt or lock,
  and don't leave it at 800×600 when Windows refuses the change.
- Keep Windows mouse and keyboard input responsive when a foreground game
  denies cursor confinement, including through the elevated input helper.
- Point to the line and column of invalid settings without copying private
  settings or folder names into the log. Keep the last working host settings
  during an in-place save.
- Have `latch-relay` name invalid options and limits, reject ambiguous key
  files, and exit with status 2 for configuration mistakes.
- Hold early relay traffic until both lanes finish setup. Discard it if the
  connection times out or is cancelled.
- Keep the host running when a viewer reports an impossible round-trip time,
  and refuse cursor and picture sizes outside the protocol in the viewer.
- Stop writing typed text and key codes to the host log when input fails.
- Fix stretched letter spacing in wrapped menu help text.
- Keep a paste at the start of a stream from echoing back over the viewer's
  clipboard. Discard pending text when the host copies an image or files,
  and show how many bytes were copied when Latch shortens a long paste.
- Say **Latch isn't answering** instead of **Offline · Turn it on to connect**
  for a machine Tailscale lists as online when no Latch host responds, and skip
  relay warnings and stream recovery for it.
- Escape `%%s` in `deploy/native/latch-display.service` so systemd does not
  expand `%s` to the user's shell when writing the X authority cookie on fresh
  headless Linux installs.
- Say **Your relay dropped** instead of **Relayed via Tokyo** when
  Tailscale leaves a working peer relay for its DERP relay after packets go
  missing, and blame the packet loss instead of the router in Connection
  details. Tailscale's status cannot tell a briefly untrusted peer relay
  from DERP alone, so a PC seen on a peer relay in the last 90 seconds
  counts as one that dropped.
- Accept Linux updates again after a full disk kept an interrupted update from
  being recorded, without restarting the service first.
- Discard pending updates when the release changes or automatic updates
  are turned off. Keep interrupted downloads out of the cache and preserve
  the previous Mac app until the replacement launches.
- Wait for a stream to end before restarting an older background service.
  Report when the service refuses to stop or an update cannot be confirmed.
- Stop the Linux viewer from closing itself when a stalled X server recovers
  while the keyboard is captured.
- Keep Linux screen sharing and screen readers connected when a D-Bus message
  includes an unfamiliar header field or flag.
- Close failed stream connections and stop clipboard sync while reconnecting.
  Show the reason when a stream cannot restart and keep private host error
  details out of viewer connection logs.
- Keep physical key mapping after focus or full-screen changes, match the
  display at any UI zoom, and keep the pointer aligned across wide displays.
  Disconnecting during a display change now cancels the restart.
- Resume sound after a device change or underrun even when network jitter
  exceeds the playback queue's 120 ms limit.
- Keep a delayed clipboard poll from replacing a newer paste, and recognize
  a fresh copy of the original text on Mac and Linux hosts.
- Restart video at a keyframe after a failed UDP batch. Close the control
  connection when a write fails so the session can reconnect.
- When decoding falls behind, resume at a recent queued keyframe if one
  is available.

## 6.1.1 (2026-11-16)

### Windows input

- Show a warning in the viewer when an administrator application blocks
  mouse and keyboard input. Name the application and explain how to enable
  administrator-window control in the host's Sharing settings and apply setup.
- Wait for the elevated input helper to finish starting before showing the
  warning, and check again if the helper disconnects.
- Keep stream stopping responsive while input injection is pending.

## 6.1.0 (2026-11-16)

### Highlights

- Streams on networks that block, throttle or inspect UDP. Latch negotiates
  the media path with the host and moves to the relay, over native TLS or
  HTTPS WebSocket on TCP 443 and through HTTP proxies, when UDP is blocked,
  lossy or rate-limited, then returns to UDP when it recovers. TLS
  interception and captive portals now show a clear error.
- Linux hosts can share a Wayland desktop through the desktop portal.
- The viewer can choose which of the host's displays to share.
- Keyboard input keeps physical key positions between Windows, macOS and
  Linux.
- Windows and Mac hosts send the pointer separately from the video.
- Latch 4.x and 5.x installs can update themselves to this release.

- Add Linux Wayland screen sharing through the desktop portal and runtime-loaded PipeWire, with linear DMA-BUF capture, shared-memory fallback, RemoteDesktop input, and persisted portal approvals in Sharing setup.

### Input

- Preserve the previous default Command/Ctrl and clipboard mapping in every mouse
  mode, including hosts running Latch 6.0.0 or older. Mac Control stays Ctrl
  by default. Add an off-by-default **Control key acts as Windows key** choice
  beside **Send keys as pressed**, mapping Control to Win/Super with a free
  mouse and back to Ctrl during game capture. Re-target held modifiers on
  capture changes. Disable the Control-key choice for older hosts and while
  Send keys as pressed is selected, with an explanation. Keep Send keys as
  pressed as the explicit all-mode opt-out. Restore the Mac Quit
  and Hide menu override in windowed free-mouse streams. Preserve native
  paste fallback when the viewer clipboard contains an image or no text.
- Move Windows keyboard capture to a dedicated message-loop thread with a
  bounded queue, all-modifier ordering and a 250 ms UI watchdog. Pump Windows
  messages with GetMessageW and stop with a posted WM_QUIT. Renew capture
  every 83 ms independently of video. Drop unmatched ordering barriers after
  8 ms once the UI keyboard queue is idle, preserving stalled chords without
  releasing held input. Release X11 grabs after a 250 ms UI stall and replay grabbed media controls locally.
  Leave the X11 watchdog idle without a grab. After a two-second lock stall,
  probe the X server on a separate connection and log then abort only if it
  answers while the display lock remains stuck. Wait for a slow server to recover.
  Constructed-event tests cover every viewer/host pair and default mouse
  state, with exact native event sequences and previous-release byte recordings.
  The Linux CI Xvfb step requires exactly one passing isolated test for local
  media replay, real UI-heartbeat renewal, grab expiry, slow-server recovery
  and stuck-display recovery.
  Real-hardware verification remains open for Windows hook latency and timeout
  recovery, remappers such as AutoHotkey and PowerToys, global hotkeys,
  media-key daemons, non-US layouts and IMEs. The capture-click sequence
  Win↓ … Ctrl↓ Win↑ against Windows also awaits hardware verification,
  with the Start menu expected to stay closed.

- Restore legacy keyboard compatibility, negotiate elevated helper positions,
  and acknowledge unknown future positions without blocking input. Recover
  native Mac ISO/JIS positions, scope system-key capture to fullscreen or
  captured mouse, and keep modifiers reachable with a safe shortcut swap.

- Send viewer mouse and keyboard input directly from OS events on macOS,
  Windows and Linux, preserving input ordering, capture, focus and local
  shortcuts while avoiding the next UI frame for ordinary input.
- Preserve sided native modifiers and focused Win/Super/Command input
  between viewers and hosts. Add a Command/Ctrl mapping choice on every
  viewer, toolbar actions for reserved shortcuts and native focus-loss
  releases.
- Preserve ISO, numpad and Japanese/Korean positions with a negotiated
  key-position extension and the original 6.0.0 egui/text path. Expand native keyboard maps,
  macOS media events and shared cross-platform event-construction tests.

### Windows streaming

- Windows hosts send the pointer's shape and visibility apart from the video,
  and a focused viewer in free-mouse mode draws the pointer itself at its own
  mouse position, so the pointer no longer waits for a video frame, including
  on a static desktop. Colour, monochrome and masked-colour pointers are
  converted, with an outline where a pointer inverts what is under it.
  Live Windows capture of the separate plane is unverified.
- The pointer stays in the video, as in 6.0.0, when the viewer does not
  support the separate pointer, in captured mouse mode for games, and whenever
  Windows cannot supply a readable pointer shape. Video continues if every
  shape read fails. If Windows never supplies a readable shape, the pointer
  stays absent until one becomes readable.
- While the focused viewer drives the pointer, its own position wins: when an
  application or another mouse moves the host pointer, the drawn pointer stays
  put until the viewer's mouse next moves. A viewer that loses focus while its
  pointer is over the stream shows no host pointer until it is focused again.
- Pointer shapes survive resolution changes and capture restarts, and reset
  when the viewer reconnects or chooses another display. Windows reports the
  display it actually captures to the display chooser, including after a
  missing display falls back to the default.
- Windows and Mac hosts share one pointer tracker and the same wire messages.

### Deployment

- Upgrade the single Seoul relay to native TLS and HTTPS WebSocket on TCP 443,
  retain its durable quota, and apply always-on TCP MTU probing. Record the
  verified backups, the initial 0.877-second upgrade and the 0.937-second
  reinstallation. The before/after measurements ran on unstable campus Wi-Fi
  and most timed out: sustained 20-Mbps and WebSocket throughput are unverified.
- Enable Lightsail IPv6 and matching firewall scopes, verify public IPv6 TLS,
  and publish a DNS-only AAAA while preserving the existing A record.
- Add explicit carrier and CONNECT proxy options to the bounded paired probe,
  with per-lane diagnostics and carrier-selection regression tests.
- Consolidate the Seoul native TCP/TLS and Tailscale UDP peer relays on the
  existing Lightsail instance. Add reproducible socket, queue, forwarding
  offload, descriptor and memory tuning, with bounded before/after measurements,
  bundle and transfer cost estimates, IPv6 findings and completed EC2 teardown.

### Relay connectivity

- After 60 seconds without retained-proxy success, try direct access first and
  keep the proxy as fallback. Renew its preference on every successful proxy
  connection and replace settings on successful discovery.
- Allow 1.5 seconds for anonymous probe headers on high-latency, lossy paths
  with bounded connection lifetimes and admission/byte limits. Evict the oldest
  incomplete header under slot pressure and use 250 ms ACME classification
  grace after ordinary admission credits are exhausted.
- Deduplicate host network notices per viewer. Clear portals on the first fresh
  open result and require two redirect rounds for re-entry after open, preserving
  retry backoff across flapping and immediate first-time detection.
- State relay maintenance interruption estimates and explain standalone renewal
  and loss of the port-80 probe after rollback.
- Keep relay connections usable when local wake notifications are unavailable,
  and preserve short-timer precision on Windows.
- Keep anonymous connectivity checks and certificate challenges responsive
  while the relay is idle, and enforce their request and admission deadlines.
- Forward relayed video, audio and input as soon as sockets or local send
  queues are ready, reducing latency on busy machines and systems with coarse
  timers while retaining bounded queues, deadlines and durable quotas.
- Retain working PAC proxies across incomplete discovery, promptly recheck after
  sign-in, and measure portal waiting from detection. Report host-labelled
  network failures and preserve TLS interception evidence across routes.
- Protect HTTP challenge capacity from missing-token requests and idle headers.
  Document and test backup, rollback and renewal-timer handling for relay upgrades.

- Discover OS and environment CONNECT proxies without delaying session start.
  Explain proxy authentication, captive portals, TLS interception, HTTPS-only
  fallback and restricted Tailscale paths in the viewer and examples. Open
  network sign-in in the browser and resume a pending stream after sign-in.
- Serve an anonymous HTTP connectivity probe and ACME webroot on the relay's
  optional port-80 listener. Preserve compatibility with relays lacking it.
- Retry TCP packet-size black holes with 1200- then 512-byte MSS and retain the
  selected carrier, proxy and MSS reason in connection diagnostics. Linux applies
  MSS before connect. macOS applies it after connect for outgoing data, and
  macOS and Windows rely on relay TCP MTU probing for the certificate flight.
  Windows skips client MSS recovery rungs.

- Add a repeatable native TLS/WebSocket/CONNECT carrier comparison at four
  emulated path conditions, plus a cross-platform 20-Mbps delayed-path
  regression test. Preserve whole-run probe latency distributions and report
  cumulative and post-warm-up payload rates.
- Add HTTPS WebSocket relay fallback on TCP 443 alongside native
  `latch-relay/1` TLS, with shared admission, durable quotas and bounded queues.
- Add explicit HTTP CONNECT proxies with redacted Basic credentials and a
  bounded native-to-WebSocket connection ladder. Expose typed carrier and
  failure diagnostics, including TLS interception, captive portals and proxy
  authentication or refusal.
- Listen on IPv4 and IPv6, accept DNS64/NAT64 destinations with public-address
  filtering, and retain address racing and Windows connect readiness checks.
  Retry stalled Linux TCP paths with a reduced MSS and enable Linux server
  TCP MTU probing in the deployment kit.
- Harden DNS64 discovery and embedded-IPv4 validation while always denying
  private and tailnet destinations. Aggregate IPv6 admission by /64 and evict
  old rate windows so new sources can compete for capacity. Deny RFC 8215
  local-use destinations across every layout, keep optional DNS64 discovery on
  its own bounded worker for IPv6-only routes, and accept public well-known
  NAT64 answers without relay A records.
- Report early TLS closes as blocked or relay busy, keep verified HTTPS upgrade
  rejection retryable, wipe proxy credential buffers, sanitize certificate issuer
  text, and aggregate decoy traffic without consuming failure diagnostics.
- Reuse successful carrier/address selections across lanes and grants. Expire
  reduced-MSS hints after 30 seconds and report their stall cause. Cover malformed
  WebSocket frames and control floods over real daemon sockets. Restart the full
  ladder with fresh DNS after stale cached paths, invalidate shortcuts on local
  source changes, and require large-segment loss evidence for automatic MSS hints.
  Cover 280 ms RTT recovery and retry non-blocking test accepts with deadlines.

### Streaming

- Fix stale or missing host pictures and decoder buffering on Windows. Declare
  zero H.264/HEVC reordering on hosts, normalize legacy hosts' parameter
  sets in the Windows viewer, preserve decoder output identities, and
  expose held-picture counters in stream statistics. Returning every ready
  output fixes intermittent picture loss with Linux-encoded streams. Windows
  CI also exposed intermittent first-picture withholding. For explicit
  zero-reorder sequences, allow cold-start and reconfigured first pictures
  the existing one-second decode deadline with a 20 ms reply margin. Use a
  50 ms steady-state wait, preserving polling after a single slow picture.
  After a missed picture, probe without further waits. Two consecutive
  inputs returning only the previous picture confirm retained delay and
  disable polling with one warning per decoder instance. Keep each original
  sample identity and the decoder's pipeline latency, with no decode error
  from this fallback. A decoder that retains one picture can cost about one
  second without a picture and one keyframe request when a stream starts
  and after each reconfiguration.
  Polling stress tests used the software decoder. A short hardware H.264
  replay returned every picture immediately, so hardware polling and
  switch-off remain unverified. The same fallback applies to hardware decoders.
  CI retains its strict picture-on-every-call assertions. Bound drain passes
  by time and call count, and report timeout phases, elapsed times and recent
  output status. Parameter sets rejected
  by the optimizer, including streams declaring nonzero reordering, pass
  through unchanged with rate-limited warnings. Verification covers Mac
  VideoToolbox H.264 and HEVC through Media Foundation's software decoder
  and one AMD GPU, with NVENC, VA-API and AMF normalisation on hardware,
  Intel and NVIDIA DXVA, and physical presentation unverified, and streams
  whose encoder declares frame reordering keep their decoder delay.

- Repair late desktop audio packets while their samples are still queued
  for playback, recovering more audio in deterministic burst-capture loss
  tests with the existing playback latency and queue controller. Real-network
  audible results remain unmeasured.
- Choose which of a host's displays to share. Hosts list their displays in
  `/v1/status` (`streamer.displays`), and the viewer offers them in the
  machine's menu in the list and in the stream toolbar, remembered per
  machine. A choice made during a stream reconnects on that display. Hosts
  that do not list displays, and viewers that do not choose, keep sharing
  the display the host picks: the virtual display on Windows, the main
  display (or `LATCH_MAC_DISPLAY`) on a Mac, the whole X screen on Linux.
  `StreamRequest.display` is additive and omitted when nothing is chosen.

- Send viewer mouse and keyboard input directly from OS events on macOS,
  Windows and Linux, preserving input ordering, capture, focus and local
  shortcuts while avoiding the next UI frame for ordinary input.
- Add runtime-loaded Linux VA-API H.264 and HEVC/Main10 viewer decoding,
  profile and resolution probing, EGL DMA-BUF presentation with readback
  fallback, and automatic software recovery after hardware failures.

### Mac hosts

- Send system cursor shapes and visibility through the existing local cursor
  plane when the viewer negotiates it. ScreenCaptureKit omits the pointer in
  free mouse mode and restores composition for captured mode, hidden/off-display
  readings and older viewers. Return after 1 s of stable visible/on-display
  readings and at least 3 s in composition, bounding switches to two per 3 s.
  Latch unreadable shapes, stale/stalled sampling and configuration failures
  until capture restarts. Retry failed configuration at most once per 3 s.
  Check shapes at most 30 Hz, skip bitmap copying for reused immutable CGImages,
  and cache rasterized Retina artwork. Scale images and hotspots to the captured
  display and encoded picture. Cross-application hide/unhide and cross-machine
  cursor handoff remain unverified on real hardware.
- Check virtual-HID signing and cache a single inactive capability probe
  before advertising lazy gamepad slots. Current ad-hoc builds explain Apple's
  virtual-HID entitlement restriction in the viewer. Add entitlement-gated
  IOHIDUserDevice lifecycle, Xbox-style/DS4 report conversion and output-feedback handling, with tests.
  Cancel every pad before waiting against one shared 2 s teardown deadline.
  The entitled gamepad path, native enumeration and rumble remain unverified
  on real hardware and blocked by signing in current ad-hoc builds.

### Testing

- Report host frame production, capture/conversion/encode timing, send progress
  and pacing lateness on relay runtime failures. Give the UDP forwarder full
  socket buffers, retry temporary send backpressure, and drive delayed TCP
  forwarding with socket readiness and delivery deadlines.
- Add a Linux network-namespace harness and privileged Docker runner for
  real headless streams through blocked, lossy, proxy, TLS-inspecting,
  captive-portal and MTU-limited networks. Record decoded video, sound,
  input and path recovery in CI, with strict expected-failure tracking.
- Add artifact-exchanged host/viewer interoperability CI across Windows,
  macOS and Linux x64/arm64, with decoded media, native input construction,
  clipboard contracts and explicit known-gap assertions.
- Schedule the relay throughput fixture with socket readiness and bounded
  per-direction delay queues. Wake the sender for received frames or its next
  send deadline, and report offered, accepted, refused and delivered frames
  plus gateway deadline lateness and local wake/timeout timing for native TLS
  and WebSocket carriers.
- Time the relay daemon's low-credit wake test from the peer's write, so a
  late-starting helper thread on a loaded runner no longer fails it. Only a
  wait that returns with a ready socket within the bound ends the test.
- Repeat the relay probe's delayed-header test only when its own sleeps
  overran the header deadline before the headers were sent. Every attempt
  that sends its headers in time must be answered.

- Synchronize shutdown, quota and decoder-probation fixtures, and require every WebSocket flood case to complete after bounded admission retries. Cover exhausted quota at grant creation and offered-grant attachment, and report every failing test binary in CI and release validation while retaining failure exit status.

### Networking

- Add core network-environment discovery for system proxies, captive portals,
  Tailscale reachability and IPv4/IPv6/NAT64, with bounded worker calls,
  credential redaction and a standalone diagnostic example.
- Keep proxy credentials scoped to their configured host and port, expose
  typed network warnings, coalesce each network check independently, bound
  subprocess output and Windows WPAD waits, and validate ambiguous DNS64
  answers. Refresh the latest requested network generation automatically.
  Add macOS and Windows system-API smoke tests.

### Packaging

- Publish each release's macOS and Windows archives on the source
  repository too, as its latest release, while that repository is public.
  Latch 4.x and 5.x check there for updates, so they now find new versions
  and update themselves. The `brolink-*` archives that only 4.0 reads move
  there and no longer appear on `latch-releases`.
- Separate Linux manifest, archive and installation retry back-off so returning
  online can download a known release at the next ordinary check. Reset archive
  retries after verified download and preserve bounded retries when a supervisor
  dies before swapping. Reset legacy shared retry state once on migration.
  Roll back promptly after a definitive systemd failure, repair user-owned
  regular lock files to `0600` through verified descriptors, preserve original
  launch errors and share transfer-rate accounting across redirects.
  Add bounded diagnostics for fixture assertions, a 15-second rollback assertion
  and a real `latch-host` systemd startup/status smoke check. Both cases passed
  in the x64 and arm64 systemd jobs at `18a36e9`. Create lock directories
  explicitly as `0700` and repair their modes through verified descriptors under umasks `002`
  and `022`. Accept owner-authorized group access on user-owned ancestors while
  refusing foreign owners and non-sticky world-writable ancestors. Persist
  rollback intent before restoring the binary, logging journal-write errors
  while restoration and restart proceed. Recover interrupted restore renames
  and suppress failed releases using the consumed previous link. Keep an
  already running original service alive through persistent journal-write errors.
  Document that journal access makes the Latch data directory `0700`, including
  configured `LATCH_DATA_DIR` paths and newly created parents. Persist legacy retry
  resets immediately and debug-log systemctl failure-check errors.

- Add verified Linux self-updates for user-owned release binaries, with
  architecture selection, private same-filesystem staging, atomic replacement,
  service restart and post-update health rollback. Keep package-manager,
  Nix, protected and container installs on their deployment update paths.
  Add native x64/arm64 CI fixture updates and a headless `--self-update` request.
  Persist supervisor progress and failures, recover interrupted swaps, avoid
  downloading releases already installed by the local service, and suppress
  retries of the exact release after supervisor installation or recovery failures
  until an explicit request. Transient retries use persisted exponential back-off
  from 15 minutes to 24 hours and reuse verified cached archives. Successful
  installation, a new release and Check now reset the delay.
  Require Linux 5.3+ before downloading and a working systemd user manager for
  systemd-supervised services. Journal and cleanup errors are reported without
  preventing service startup. Downloads use a size-derived deadline and rate floor.
  The `Linux updater systemd` CI jobs (x64, arm64, GitHub Ubuntu 24.04 runners with a systemd user manager) show, with a fixture service, that the supervisor survives `systemctl --user restart latch.service`, that a wrong-version replacement is rolled back and the previous release keeps answering, and that a supervisor killed after the swap is rolled back when the service next starts.
  The fixture adds crash-on-start/start-limit rollback and running-service
  recovery cases, which pass on both architectures. The real `latch-host` binary under systemd,
  supervisor argv parsing, self-pinning and real GitHub manifest fetching are
  outside that fixture. No Linux desktop machine was available. Real GUI reopening and stream continuity across updates remain untested. Streams
  admitted during probation can be cut by rollback, as on Windows. Refusing
  toolbox/distrobox through container detection remains a documented follow-up.

- Add a Scoop manifest, AUR packages (`latch-remote-bin` from the release
  binaries, `latch-remote` from the source archive) and a Nix flake that
  builds Latch from source or packages the release binary. A CI workflow
  checks them against the published release, and
  `scripts/bump-packaging.py` updates them after the next one. None is
  published to a bucket, the AUR or nixpkgs yet.
- `install-host.ps1` creates the per-user Run key when a Windows profile
  has none, instead of failing.

### Dependencies

- Upgrade objc2 and AppKit bindings together, x11rb and libloading, preserving
  macOS integration and Linux X11 abstract-socket connections.

### Documentation

- Document host and viewer support on Windows, macOS and Linux, with code
  evidence, verification scope, all six streaming directions and in-flight
  work. Correct platform and cursor claims.

### Streaming and recovery

- Prevent legacy-session feedback and statistics locks from blocking startup,
  decode-starvation and media-stall watchdogs.

- Preserve elapsed UDP pacing credit when recent waiting wakes establish a
  coarse clock, bounded to 30 ms. Update that history only after pacing
  waits. Keep isolated hiccups and long stalls at the ordinary one-ms burst
  and apply rate cuts immediately.
- Prevent macOS timer coalescing from delaying live frame production and
  video pacing, even when the host process is backgrounded. Report
  individual production-stage waits and CPU work in failure diagnostics.
- Weight reduced-offer UDP loss evidence by covered receive time so coarse
  feedback windows across at least two reports can qualify a damaged path for
  relay recovery. Retain relay preparation while damage evidence is active
  and bitrate or FEC still limits a busy picture after loss clears. Release
  the retained damage reason on clean slow UDP after that evidence expires.
  Let an already-requested, quality-limited preparation finish within its
  six-second negotiation bound, then withdraw a clean UDP path's offer.
- Preserve the 100 ms idle-picture repeat phase across late wakes and restart
  the phase after a long stall.
- Prepare relay recovery after 350 ms without UDP. Distinguish persistent
  UDP damage from shared-uplink congestion and use RTT-relative recovery
  timers. Detect silent relay ACK stalls before the hard transport deadline.
- Reassess UDP after five seconds using paced, ramped checks sized from
  actual relay delivery and sharing its congestion budget. Start returned UDP
  at its measured rate. Preserve held input, gamepads and sound.
- Negotiate datagram-size tests and reduce video and input packet sizes for
  path-MTU black holes. Shorten audio packets only after measuring a smaller
  MTU, preserving the previous packet rate on healthy paths.
- Shorten active-relay retry and grant-renewal cooldowns to 100 ms. Recover
  priority backpressure through UDP and fresh relay authorization.
- Show the media path, reason and elapsed time in Stream performance, with
  a brief notice when the path changes. Preserve protocol-1 compatibility
  with 6.0.0 hosts and viewers, including their original timers and handoffs.
- Cancel cleared preparation triggers, reuse prepared grants within their
  lifetime, back off repeated cancellations and cap grant starts at sixty
  per session-hour. Coalesce path notices and expose typed carrier and reason
  values for network-environment wiring.
- Move relay quota persistence off the network loop and batch durable byte
  reservations so credited video and priority lanes keep running during disk flushes.

## 6.0.0 (2026-11-14)

### Streaming and recovery

- Add a public native TCP/TLS relay with ALPN `latch-relay/1`, separate
  video and priority lanes, and end-to-end ChaCha20-Poly1305 records with
  HKDF-SHA256-derived traffic keys. Fresh lane tickets and session keys
  travel only over authorized Tailscale control.
- Attempt relay recovery after missing video, sustained UDP damage, or
  persistently limited busy video when
  both peers advertise support. Complete encoded frames bypass UDP
  packetization and FEC. Sound, microphone, input, gamepad feedback and
  bounded control messages use the priority lane. All cursor and terminal
  messages retain the original ordered control connection.
- Bound negotiation, queues, frame acknowledgements, stalls and retries.
  Relay failure returns routing to UDP. Priority backpressure ends the
  session and releases held input. Probe for recovered UDP and renew finite
  grants. Healthy handoffs and host retry deferrals do not count as relay
  failures. Keep relay bitrate recovery separate from decoder backlog.
- Preserve explicit Stop and takeover through relay teardown. Bound both
  relay control inboxes and classify priority exhaustion as recoverable.
- Race bounded IPv4/IPv6 connection attempts and wait for actual socket
  readiness before TLS, including Windows pending-connect behavior.
- Reduce software H.264 picture size when the current bitrate cannot fit a
  bounded frame; restore size when bandwidth returns.
- Keep reconnecting after unexpected drops with 2, 5 and 10 second waits,
  then jittered 20–30 second waits until stopped. Discovery and resume can
  advance a retry. Refusal, takeover and intentional host termination stop
  automatic retries. Missing or stalled decoded video and unacknowledged
  input end unhealthy sessions independently of control keepalives.
- Keep host input acknowledgments pending while retrying failed injection
  for up to two seconds, then drop a persistently failing event so later
  input can proceed. Bound the viewer's pending input and acknowledgment
  watchdog so teardown can release held keys and buttons.
- Require the local control token before collecting local request bodies,
  including update uploads.

### Distribution and deployment

- Move consumer downloads to public `latch-remote/latch-releases` while
  development source stays private in `latch-remote/latch`. Publish the
  corresponding GPL source snapshot, license and notices with every
  release. The license remains GPL-3.0-or-later.
- Read public static `release.json` without consumer credentials. Validate
  exact version-tagged URLs, byte sizes and SHA-256 digests. Receiving
  Windows hosts fetch the claimed version's manifest independently.
- Scope the publisher App token to the distribution repository. Assemble
  and verify a bounded asset set before making its draft release public.
- Use GitHub-hosted Linux runners by default, with optional
  `LINUX_X64_RUNNER` and `LINUX_ARM64_RUNNER` overrides. Blacksmith capacity
  remains subject to external verification. Pages and private-source
  attestations are opt-in. Builds have no new publisher signing or
  notarization guarantee.
- Add durable relay quota accounting and bounded anonymous pilot
  admission. The dedicated AWS Lightsail endpoint `relay.latch.rune.foo:443`
  has public TLS and a persistent monthly budget. Quota exhaustion refuses
  new work without restarting the daemon. Failure logs use bounded,
  non-sensitive categories. Synthetic campus field tests exercise real
  relay traffic; large-concurrency qualification remains outstanding.

### Upgrading and privacy

Install 6.0.0 once from the public release page if an older copy still uses
the former update endpoint. An older Windows host can reject a push from a
new Mac for the same reason. Preserve settings and restart the host service
after changing its relay endpoint. Installation and migration steps are in
`README.md` in the corresponding source snapshot.
[Source snapshot](https://github.com/latch-remote/latch-releases/releases/download/v6.0.0/latch-6.0.0-source.tar.gz)

The relay can observe public IP addresses, timing and traffic volume.
Opt out in **Settings → Stream relay → Recover automatically through the
Latch relay**. Native TLS needs compatible network policy and supported
CPU features, and relay use has session, byte and monthly transfer limits.
Tailscale-authenticated control remains required. `docs/USING.md` in the
source snapshot describes relay behavior and limits.

## 5.3.0 (2026-11-09)

5.2.0 was tagged on 4 November but its release was never published, so
this is the first release that carries its work as well: quality profiles
that follow the display, the stats overlay, hardware decoding on Mac and
Windows viewers, HDR10 and ten-bit colour, gamepads, surround sound and the
microphone. Those are listed under
[5.2.0](https://github.com/MrBeldum/latch/blob/main/CHANGELOG.md#520-2026-11-04);
what follows is new since then.

A Windows PC still on 5.1.0 or earlier takes this update the usual way.
From 5.3.0 on, a Windows host checks each update against the file GitHub
publishes for the release instead of trusting the machine that sent it.

### Connection and picture

- A stream that loses its connection keeps trying for five minutes
  instead of three attempts: after 2, 5 and 10 seconds, then every 20 to 30,
  and at once when the machine shows as online again or this one wakes.
  **Reconnect now** and **Stop** stay on screen. A refusal, another viewer
  taking over, or the host ending the stream stops the retries.
- A Linux host sends the size the viewer asked for. A desktop that cannot
  change size (a headless server's) is scaled into the stream, with black
  bars when the shapes differ, and the pointer and clicks land where they
  should. Before, the viewer got the desktop's own size whatever it asked
  for.
- **Auto** keeps ten-bit colour and HDR: when both machines can do HEVC
  Main10 it is chosen ahead of eight-bit AV1. A codec picked by hand is
  left alone.
- When the first encoder will not open and the host falls back to another
  codec, the size, frame rate and bitrate are fitted again for that codec
  instead of carried over.
- Under network pressure the host paces video in batches instead of one
  packet per timer sleep, re-reading the rate as it goes; holds back
  capture while an encoded frame is already waiting behind the one
  being sent, instead of queueing frames that go stale; counts bandwidth probes against the wire budget and stops
  them under pressure; and reports an encoded frame too large for the
  protocol (19 MB) instead of dropping it silently.
- A stream that keeps moving but uses less than half the bitrate it asked
  for no longer falls to a few frames a second. When the host had no
  measurement of the path it paced such a stream at a twentieth of the
  budget, whatever was already getting through. The pace is now never under
  twice what the viewer is receiving, and a measurement that arrives later
  replaces the guess
  ([record](https://github.com/MrBeldum/latch/blob/main/docs/measurements/2026-11-09-paced-batches/README.md)).

### Viewer

- Windows viewer: a hardware decoder that stops answering no longer freezes
  the stream. Every wait on Media Foundation has a deadline; a stalled
  decoder is abandoned and reopened at the next keyframe.
- A decoder that fails is avoided for that host and codec for a while (five
  minutes if it would not open, fifteen seconds if it failed mid-stream)
  instead of for every host until Latch restarts; **Apply and reconnect**
  tries it again at once.
- The viewer drops a decode backlog by its age (three frame intervals)
  instead of a fixed 50 ms, and says so when this machine decodes fewer
  frames a second than the stream sends. The queue itself stays eight
  frames deep, as before, so the burst that arrives after a network stall
  is decoded and not thrown away.
- The stats overlay shows the decoder's 95th-percentile time against the
  frame budget, and labels what it counts (pictures handed to the window,
  and a modelled delay) for what they are.

### Security

- The service on a machine takes control requests from that machine only
  with a private per-user token, so another account signed in there can
  read its status and nothing else.
- A tagged host on an organisation's tailnet answers only the logins
  listed in `allowed_logins` in `host.toml`; an email domain is not proof
  of membership. Tagged and shared-in peers are refused.
- The clipboard is shared only with the machine that is streaming, or was
  in the last five seconds, and has a switch on the Sharing tab.
- Controlling administrator windows on a Windows host is now a choice:
  new installs leave the helper off, and the Sharing tab explains what
  turning it on allows. A PC that already had it keeps it. The helper
  answers only the installed Latch.

### Updates and releases

- Windows updates itself: with the window open it checks every six hours
  (and from Settings) and installs a verified release when no stream is
  running. Linux shows the new version and where to get it.
- Windows hosts check every pushed update against the SHA-256 GitHub
  publishes for that release's `latch-host.exe`, not against the hash the
  sender supplies. A release without that file, or a PC that cannot reach
  GitHub, refuses the update; install such a release on the PC by hand once.
- Releases carry the bare Windows executable and a `SHA256SUMS` for every
  file, with build provenance attestations. Workflow actions are pinned to
  commits, jobs have only the permissions they use, and a release runs the
  same tests as CI.

## 5.2.0 (2026-11-04)

Tagged, but never published as a release; first shipped in 5.3.0.

Request ceilings are 16384 pixels a side, 500 fps and 1 Gbps
(`crates/proto/src/control.rs`), above what current hardware delivers.
A session is fitted to what both machines' encoders, decoders and displays
report; network capacity and software budgets also affect achieved rates.

- **Quality profiles that follow the display.** Balanced (the default: this
  display's size at its own refresh rate), Competitive (1080p at the
  display's rate, up to 360 fps), Cinematic (up to 4K and 120 fps at half
  again the bitrate) and Custom (30–500 fps, 2–1000 Mbps, up to 8K). 5.1's
  Smooth, Balanced and Sharp become Competitive, Balanced and Cinematic.
- **A stats overlay**: **Stats**, or the host key with S (or F6), lays
  frame rate, bitrate, round trip, loss and an estimated latency breakdown
  over the picture's corner.
- **Windows host**: hardware HEVC by default (on AMD through AMF directly),
  and setup adds 90–360 Hz modes to the virtual display.
- **Mac host**: VideoToolbox keeps up with fast streams (synthetic 1080p
  HEVC on an M3 Pro, 2026-11-03 sample: 240 fps, was 110;
  not a real-desktop performance promise).
- **Linux host**: only what changed on screen is read, converted and
  encoded. NVENC and VA-API hardware encoding is in place but has not yet
  run on a GPU.
- **Hardware decoding on Mac and Windows viewers** for AV1, HEVC (Main and
  Main10) and H.264 High, each probed before it is offered. A codec whose
  decoder fails gives way to the next, down to H.264 Baseline, in a second
  or two. Linux viewers still decode H.264 in software.
- **HDR10 and ten-bit colour** for HEVC streams from a Mac or Windows host
  to a Mac or Windows viewer, used when both ends and the display can; there
  is no setting. HDR brightness and colour on a physical panel are not yet
  verified on either platform (offscreen and readback tests only). HEVC on
  a Windows viewer needs Microsoft's HEVC Video Extension.
- **Gamepads**, with rumble. A Windows host makes Xbox 360 and DualShock 4
  pads through ViGEmBus (setup installs it), a Linux host Xbox 360 pads
  through `/dev/uinput`; a Mac host takes none.
- **Sound**: 5.1 and 7.1, a jitter buffer sized to the path instead of a
  fixed 40 ms, and **Send my microphone** (off by default; a Linux host
  needs nothing, a Windows host VB-CABLE and a Mac host BlackHole, and
  neither of those has been tried yet).
- **A lost frame costs a small recovery frame, not a keyframe**, on the
  software H.264 encoder and AMD's AMF HEVC. VideoToolbox (`LATCH_MAC_LTR=1`)
  and Media Foundation H.264 (`LATCH_MF_LTR=1`, not yet run on hardware)
  are opt-in; the other encoders still send a keyframe.
- **New congestion control, FEC first**: parity is spent before bitrate,
  loss without a queue is tested before it is taken for a policer, steady
  caps hold steady, and an idle stream keeps its budget, measured by short
  probe trains, so motion resumes at full rate.
- **Fixes**: Windows viewers connect over routed paths, debug builds no
  longer panic on a Mac, ten-bit streams no longer flicker on a Mac, game
  cameras turn on Windows hosts again, and more below.

Older hosts and viewers keep working with 5.2: everything new is
negotiated within protocol 1.

### Limits and quality profiles

- No Latch-imposed ceilings on a stream. The viewer allowed 30–240 fps and
  2–150 Mbps and the host clamped every request to 240 fps, 500 Mbps and
  8192 pixels; the software H.264 encoder refused anything over 240 fps.
  Requests now run to 500 fps, 1 Gbps and 16384 pixels a side, and the host
  meets them with what its encoder takes: each codec's top level, lowered
  where the hardware has a smaller limit (VideoToolbox is tried at a ladder
  of sizes: an M3 Pro takes H.264 to 4096 × 2160 and HEVC to 8192 × 4320).
  Hosts report these limits in `/v1/status` (`streamer.codecs`), and a
  viewer fits what it asks for to them, both counting a picture in coded
  16-pixel blocks (3840 × 2400 on an M3 Pro's H.264 now fits to a size it
  encodes in hardware, not to one it hands to software). A Linux host's
  software frame rate is measured on its own CPU when the host starts,
  instead of guessed from its core count (an M3 Pro: 67 fps at 1080p);
  until then it reports and holds sessions to 30 fps at 1080p, and the
  host itself holds every request to what it measured, so a viewer that
  connects at once, or does not fit its request, cannot ask a slow CPU
  for 4K at 120. Measured on the test pattern: 1280 × 720 asked
  at 300 fps streams at 283 (was held at 240); 640 × 360 at 480 streams at
  474 (was 240).
- Quality profiles modelled on GeForce NOW's, which follow the display:
  **Balanced** (the default: this screen's size at its own refresh rate,
  so 120 fps on ProMotion and up to 500 on a fast monitor), **Competitive**
  (1080p at the display's rate, up to 360), **Cinematic** (up to 4K and 120
  fps at half again the bitrate) and **Custom** (30–500 fps, 2–1000 Mbps,
  5K and 8K sizes). A profile's bitrate is a ceiling the host comes down
  from: 40 Mbps at 1080p60, growing as pixels to the ¾ and frame rate to
  the ½, never under 5.1's 50 (Cinematic 100). That is 50 Mbps at 1080p60,
  87 at 1440p120, 113 at 4K60 and 160 at 4K120, one to two times
  GeForce NOW's (25–35, 45–50, 75–100), for encoders tuned for latency
  rather than size, H.264 where it would use AV1, and LAN or tailnet
  paths.
  AV1 is a codec choice (`"av1"` on the wire) for when both ends have it.
  5.1's Smooth, Balanced and Sharp move to Competitive, Balanced and
  Cinematic once.
- A stats overlay, as in GeForce NOW: **Stats**, or the host key with S
  (or F6), lays resolution, codec, frames received / decoded / drawn,
  bitrate against its target, round trip, jitter, loss before and after
  FEC, dropped frames, decode and present times and an estimated latency
  breakdown over the picture's corner, without taking the mouse. The full
  Stream performance panel moved to More.

### Hosts

- Windows hardware HEVC is enabled by default. AMD HEVC can use the driver’s
  AMF runtime directly, with Media Foundation fallback; hardware AV1 MFTs
  are negotiated only after a keyframe probe. Windows honors requested
  frame rates and bitrates beyond the former 240 fps/500 Mbps limits.
- A Mac host keeps up with fast streams. VideoToolbox no longer uses its
  low-latency rate control, which doubled each frame's encode time,
  dropped frames and sent a fifth of the asked-for bitrate; and a frame
  is handed to the encoder without waiting for the one before, so the
  media engine overlaps them. Synthetic 1080p HEVC on an M3 Pro: 240 fps
  where 110 was the ceiling, about 5 ms a frame instead of 9.4; the
  14" MacBook Pro's own 3024×1964 at 120 fps where 31–43 came out.
  ScreenCaptureKit takes every refresh of a display as fast as the
  stream (ProMotion included) instead of a gap of exactly one frame that
  timing jitter could halve, keeps more surfaces so two frames in the
  encoder never starve it, and `LATCH_MAC_DISPLAY` picks a display other
  than the main one. HEVC Main10 from P010 surfaces is in place for HDR.
- Mac host keyframe requests discard queued pictures until the requested
  IDR, coalesce retries, and clear on output. A bitrate change applies from
  the next picture on, without an IDR.
  HEVC uses its quality path through the pixel rate of 1080p120, recovering
  the quality lost to the speed hint; faster streams retain the fast path.
- Linux host: only what changed on screen is read, converted and encoded.
  X Damage rectangles are kept apart instead of merged into one box, only
  those are read from the X server and converted to YUV (split across
  cores), and the encoder skips the rest without comparing it.
  Measurements: `docs/measurements/2026-11-03-linux-host/`.
- Linux host: NVENC and VA-API hardware encoding (H.264, HEVC, and AV1 on
  NVENC), loaded at run time and probed when the host starts, with
  `latch-codec` as the fallback; `LATCH_LINUX_ENCODER` chooses. Each
  encoder's limits come from its driver and are reported in
  `streamer.codecs`; VA-API uses, for each codec, the first render node
  that encodes it. Only failures that last give a codec up for the
  process (a session limit or a size it does not take fail one open);
  HEVC is not offered at sizes VA-API cannot code (1366 × 768), and a
  resize to one ends the session for the viewer to reconnect with H.264.
  Not yet run on a GPU.
- The software H.264 encoder writes its reconstruction in place, searches
  for scrolls only when enough of a band changed, and runs its analysis on
  the slice workers. Its output changes only where little of a band
  changed: under 1/64 of its samples (was 1/256) the band is not searched
  for a scroll, and under 1/16 not for a sideways one, which is most of
  why a 1440p sweep went from 3.7 to 0.5 Mb/s. Colour conversion keeps
  its threads instead of starting them each frame (a whole 1080p frame:
  1.35 to 1.06 ms on four Neoverse N1 cores).

### Windows setup

- Virtual display setup adds missing high-refresh gaming modes and 8K
  sizes, preserves existing XML, and checks monitor arrival after restart.
  Hardware timing and driver mode-count limitations are documented in
  `docs/measurements/2026-11-03/windows-host/`.
- Avoid duplicate 8K virtual-display entries that pushed an existing
  84-mode list to 102 and prevented monitor creation. A rejected update now
  restores settings, removes an unused relocation, warns that virtual
  display modes are unchanged, and completes the remaining steps.

### Viewers

- Negotiate hardware-probed AV1, HEVC and H.264 High on the viewer; retain
  Baseline's ten-access-unit software fallback and protocol-1 compatibility.
- Decode AV1 through VideoToolbox on supported Macs, with selectable P010
  Main10 output and IOSurface-to-Metal rendering.
- Enumerate Windows Media Foundation decoders with D3D11/DXVA and accept
  NV12/P010 output; import shared NV12 textures into D3D12/wgpu with
  fenced GPU copies and CPU-readback fallback. A codec whose decoder or
  codec extension is missing (HEVC needs Microsoft's HEVC Video Extension)
  is left out of negotiation.
- Retain native surfaces until GPU work completes; add a native present
  measurement example and decode-to-render timestamps.
- A viewer whose AV1, HEVC or H.264 High decoder fails (no picture for ten
  frames, or three errors without one) asks the PC again without that
  codec, down to Baseline, and says why, instead of asking for keyframes
  forever: a picture returns within a second or two.
- A Media Foundation decoder without transform attributes runs without the
  low-latency hint instead of failing; a Windows renderer that cannot open
  a shared picture stops drawing the last one.
- Mac viewer: bound every VideoToolbox decode call (1 s); a stalled session is
  replaced and a keyframe requested instead of freezing the picture for good.
  A codec may abandon three sessions per 10 minutes; past that only that
  codec stops decoding until the window passes, and the stream renegotiates
  without it.
- One pointer while the mouse is captured. The Mac's arrow was hidden only
  by egui's cursor, which macOS applies when the pointer moves over the
  window; a captured pointer is held still, so the Mac's arrow could stay
  in the picture beside the PC's (seen streaming the Windows PC). AppKit
  now hides it for as long as the mouse is captured, and a pointer that
  was off the window when the stream took it is moved onto the picture
  first, so its clicks no longer reach another app.

### HDR and ten-bit colour

- Negotiate ten-bit SDR and HDR10 colour automatically from viewer
  capabilities (absent wire fields default off for compatibility), display peak luminance,
  and mastering/content-light metadata within protocol 1. Legacy peers stay
  SDR8. Ten-bit and HDR apply to HEVC streams from Mac and Windows hosts;
  a viewer offers ten-bit when its GPU samples 16-bit textures and HDR when
  its display reports a peak luminance.
- Preserve scRGB on Advanced Color Windows desktops; GPU conversion to
  RGB10/P010 feeds AMF or MF Main10 with explicit colour tags and HDR SEI.
- Configure canonical HDR capture and PQ-tagged Main10 on Mac hosts, and add
  colour-math, hardware roundtrip, native EDR and banding measurements.
- Preserve P010 in viewers. Mac uses a float EDR Metal layer; Windows uses
  a ten-bit SDR/HDR10 swapchain, with SDR tone mapping when HDR is
  unavailable. Both are tested offscreen and by readback; brightness and
  colour on a physical EDR or HDR10 panel are not yet verified.
- Decoders get the negotiated colour: a ten-bit stream decodes to P010 on
  VideoToolbox and Media Foundation (a hardware MFT starts on NV12 until the
  sequence header), and a decoder giving another depth renegotiates the codec.
- Controls, stats, settings, toasts and the hint no longer switch HDR video to
  an SDR tone map: the Mac EDR layer sits under egui's (which turns
  translucent over the picture), and Windows cuts its HDR10 window around
  them. Both native renderers sample chroma at its signalled siting (left,
  carried in the colour description) instead of centred.
- An HDR desktop streamed to an SDR viewer keeps 203–1000-nit highlights
  apart and in hue (gamut map plus a highlight shoulder) instead of clipping
  each channel at SDR white. The Windows HDR10 presenter now draws (its
  triangle was culled).
- Mac viewer: no flicker on ten-bit streams. The EDR layer found its window
  through `NSApplication.mainWindow`, nil whenever focus or a space changed,
  so frames alternated between the EDR layer and egui's surface. It now
  uses the NSView of egui's own surface, is used only for HDR (PQ) streams
  (ten-bit SDR draws through the wgpu P010 shader), and the presenter is
  chosen per stream and display, never per frame, on Windows' HDR10 window
  too. A display that cannot be read for a moment (a space changing, an
  occluded window) is no change, and a new one switches the presenter only
  after 300 ms and at most once a second. Debug builds no longer panic when
  the EDR layer is created (an untyped colour space in `setColorspace:`).
  `LATCH_TEST_SERVE=ip:port` points the window at a test `serve`.

### Loss recovery

- A lost frame costs a small recovery frame instead of a keyframe, as on
  GeForce NOW. Viewer and host negotiate `reference_invalidation`; after a
  loss the viewer asks for a frame that predicts from the last one it
  decoded (new datagrams 14 and 15; 13 stays reserved for microphone audio), falling back to a keyframe when the
  host cannot. Recovery identities include the pipeline generation, so a
  queued frame from before a capture reopen cannot alias a new reference.
  The software H.264 encoder rolls back to that picture
  (bit-exact) and AMD's AMF HEVC encoder uses long-term references; VA-API
  and NVENC still send an IDR, and VideoToolbox and Media Foundation do
  unless opted in (below). Linux host
  → Mac at 1–3% induced burst loss: 34–51 IDRs a minute become 2–3 (the
  startup ones), resume p50 113 → 41 ms, freeze p95 256–452 → 97–120 ms;
  recovery frames are 3.3 kB where an IDR was 10–20 kB. Older viewers and
  hosts keep `KeyframeRequest`.
- Add VideoToolbox LTR recovery behind runtime support (`LATCH_MAC_LTR=1`
  opts into the supporting low-latency mode), with exact VT/FFmpeg loss tests.
- VideoToolbox recovery acknowledges only pictures the viewer decoded, and an
  H.264 loss of pictures with long-term marks takes an IDR (the refresh made
  the viewer's references overflow, which froze Apple's decoder).
- Opted-in VideoToolbox sessions reopen in the ordinary mode when they miss
  their frame rate or their low-latency encode fails; LTR stays off for Main10, Baseline and
  HDR.
- Mac host: every session (not only opted-in ones) is replaced by an
  ordinary hardware session when it holds frames for 500 ms.
- Media Foundation H.264 LTR recovery on Windows hosts, opt-in with
  `LATCH_MF_LTR=1` until it has run on hardware, and only after an
  encoder-open decode self-test passes; failed probes reopen with IDR
  recovery. AMF HEVC LTR is unchanged.
- Media Foundation LTR: periodic-content self-test with three losses, slots
  covering ⅔ s, IDR when a slot's first picture is lost, a buffering MFT is
  demoted instead of ending the pipeline, and the first picture after the
  probe is an IDR (unverified on Windows hardware).

### Transport and congestion control

- Protect keyframes and reference-recovery frames with at least 30% parity
  and four parity packets per block; adapt other frames to raw loss and
  observed erasure runs, reserving their rounded wire cost before encoding.
- Test moderate queue-free loss against a reversible 20% reduction of the rate
  actually sent before treating it as a policer, and remember the random-loss
  floor a confirmed test measured. Keep queue-gradient and severe-collapse cuts,
  also for an encoder that underfills its budget (sustained >10% loss with a
  delivery deficit), and cut on one damaged legacy one-second window.
- Keep the budget and the encoder's target through idle, so motion resumes
  at full rate at once. While idle, send short probe trains (new datagram
  kind 16, only to viewers that set `probe_trains`); the viewer times their
  packet pairs and reports `probe_kbps`. Estimates reject jitter, missing
  positions and reordering, and deduplicate packets. Two confident slow
  trains need independent queue or delivery evidence to lower the target;
  unknown capacity only limits resume pacing. Probe padding is outside the
  wire budget and is skipped below an 8 Mbps retained budget. Report the
  budget and application-limited state.
- An underfilled stream cut by someone else's standing queue (or starved
  pings) regains its earlier budget once the delay has been gone for a second, and an idle or
  floor-bound sparse stream regrows by time after any cut, up to what probe
  trains measured; waiting in the pacer is not sender pressure while pacing.
- The queue-free loss rate test needs 4 Mbps of traffic, compares mean loss
  before and during the test, and confirms only if the reduced budget (not
  the content) lowered the load: sparse desktop streams under bursty loss no
  longer confirm phantom policers at the floor. A pending keyframe never takes the
  encoder target under half the ordinary one.
- One parity policy and one parity layout for the server, the wire
  reservation (now including the keyframe/recovery floor) and the transport
  simulations. The pacer's burst is two datagrams or 1 ms of rate.
- Batch Linux video sends/receives and macOS receives without waiting to fill
  batches; reuse packetizer storage and hand complete frames to decode inline.
- Faster delay-gradient bitrate feedback and recovery, persistent FEC protection
  after radio bursts, and RTT-gated recovery IDRs. Protocol 1 stays compatible.
- Cut for policers: uncorrected loss or lost frames cut at any raw loss, then
  the climb holds just under the policed rate; 5–15 ms Wi-Fi ping
  jitter no longer trips the queue threshold; a capacity collapse cuts on its
  first report (100→20 Mbps at 10 ms RTT: 160→60 ms).
- Hold steady caps: keep the last sustainable rate and probe above it in
  bounded, RTT-aware steps instead of doubling to the ceiling after every
  drain. Budget spread on a fixed 20/50/100 Mbps cap is 0.7/1.2/2.5 Mbps
  (5.1: 1.6/3.5/7.1); 150–250 ms RTT paths no longer fill the queue.
- Recovery counts the real time between reports, so 5.1's 250 ms and older
  one-second viewers recover as fast as 50 ms ones; reports after more than
  2 s of silence grant no growth.
- A permanent lossless RTT increase (route change) is rebased instead of
  pinning the budget at its floor.
- The wire floor is 1 Mbps rather than a tenth of the requested rate, so a
  100 Mbps request adapts to a 2–5 Mbps link.
- Older viewers without repaired-loss reporting no longer lose their bitrate
  to FEC-repaired radio loss.
- A recovery keyframe lost in a burst no longer freezes the picture for
  400–550 ms: the host held every repeat of a keyframe request for 250 ms,
  so the viewer's retries were ignored. It now answers a repeat once its
  keyframe has been out for a round trip, the viewer asks again as soon as
  another frame is lost, and retries every 50 ms (or the RTT) instead of
  100 ms. Through 3 % loss with bursts the longest freeze is
  about 230 ms (simulated, 24 minutes of stream; 5.1 rules: 400 ms).
- A host that ends a stream half-closes and keeps reading briefly, and the
  viewer closes its connection as soon as it has read the end: with 50 ms
  reports in flight, a takeover could otherwise reset the connection before
  the old viewer learned why it ended.
- Windows viewers rearm Mio readiness after a batched receive, so packets
  after an idle gap wake the receive loop instead of waiting for its 20 ms timer.
- Add codec-free transport/FEC measurements and deterministic capacity-step,
  240 fps, random/burst loss, long-RTT and jitter scenarios, and 1/3/5%
  random-loss/burst matrices at 20/50/100 Mbps, mixed-loss, short-FIFO and
  capacity-drop-during-idle scenarios, parity overhead, IDRs/min and
  idle-to-motion timing.

### Gamepads

- Gamepads. Pads connected to the viewer (Xbox, DualSense, DualShock 4,
  Switch Pro and others, on a Mac, Windows or Linux) reach the host's games
  as virtual pads, and the game's rumble comes back to them. A Windows PC
  makes Xbox 360 and DualShock 4 pads through the ViGEmBus driver, which
  setup now installs (checksum-pinned, never restarting Windows) and
  uninstall removes only if setup installed it; a Linux host makes Xbox 360
  pads through `/dev/uinput` (see the Linux notes for the permission it
  needs); a Mac host takes none. Each pad's whole state is sent when it
  changes and again until the host has it, so a lost packet never leaves a
  button held; on the PC a state reaches XInput well under a millisecond
  after the viewer sends it. The stream toolbar shows the connected pads.
  Hosts and viewers from before this negotiate no gamepads and work as
  before.

### Sound

- The viewer no longer holds a fixed 40 ms of sound. The host sends each
  5 ms of sound as soon as it is captured, and the viewer's buffer holds
  what the measured jitter of the path needs (11–15 ms on a quiet LAN in
  simulation, about 27 ms where 5.1.0 held 45), widens after an underrun
  and narrows again slowly, and asks the output device for a 2.5 ms
  buffer where it allows one. The 30-minute ±300 ppm clock-drift
  simulation still plays with no gaps and no cuts. Measurements:
  `docs/measurements/2026-11-03-audio/`.
- 5.1 and 7.1 sound. A viewer whose speakers have more than two channels
  asks for them, and the PC sends its own layout up to that, still
  lossless (`lpcm-rice` version 2; stereo is unchanged, so older viewers
  and hosts are unaffected). Any layout plays on any device: 5.1 is mixed
  down for headphones, stereo goes to the front pair of a 5.1 set. Each
  channel plays on the speaker of its own position, read from the
  device's layout (CoreAudio's 7.1 puts the sides before the backs, ALSA's
  5.1 puts centre and LFE last), so back sound no longer comes out of the
  sides and the centre no longer out of a rear speaker.
- **Send my microphone** (off by default): the viewer's microphone plays
  on the PC as a microphone. A Linux host makes a "Latch Microphone"
  input for the session; Windows needs VB-CABLE and a Mac host BlackHole
  (or `LATCH_MIC_DEVICE`), since sound becomes a microphone there only
  through a driver. macOS asks for the microphone the first time. The
  Windows and Mac host paths have not yet been tried with those drivers.
- Windows viewers play sound through their own `IAudioClient3` stream at
  the smallest engine period the driver offers (2.67–3 ms on most onboard
  and HDMI audio) with two periods written ahead, instead of cpal's
  stream at the default 10 ms with a larger ring; cpal remains the
  fallback. On the test PC, whose only output (Steam Streaming Speakers)
  offers only 10 ms, the host's click reached the speaker 66 ms after
  it was made instead of 84 (median of three runs each), with the jitter
  buffer steady at 16–17 ms. `docs/measurements/2026-11-03-audio/`.
- Audio latency can be measured: `LATCH_TEST_AUDIO=clicks` on a test host
  and `LATCH_AUDIO_PROBE=1` on `view` report `audio_click_ms`, the time
  from the host's click to the viewer's speaker.

### Fixes

- Windows viewers connect over routed paths. On Windows `getpeername` can
  succeed while a non-blocking connect is still in flight, so a Windows
  viewer's first write failed with `WSAENOTCONN` (10057) on every routed
  path (loopback connects at once and hid it). The upgrade now waits for
  the socket to become writable, then reads `SO_ERROR`.
- Mac host: debug builds no longer panic as soon as real capture starts;
  ScreenCaptureKit's background colour is passed as a typed `CGColorRef`.
- Windows host: plain relative mouse moves again, as Sunshine sends them,
  so game cameras turn (Genshin Impact and Honkai: Star Rail drop moves
  flagged `MOUSE_MOVE_NOCOALESCE`). Keys go by fixed US scancodes, not
  through the PC's layout, which moved game bindings on AZERTY and the
  like. A display snapshot that no longer restores (an adapter went away
  mid-stream) is dropped instead of refusing every later session with
  "display topology already prepared".
- Input: an event the host can never inject no longer holds every later
  move, key-up and release behind it for the rest of the session; it is
  retried for two seconds, then dropped.
- Viewer: each session starts with the host's pointer off, as the host
  does (a captured reconnect to a host that streams cursor shapes showed
  no pointer at all), and keys typed after an IME commit in the same frame
  reach the PC.
- Host: an "audio is back" notice raised just before a session ends is
  sent before the end instead of dropped.
- No wait at a session's end can hang it: the host leaves a media thread
  stuck in a capture or encoder call behind after 5 s (the session still
  ends and lets go of the screen), and a second viewer gives up after 30 s,
  rather than waiting for ever, on one that is still starting a stream. The
  viewer's control writes time out after 2 s and its receive thread is
  waited for at most 2 s.

### Tests and CI

- CI: the loopback tests' sessions take turns (test mode sends input to the
  newest test pattern, so the gamepad test's session took the key presses
  of the picture test, which then waited for ever on a square that never
  flipped: hours-long hangs on the macOS runner). A test still running after
  60 s prints every thread's stack and fails the run, and every CI job has
  a time limit.
- `view` gains `--moves N` and `--dump PREFIX`, which send relative moves
  and save the picture either side of them, to check a game's camera from
  another machine.

## 5.1.0 (2026-10-31)

Faster, steadier streams: from a Linux host to a Mac at 1080p60, 60 fps
where 5.0.1 managed 42, and a key press reaches the picture in about 30 ms
instead of 37 (p95 39 ms instead of 47–52). Measurements:
`docs/measurements/2026-10-31/`.

- Frames are taken on a fixed grid: 5.0.1 waited a whole frame interval
  after each encode, so a 60 fps stream ran at 42–50.
- The viewer hands a completed frame to the decoder before waiting for more
  datagrams; frames no longer arrive a frame late and in pairs.
- The bitrate follows the path: it backs off from what was actually sent
  when the viewer reports loss or a standing queue, and climbs back once the
  path is clean. Parity grows with the round trip. Frames are paced only
  while the path shows loss or queueing; on a clean path they leave at once.
- A frame's data goes out before its parity is computed.
- Media threads run at the OS's interactive priority.
- The software H.264 encoder uses NEON for colour conversion, motion search,
  reconstruction and deblocking, and keeps every frame within its time budget
  by trading search effort rather than frames: full-motion 1080p on a 4-core
  ARM host went from 39 to 60 fps.
- Reed–Solomon parity uses SSSE3/AVX2 on x86 (6× faster).
- Mac viewer: VideoToolbox's picture goes to the GPU without a CPU copy.
- In free mouse mode the viewer draws the host's pointer itself, so it moves
  without network delay (Linux hosts; Windows and macOS hosts keep drawing it).
- Windows host: reuses its GPU textures, keeps keyframes near a frame and a
  half of bits, and can encode HEVC with `LATCH_WINDOWS_HEVC=1` (off by
  default until tested on more GPUs).
- macOS host: VideoToolbox real-time settings; no frame held in the encoder.
- Size UDP buffers explicitly, and adapt the bitrate within the requested
  ceiling using loss, round trip and sender queue age.
- Recover a completely lost startup keyframe, batch readiness-driven receives,
  reuse video shard buffers, and bound decode backlog by time.
- Add compatible 250 ms feedback and transport telemetry; correct recovered
  audio timestamps and guarantee Rice packets fit the existing wire format.
- Windows: a viewer's mouse and keyboard reach windows that run as
  administrator (installers, Task Manager, game launchers). Windows drops
  an unelevated program's input while such a window is in front, so the
  pointer froze. Setup now registers a `LatchInput` task that runs a copy of
  Latch from `%ProgramFiles%\Latch\Input`, elevated, for streams to inject
  through; run setup again after updating. Without it, the log names the
  window that ignores input.
- Display Tailscale peers by machine name (the first label of MagicDNS)
  rather than OS hostname, so iOS/iPadOS clients no longer display as
  "localhost".

## 5.0.1 (2026-10-29)

- Remove unrelated maker branding and retired-domain links from the app and
  documentation. Latch stands on its own.
- Use `io.github.MrBeldum.Latch` for macOS application, login-item and data
  identifiers. Existing settings and identities migrate on first launch;
  installers retire the previous login item.

## 5.0.0 (2026-10-29)

- **Pure-Rust streaming engine.** Latch 5 replaces Sunshine (C++),
  moonlight-common-c (C), OpenH264 (C++), and libopus (C) with a custom,
  in-process streaming engine compiled directly into `latch-host`
  (`latch-engine`, `latch-proto`, `latch-codec`, and `latch-stream`).
  No C/C++ or assembler library build dependencies (`cmake`, `nasm`)
  are required; Rust still needs a platform linker and SDK.
- **Latch stream protocol 1.** Streaming runs over UDP with Reed-Solomon
  forward error correction and loss-triggered keyframe requests. Audio is
  coded losslessly at 48 kHz stereo with `lpcm-rice`. Video uses hardware
  encoders where available (VideoToolbox on macOS, Media Foundation on
  Windows) or the built-in `latch-codec` H.264 Constrained Baseline encoder.
- **Control server and session handover.** Control server runs on TCP
  47850 and binds UDP on the same port at startup. Streaming sessions
  upgrade via `POST /v1/stream` with `Upgrade: latch-stream/1`.
  Status reports (`/v1/status`) reflect the in-process streamer state,
  active viewers, and display capture dimensions.
- **No pairing PINs.** Authentication is enforced directly through Tailscale
  identity over WireGuard; pairing dialogs and certificates are retired.
- **Display sizing and prep commands.** Desktops follow the viewer's screen
  size per session via `prep_do` / `prep_undo` commands in `host.toml`
  (invoked with `LATCH_CLIENT_WIDTH`, `HEIGHT`, and `FPS`), or via
  the engine's display resize logic. On Linux, existing Sunshine
  `global_prep_cmd` settings are automatically migrated on first run.
- **Automated legacy retirement.** Windows and Linux setup scripts
  clean up legacy Latch 4 and BroLink engine services, scheduled tasks,
  firewall rules, and engine folders.

- **Updates after a stream.** A Windows PC took any Desktop left running
  after a viewer had gone for a live stream and turned down every pushed
  update, so the Mac sent the whole exe again every three minutes. The host
  now defers an update only while a viewer is connected (a viewer that
  vanished, as with a Mac that slept, counts as gone), reports that in its
  status so the Mac waits instead of uploading, and a host from before this
  that still says no is asked less and less often (up to once an hour).
- **Docker nodes and identity.** Under userspace Tailscale every tailnet
  machine reached the control API from 127.0.0.1 and was trusted as the
  local panel. Loopback connections are now checked with `tailscale whois`
  of their port, and the node kit runs Tailscale with kernel networking.
- **Power.** Sleep is offered only for Windows PCs and refused by hosts
  nothing can wake (a Linux VM such as a VPS desktop, a Mac, a container),
  every power action asks first and follows the owner's setting, the
  stream ends only once the machine has agreed, and actions go to the
  machine picked even when two share a name. A Mac's failed Restart or Shut
  down is reported, and a Developer ID build carries the Apple Events
  entitlement it needs.
- **Stream input in order.** Keys, clicks and pastes reach the PC in the
  order they were made: a quickly released Shift or ⌘ no longer drops off a
  keystroke, a click lands where it was made, and keys typed right after ⌘V
  wait for the paste. Horizontal scrolling goes the right way. ⌘Q, ⌘H and
  ⌘+/⌘−/⌘0 reach the PC while the stream has the keys. The host key no longer
  leaves keys stuck or sends a stray Alt, clicking the picture while
  connecting no longer locks the mouse, and Tab reaches the PC in Free mode
  with a panel open. A Mac at the other end gets ⌘ as Command.
- **Clipboard.** ⌘V works when the Mac's clipboard holds an image or
  nothing, and after copying a file or an image on the PC it pastes that
  there instead of the Mac's older text. A paste over 32 KB says it was cut
  and no longer overwrites the Mac's clipboard with the cut copy; text heavy
  in quotes or newlines no longer fails to cross. On Linux the clipboard
  works again after the X server restarts.
- **Settings survive a bad value.** One setting a build cannot read (720p
  read by an older build, say) no longer wipes client.toml with its saved
  settings and wake addresses: only that value falls back. The service
  keeps its last good host.toml when a hand edit has a typo.
- **Machine list.** A machine that is away can be forgotten from its menu,
  and one that left the tailnet over a month ago is forgotten by itself.
  Machines are probed all at once, idle ones no longer flash "Relayed via",
  Mullvad exit nodes are left out, the nearest relay names the right city,
  and a LAN address (saved by older versions too) is never used as a PC's
  public wake address. A Mac with Share this Mac off no longer reads as "the
  background service is stopped".
- **Background service.** On a Mac it runs under launchd, is restarted
  there after an update (never two copies), and its login item is turned
  back on with sharing; the Sharing page says when the macOS firewall or a
  disabled login item blocks it. A window no longer restarts a service that
  exits on purpose every four seconds, an older window no longer relaunches
  itself forever, and a self-update that never serves is rolled back to the
  previous version, kept until the new one has proven itself. Panics are
  written to the log. `accept_updates = false` in host.toml refuses pushed
  updates; pushes are logged with their sender and SHA-256. The wake
  listener and "keeping awake" claims are Windows-only (a shared Mac is now
  really kept awake while plugged in).
- **Light appearance.** Latch no longer quits at launch on a Mac or PC set
  to Light. Screen readers hear dropdown names and values and can adjust
  the Bitrate slider, Escape that closes a menu stays in Latch, a menu can
  no longer stay stuck open, and Korean and other CJK text is drawn.
- **Releases** include the Linux host for arm64 and x64
  (`latch-host-linux-*.tar.gz` with SHA-256 files), are refused when the
  tag does not match the version, and build with locked dependencies. The
  relay kit pulls the current Tailscale image on every run, `.env` files
  never enter image builds, and logging out of a native Linux desktop
  starts a fresh session.
- **Resolutions below 1080p: 900p, 720p and 540p** (1600 × 900, 1280 × 720,
  960 × 540), for a machine that encodes in software or a slow network.
  A smaller stream can scale down a fixed-size desktop.
- Captured mouse movement over a desktop of fixed size that the stream
  shrinks (a 1080p VPS desktop streamed at 720p) is scaled to the
  desktop's pixels, so it keeps the Mac's speed.
- `connect_real` (an ignored test in `crates/client/src/session.rs`)
  connects to a machine through the window's own path at a list of sizes,
  with optional pointer probes, typing and frame-rate sampling.
- **Clipboard with a Linux desktop.** ⌘C, ⌘X and ⌘V reach a Linux machine
  as Ctrl+Insert, Shift+Delete and Shift+Insert, the shortcuts GTK, Qt,
  Firefox, Chromium and the terminals all honour. They were Ctrl+C and
  Ctrl+V, which in a terminal interrupt the running program and type a
  literal instead of copying and pasting. Held modifiers are let go for
  the chord, so ⌘ held as Ctrl does not turn a paste into Ctrl+Shift+Insert.
  Latch Host on Linux puts pasted text in the selection as well as the
  clipboard, since xterm and the VTE terminals paste the selection on
  Shift+Insert, and says so in `/v1/clipboard` (`selection`); against an
  older Linux host the Mac keeps Ctrl+V for paste, which would otherwise
  paste the terminal's last selection.
- The native VPS units give the engine and the X server ten times the CPU
  share of other user services (`CPUWeight=1000`).
- **A Mac can be only a viewer.** On a Mac, **Share this Mac** on the
  Sharing page (stored as the old start-at-login switch) decides whether
  Latch runs in the background. Off, opening Latch no longer starts the
  background service or the streaming engine (a service started anyway,
  say by an older window, exits at once), turning it off stops both, and
  nothing of Latch runs once the window closes. Connecting to other
  machines needs neither.

## 4.1.1 (2026-10-02)

- Setting up a Windows PC that a version before 4.1.0 had set up now
  registers the `LatchStream` service. Setup
  moved the engine's folder and removed the old service, but treated the
  running engine as needing nothing more, so the new service was never
  registered and the engine ran only once someone had signed in.

## 4.1.0 (2026-10-02)

- **Introducing Latch.** The app, the repository
  (`github.com/MrBeldum/latch`), the release files (`latch-macos-arm64.tar.gz`,
  `latch-windows-x64.zip`), the executables (`Latch.app`, `latch-host.exe`),
  the services and login items, the environment variables (`LATCH_*`) and
  documentation all carry the new name, with a new logo: a square with a
  corner cut away, and a blue square in the cut.
- Older installs update to Latch. Settings, the pairing identity, paired
  devices and the streaming engine carry over. On a Mac the app moves to
  `Latch.app` the first time it runs and its login item with it; on Linux
  `latch.service` replaces the old service; on Windows the host keeps
  working in place, and `install-host.ps1` followed by **Set up as
  administrator** moves it to `%LOCALAPPDATA%\Latch`, the `LatchStream`
  service and the new firewall rule names. Updated and older machines
  still find each other, and a 4.1 Mac can still update a 4.0 PC. Releases
  also include compatibility downloads under the filenames required by
  4.0 updaters. Runtime compatibility identifiers are documented in
  `crates/core/src/legacy.rs` and `crates/host/src/legacy.rs`.
- `LATCH_DATA_DIR` and `LATCH_GITHUB_TOKEN` replace the old environment
  variable names, which still work. The Docker node and relay read `LATCH_*`.
- The About page links to the source code. The accent
  colour for focus and progress is the logo's blue, where it was violet.
- The window is redesigned around one design system, in the product
  site's black, white and hairlines, set in Geist and Geist Mono. Colour
  now means something: green for ready, amber for needs attention, red
  for broken, and the logo's blue only for keyboard focus and
  progress. Every text colour meets WCAG AA on every surface it sits on;
  the old footer and captions did not.
- Tabs across the top: **Machines**, **Sharing** and **Settings**
  (Command-1, 2 and Command-comma on a Mac; Ctrl elsewhere; Escape goes
  back). The Sharing tab is new in the unified app: this machine's setup,
  what it reports (Tailscale, streaming engine, network, Wake-on-LAN,
  controllers), the devices paired with it, its options and its log.
  Until now the unified window showed only a one-line summary and a
  setup button; paired devices, the log and Stop service were
  unreachable.
- The machine list shows each machine's state as a dot and one line,
  with **Connect** (or **Wake and connect**) and a menu for Wake, Test
  wake, Sleep, Restart, Shut down and Copy Tailscale address. Buttons
  stay put and dim while a connection is in progress instead of
  disappearing. This machine leads the list and opens its Sharing tab.
- Connecting says what is happening and what to expect; pairing shows
  the PIN in boxes. A failure is titled "Couldn't connect to …" or
  "… disconnected", with **Try again**, and a lighter profile is offered
  only when the stream itself failed. The empty list, "looking",
  Tailscale missing and Tailscale stopped each say what to do.
- Settings is grouped (Stream, Window and input, Power, Updates, Relay,
  About) and the quality profile is one control: Recommended, Smooth,
  Balanced, Sharp or Custom. Mouse capture is now a setting as well as a
  toolbar choice. "Command acts as Ctrl" shows only on a Mac, and "Keep
  this PC awake" only on Windows, where it does something.
- In a stream, the toolbar's menus look and behave the same, open
  towards the window's middle, and fold into one **More** menu on narrow
  windows. The host key is shown as keycaps (control option on a Mac,
  Ctrl Alt elsewhere) when a stream starts and on the toolbar. The
  connecting screen has a **Cancel** button, so leaving no longer needs
  the host key. Stream settings and Stream performance are proper
  panels with a close button; Escape closes Stream settings.
- Every menu, dropdown and panel fits the window down to its smallest
  size (640×420). A menu opens upwards when there is more room above,
  and scrolls, with its scroll bar showing, when neither side has room
  for all of it; at the smallest size the stream toolbar's More menu cut
  off "Command acts as Ctrl" and the PC's power items. Stream settings
  and Stream performance stay below the toolbar, and Tab scrolls the
  control it reaches into view.
- A notice's actions line up with its text: "Dismiss" sat 12 points to
  the right of the words above it.
- A relayed path is amber, not red: it works, and Connection details
  says how to get a direct one.
- The idle window no longer repaints on a timer (it redrew 2.5 times a
  second forever), machine discovery redraws it only when the list
  changes, and the Tailscale check that could start a process
  every two seconds on the UI thread now runs on its own thread.
  Unpairing and installing the controller driver no longer block the
  window.
- The app is about 470 KB smaller (11.7 MB for the macOS release
  binary): Geist's five cuts replace Inter's three.
- The control service again answers only machines signed in to the same
  Tailscale account. Since 4.0.0 it answered any machine Tailscale could
  name, so a machine shared in from someone else's tailnet could pair with
  the PC, sleep or restart it, read and write its clipboard, and push it a
  new `latch-host.exe`. A tagged server such as the relay VPS belongs to
  no account, so it answers the members of its own tailnet, which keeps a
  Mac able to open the VPS desktop.
- Text copied on a Mac or Linux machine you are streaming from now reaches
  the machine you are watching on. Only Windows reported a clipboard
  sequence number; everywhere else it was always 0, so the viewer took
  every copy for the one it had already seen. On a Linux desktop, text
  pasted in from the viewer also stays on the clipboard now instead of
  vanishing when no clipboard manager picks it up.
- A Windows PC whose pushed update crashes on start keeps the version it
  had. The service used to exit as soon as the new executable had been
  launched, so a replacement that died straight away left the PC with no
  Latch service until someone logged in again. It now waits two seconds,
  and puts the previous executable back if the new one has already exited.
  The PC's log says so, and the Mac warns once instead of sending the same
  release again every three minutes.
- Update downloads try each of a server's addresses in turn. Only the first
  one the name resolved to was ever tried, so one unreachable address (an
  IPv6 one on a network without IPv6, say) failed the whole update check.
- `latch-host.exe`'s version details (Explorer's Details tab) named the
  wrong licence, MIT; they now say GPL-3.0-or-later, the licence Latch
  and moonlight-common-c are under.
- Windows setup no longer breaks on a network adapter whose name holds a
  `"` or a `$`. The name was written into a double-quoted PowerShell
  string, where a `"` ends the string (a syntax error that stops the whole
  setup) and a `$` expands. It is now only ever a single-quoted literal.
- The macOS install scripts restart the background service after putting
  the new app in place. It kept running the old version until the next
  login, so a Mac that shares its desktop served other machines from the
  previous release.
- A Windows machine no longer runs the Mac's updater. Since 4.0 every
  machine runs the same window, so a Windows PC also checked GitHub and
  would try to send other Windows PCs their update with a Mac-only unzip,
  failing every few minutes. Its settings now say that updates arrive
  from the Mac.
- Installing Latch Host through the stream (for a PC on 3.0) can finish
  on a Mac. The Mac served the file from a socket that macOS left
  non-blocking, so sending the executable stopped as soon as the network
  buffer filled and the PC rejected the truncated download.
- **Share this machine** works on a Windows account whose folder has a
  space in it ("C:\Users\Ada Lovelace"). The elevated setup was handed
  that folder through PowerShell's Start-Process, which splits unquoted
  arguments at spaces, so it received half a path and an unexpected
  extra argument and failed.
- The service log keeps what matters. Every machine that polled the
  service was logged again each minute ("gaming-pc (…) asked" was 2,707 of
  the 2,810 lines in this Mac's `service.log`), and every change of the
  nearest Tailscale relay region logged a network line. Each peer is now
  logged when first seen, when its answer changes or after an hour away,
  and the network line only when the NAT itself changes.
- When the Mac's sound output changes mid-stream (AirPods connect, say),
  the stream's stats name the device the sound moved to. macOS already
  moved it; Latch kept naming the old one and logged a warning.
- A host update that lands is no longer reported as a failure. A PC can
  take the new executable and restart before its reply reaches the Mac;
  the Mac then retried, heard "this PC already runs Latch Host 4.0.2",
  and showed "Could not update" in red. It now asks the PC which version
  it runs before calling a push failed.
- Cancel stops a connection attempt straight away while the PC is not
  answering. The pairing check retried eight times regardless, which could
  hold the window on "Checking pairing…" for most of a minute after Cancel.
- A Windows or Linux viewer no longer calls its stream HEVC: those decode
  H.264 only, and the toolbar named the codec the PC could offer instead
  of the one in use.
- The check that notices a black picture costs the decoder 0.14 ms a frame
  instead of 2.5 ms at 3024×1964 when the picture really is black (15% of
  a core at 60 fps, on the path every frame takes to the screen).
- A Mac or Linux machine that shares its desktop no longer runs a program
  (`scutil` or `hostname`) for every status request it answers.
- When the picture is black, the PC's explanation gets a minute to arrive
  instead of 25 seconds, which its slower checks sometimes needed.

## 4.0.2 (2026-09-22)

- `panel.log` and `service.log` no longer grow without end. Both were
  opened in append mode and nothing ever pruned them, so a machine that
  streams for weeks kept every line it had ever logged: one PC reached a
  32 MB `panel.log`. Each file now rolls over at 4 MB, keeping one previous
  generation as `<name>.1`, so a log costs at most 8 MB however long the
  service or the window runs.
- The window no longer logs a line for every frame it draws. wgpu's Vulkan
  backend warns whenever a presented frame's swapchain reports suboptimal,
  which on a Windows PC is every frame; it was every single line of that
  32 MB file. The condition is normal and wgpu recreates the swapchain
  itself, so that one target is now heard from only when it is an error.
  `RUST_LOG` still overrides everything.

## 4.0.1 (2026-09-21)

- The streaming engine on a Windows PC no longer owns a terminal window.
  The helper that runs it as the signed-in user started it as a plain
  console program, so a console sat on the streamed desktop and closing it
  stopped the engine and the stream with it; the engine is now created
  with its console hidden. The logon task that runs the helper no longer
  goes through a `.cmd`, which flashed a terminal at every logon and engine
  restart; it runs through a windowless script host instead.
- The bitrate the PC's encoder targets is now the number chosen. Sunshine
  takes 20% off the request for FEC and then 512 kbps for audio and
  500 kbps for control traffic, on top of moonlight's own 20%, so a 20 Mbps
  target was encoding at 18988 kbps. The request now compensates for the
  whole chain.

## 4.0.0 (2026-09-20)

- On macOS and Linux the background service keeps its login item
  registered without restarting itself: it only writes the launch agent or
  user unit, and a copy started while another already answers on the port
  exits quietly instead of failing, so launchd no longer respawns a
  duplicate every ten seconds for the rest of the session and a service
  launchd started at login is no longer killed by its own registration.
  Turning the login item off in the panel leaves the running service alone.
- Only a Windows PC accepts a pushed `latch-host.exe`; a Mac or a
  container answers 400 instead of trying to swap it in, and the Mac only
  sends one to Windows machines.
- Elevated Windows setup approved with another administrator's password
  reads and writes the launching user's Latch folder, so the engine login
  it configures is that user's.
- The updater takes the window's locks in the window's order; the reverse
  could hang the app when an update was ready just as a stream ended.

- Docker desktops now publish a valid streaming app catalog. The missing
  environment object made a healthy-looking VPS report "offers nothing to
  stream"; node self-tests now check the catalog and persisted login setup.
  Startup waits for the engine before launching the control service, which
  prevents two engine processes racing to bind the same ports.

- On Windows, the streaming engine runs as the signed-in user and the
  only active speakers stay the default. The engine's own startup was
  clearing Steam Streaming Speakers on a PC with no other playback
  device, which left `Couldn't get default audio endpoint` and a silent
  stream. Startup probe errors are no longer reported as a missing sound
  device.

- Software encode (a VPS with no GPU) uses every CPU core and the
  ultrafast preset so 1080p60 holds instead of collapsing to ~30 fps and a
  trickle of bitrate. AMD encode prefers speed, with preanalysis off, so
  the target rate does not sit at ~18 Mbps on a still desktop.
- The stream protocol always treats Tailscale as a LAN: no 1024-byte
  packets, no extra 500 kbps tax, and the bitrate is sent at launch as
  well as over RTSP.
- The streaming engine is not a second app. Status, logs, the Dock and
  the app list say Latch; only Desktop is launched.

- Latch is a mesh. Every install lists every other machine on the
  Tailscale account — Windows, Mac, Linux, a VPS container — and Connect
  opens that desktop. The same app shares this machine: Mac and Linux
  install the streaming engine; Windows still does. There is no designated
  host or client role.
- `deploy/node/` is a Docker kit for a VPS or any container: a virtual
  desktop, the streaming engine, Latch's control service, and optional
  Tailscale userspace so the container is its own machine. Several copies
  on one host are several machines. The packet relay stays `deploy/relay/`.
- Stream bitrate holds the target instead of swinging with the scene.
  Sunshine is set to constant bitrate (AMD CBR+HRD, NVENC VBV, VA-API CBR),
  Tailscale is treated as a LAN so moonlight does not tax 500 kbps or shrink
  packets to 1024, packets stay 1184 bytes for WireGuard's MTU, and the
  moonlight cap is 150 Mbps. Recommended quality is 50 Mbps; Sharp is 100.
- Settings and pairing no longer wipe each other. The window, discovery and
  pairing used to rewrite all of `client.toml` from a stale copy, so a
  bitrate change could drop the PC's certificate and its wake details, and
  a reconnect right after the first pair could ask for a PIN again. Every
  write is now one read-modify-write under a lock: the window overlays its
  preferences, discovery and pairing edit only what they learned, and the
  host panel does the same with `host.toml`. Config files are written 0600
  in a 0700 folder, and a damaged file is kept beside the new one as
  `.bad-*` instead of being replaced.
- An update no longer installs while a connect is waking, pairing or
  launching, a connect refuses to start while an install is under way, and
  a cancelled connect cannot finish into the next one. Cancel takes effect
  while the PC is still being asked for the PIN. The update cache keeps
  this release and the previous one only.
- Connecting no longer overwrites the Mac clipboard with whatever the PC
  already held. Ctrl+Alt (the host key) is never sent to the PC, and it
  works even when a control has focus; while the mouse is captured, keys go
  to the PC rather than to a focused control. Captured mouse movement is
  scaled to the stream's pixels, so a hand movement crosses the same share
  of the PC's desktop as of the picture.
- Every Tailscale CLI call is bounded (10 s; the per-request `whois` 2 s),
  and its output is drained while it runs, so a slow or chatty CLI cannot
  hang the window or the control service.
- Host setup runs `latch-host --setup-elevated` after UAC, writes its
  script under `%SystemRoot%\Temp` (administrators only) and passes the
  engine take-over helper as an encoded command, instead of running a
  user-writable `setup.ps1`. Repair setup registers the engine service when
  files exist but the service is down, and stops a leftover service before
  deleting it. Firewall `program=` paths are single-quoted so a `$` in the
  username is not expanded. The logon task for the take-over helper runs
  with limited rights.
- The engine login is written as the engine's own hashed credentials file
  (`latch-web.json`, `credentials_file =` in `sunshine.conf`) instead of
  `sunshine --creds` on a command line, and the engine's web API is called
  with the password on stdin (`curl --config -`), so neither the setup log
  nor the process list shows it. The Docker node does the same through
  `deploy/node/bootstrap.py`, which also keeps an existing `host.toml`
  (preferences, pairing) intact across restarts.
- Auto-update refuses a GitHub asset with no SHA-256. The Mac installer
  checks that digest, verifies the signature, and swaps `/Applications`
  without deleting the live app first. `git credential` is killed if its
  stdin closes early.
- Stream teardown waits for in-flight input and keeps the session alive
  until moonlight's detached termination thread has nowhere to call; a
  decode unit whose buffer list overruns its declared length is refused.
- The migration check reads the installed engine's real kind instead of
  labelling every install "Latch". The macOS launch agent and Linux user
  unit escape the executable path, and a failure to register them is
  reported instead of ignored. Spawned engine and service processes are
  reaped. A settings save failure shows in the window.

- One pointer. Freeing the mouse showed the Mac cursor behind egui's back,
  and it stayed on top of the PC's own cursor in the picture until the
  pointer left the window; the cursor is now hidden the one way egui
  keeps track of.
- The mouse is captured by default: a click on the picture hides the
  cursor, holds it in place and sends raw movement, which is what games
  read for the camera. A game that ignores the cursor's position (Genshin
  Impact) turned only in the old Captured mode; Honkai: Star Rail happened
  to follow the position too. **Free** in the Mouse menu is the old
  behaviour, and the choice is remembered.
- The stream is the whole window, nothing over it. **Ctrl+Alt** is the
  host key, as in a hypervisor: it frees the mouse and drops the toolbar
  over the picture; a click on the picture, or Ctrl+Alt again, puts it
  away and takes the mouse back. The toolbar no longer sits above the
  picture in a window, which is what left the bars either side, and a
  window takes the stream's proportions when a session starts.
- 1080p, 1440p and 4K are 1920×1080, 2560×1440 and 3840×2160, not those
  widths at this display's shape (1920×1246 on a 14" MacBook Pro), and the
  list shows the pixel size of each. Match screen is unchanged. On a
  display of another shape the standard sizes leave a bar above and below.
- Less delay between the PC and the eye. A decoded frame is presented as
  soon as it is drawn instead of waiting for the display's next refresh,
  up to a refresh interval sooner, and the decoder fills the same few
  buffers over and over instead of taking nine fresh megabytes per frame.
- The Dock icon is the bundle icns, in macOS's rounded app-icon shape.
  eframe was replacing it at runtime with a 64-pixel square of the logo,
  and the icns had been pre-masked with transparent corners, which macOS
  26 draws as a square plate. `scripts/make-icons.py` now fills the
  canvas and lets the system apply the shape.
- The Windows host icon (Explorer, taskbar, Alt-Tab, the window, and the
  in-app header) is the same filled tile. The logo's outer pad had left a
  square plate around the mark; `icon::render` now crops it.

## 3.3.0 (2026-09-15)

- The stream is the Mac's screen. **Match screen** is the default: the PC
  is asked for this display's own pixel size, and 1080p, 1440p and 4K now
  cap the long edge while keeping the display's proportions, so nothing is
  letterboxed or stretched. The engine switches the PC's display to the
  size asked for (setup turns its display settings on, and the launch
  request now allows it), and a session reconnects by itself when the Mac
  moves to a different display.
- Nothing lowers the quality for the route any more. Recommended quality
  is 35 Mbps at this screen's size whether the path is direct, through
  your relay or through Tailscale's; a long round trip adds delay, not a
  bitrate or frame-rate cap. The engine's own bitrate ceiling is cleared
  and it is asked to keep frames flowing while the desktop is still. A PC set up
  by an earlier Latch gets the same profile applied once by the service,
  between sessions. The quick profiles are now Smooth (1080p · 60 fps ·
  12 Mbps), Balanced (match screen · 60 · 35) and Sharp (match screen ·
  60 · 65).
- A PC whose only display is the Virtual Display Driver can only switch to
  sizes that driver lists. Setup adds every size a Mac can ask for to its
  `vdd_settings.xml` (a minimal file when there is none, everything else
  kept) and restarts the display; the setup card says when sizes are
  missing.
- The Mac decoder is checked for hardware acceleration rather than assumed,
  runs in real-time mode, decodes off the packet-receive thread, and the
  window presents with one frame of latency. Stats name the decoder as
  hardware or software.
- One **Stream settings** panel, in the lobby and during a session: quick
  profiles, picture quality, resolution, frame rate, bitrate target and
  video format, with the exact size, rate and target it adds up to.
  Applying mid-stream reconnects. **Stats** opens a Stream performance
  window (received against target bitrate and frame rate, round trip,
  loss, host, assembly, queue and decode times, decoder) with a copy
  button; the status line always shows achieved against requested. The
  lobby leads with your PCs and a Next session summary; connection
  details fold away. The host panel has an Overview and a Settings view,
  a Repair setup button and a Diagnostics fold with a copy-log button.

## 3.2.0 (2026-09-15)

- A private Tailscale peer relay you run yourself. `deploy/relay/` is a
  Docker kit for a VPS (UDP 40000, iptables above the cloud REJECT, state
  volume, wait-for-Running before `tailscale set`). Tailscale's own DERP
  stays the fallback; Latch adds no relay protocol of its own. Settings
  shows a Relay card with the exact state: no relay on this network, a
  relay that this device is not granted, or ready. Needs Tailscale 1.86 or
  later on every device.
- Streams tell a peer relay apart from DERP. Auto quality on a peer relay
  goes up to 1440p60 at 40 Mbps by round trip; the DERP and direct tiers are
  unchanged. Tagged relay nodes never appear in the PC list.
- The Windows streaming engine now unpacks from the pinned lite archive to
  `C:\Program Files\Latch\engine` as the "Latch Streaming" service:
  no Apps & Features entry, Start Menu shortcut, tray icon or web-UI link.
  Firewall rules are named "Latch". An engine installed earlier by an
  MSI is migrated in order — copy state, verify, start, prove it listens,
  then uninstall the MSI — and keeps its pairing and web login; a
  `config.bak` is left beside it and the old install folder is removed
  once the MSI is gone. The engine's processes appear as "Latch
  Streaming" with Latch's icon in Task Manager, the volume mixer and
  firewall prompts: setup rewrites their version block and icon in place
  and keeps their copyright and licence strings. The host offers
  **Update this PC** after
  an exe-only update and refuses a self-update while a stream is running.
- A PC whose engine certificate changed asks to pair again instead of a
  generic TLS error, and the old pin is forgotten.
- No user-visible mention of upstream project names or ports; **Open
  source** in Settings shows the notices.
- Nothing overlaps at the smallest window (640×420 on the Mac, 560×600 on
  the PC): the stream toolbar folds into a More menu, overlays shrink to the
  window, and CPU-only layout tests enforce it.
- New logo and palette (violet, pink and cyan on near-black) across the
  Dock, Finder, Windows and in-window icons.
- A connected stream that remains black now says so and asks the PC why,
  instead of presenting a healthy-looking stream. Missing video, frozen
  video, and decoder failures have separate persistent notices.
- The notice offers **Restart stream**, which starts a fresh Desktop capture
  instead of resuming the same broken capture. Failure to stop Sunshine's
  previous session is reported instead of silently resuming the wrong app.
- Frame rate and bitrate no longer remain frozen at their last good values
  when video stops. Stream overlays no longer pass clicks through to the PC.
- The stream's audio line says when the output device is taking no sound,
  instead of naming a device that is silent.
- VideoToolbox callback errors now request a recovery frame and recreate
  failed decoder sessions, just like synchronous decode errors.
- The PC's display report now answers why a capture is black: whether any
  monitor hardware is present, whether the session is locked, how bright the
  PC's own desktop is (as sampled numbers, never an image), which colour
  mode Windows is composing in, and Sunshine's capture settings and log
  tail. Each part reports its own failure rather than losing the whole
  report.
- A PC whose monitor is gone keeps composing in the colour mode that
  monitor asked for — half-float, ten bits a channel — on a placeholder
  display that reports no luminance at all. A capture converting that to an
  ordinary picture turns every frame black while the PC's own desktop draws
  normally. The stream's notice now says so, in place of blaming a missing
  display for a desktop that is plainly there.
- Where that mode is one the display supports, the notice offers to turn it
  off and the Mac does so over the control API, then starts a fresh
  capture. Windows 11 splits that switch into HDR and wide colour, so each
  is tried in turn and the display is read back afterwards rather than the
  return code believed.
- Where Windows is enforcing the mode on a placeholder display it refuses
  every switch with ERROR_NOT_SUPPORTED — the mode is a consequence of
  having no display, not a setting. The notice says that plainly and asks
  for a monitor, a dummy plug or a virtual display driver instead of
  offering a button that cannot work.
- The live video test now checks for a visible picture, with a separate
  mode that verifies the black-picture notice and restart action. Synthetic
  video tests cover the Mac decoder and GPU renderer.

## 3.1.1 (2026-09-09)

A hardening release: both apps parse the network more strictly, update
themselves more carefully, and the stream validates what the PC sends
before acting on it. Nothing changes in how you use Latch.

### Control API

- Requests and replies are read within a fixed size budget, must use
  proper HTTP line endings and versions, and are refused when they carry
  chunked encoding, duplicate framing headers or a malformed
  `Content-Length`. Bodies grow only as bytes arrive.
- Latch Host checks who is asking before it reads a single header,
  keeps at most sixteen connections open, and turns away browser
  requests (including ones a rebound hostname makes look local).

### Updates

- The Mac rechecks a cached download against the SHA-256 and size GitHub
  publishes before installing it, stages the new app on the same volume
  so a failed copy cannot leave a half-installed app, and no longer
  passes its own path through a shell when relaunching.
- Latch Host accepts only a 64-bit Windows executable image, installs
  one update at a time, and puts the previous executable back if the new
  one fails to start.
- Latch Host no longer rewrites the Windows power plan every few
  seconds; **Keep this PC awake while plugged in** now does exactly that.

### Stream

- Audio parameters and channel mappings from the PC are validated before
  any buffer is allocated or libopus is called.
- The encryption shim refuses overlapping buffers and writes padding to
  its output instead of the caller's input.
- A failed pairing restores the previous pairing state.
- Holding ⌘ and Ctrl together keeps Ctrl held on the PC when either is
  released.

### Interface

- Buttons, segments and toggles show a focus ring when reached from the
  keyboard, and toggles carry their label for assistive technology.
- Long details in lists show in full on hover.
- The host's **Stop the background service** button no longer freezes
  the window while it waits.

## 3.1.0 (2026-09-09)

Both apps now keep themselves current, the Mac says why a PC is slow and
asks the stream for what the path can carry, and the clipboard follows
you across.

### Updates

- The Mac checks GitHub about every six hours and twenty seconds after it
  starts (Settings has the switch and **Check now**). A newer app is
  downloaded, checked against the SHA-256 GitHub publishes and against its
  own code signature, moved over `/Applications/Latch.app` once no
  stream is running, and relaunched.
- The Mac sends the new `latch-host.exe` to every PC whose Latch Host
  reports an older version, over the same Tailscale-authenticated control
  API that can put the PC to sleep (`POST /v1/update`). The host verifies
  the digest, that the bytes are a Windows executable and a newer version,
  swaps the file in beside itself and restarts; a running stream is not
  interrupted. A PC that is asleep gets it the next time the Mac sees it.
- A PC still on 3.0 has no update route. **PC → Update Latch Host…** in
  the stream toolbar installs 3.1 through the stream: the Mac serves the
  executable on its own Tailscale address to that PC only, presses Win+R,
  types one PowerShell line and presses Enter; the script checks the
  SHA-256 baked into it, swaps the file and starts the new service. The
  PC's desktop has to be unlocked.

### Path and quality

- Each PC shows **Direct · 38 ms** or **Relayed via Tokyo · 210 ms**.
  Both apps run `tailscale netcheck`; when a PC is relayed, the lobby says
  which router is in the way and what would fix it (UPnP or NAT-PMP on
  the PC's router, a forwarded UDP port, or IPv6 on both ends).
- **Auto** quality, the default, picks resolution, frame rate and bitrate
  from the path right before connecting: 1080p/30/4 Mbps through a relay,
  1080p/60/8 across a long round trip, 1440p/60/15 nearby, 1440p/60/30 on
  a LAN. The toolbar's Quality menu switches between Auto, Smooth,
  Balanced and Sharp with a reconnect, and a dropped session offers **Try
  again at Smooth**.
- The decoder takes frames straight from the receive thread and accepts
  HEVC reference-frame invalidation, so a lost packet costs a repair frame
  rather than a keyframe. An explicit HEVC choice no longer falls back to
  H.264. Stats show packet loss, path and quality.
- Latch Host reads which encoder Sunshine settled on from its log; the
  lobby and the host window warn when it is software encoding.

### Clipboard

- Latch Host serves `/v1/clipboard` (text only, up to 32 KB). While
  streaming, text copied on the PC is in the Mac's clipboard within a
  second, and ⌘V on the PC first sends the Mac's text across, then
  presses Ctrl+V there. Notices under the toolbar say when something
  crossed.

### Keyboard and mouse

- A chord no longer releases a modifier the user is still holding, so ⌘C
  then ⌘V in one ⌘ hold both work.
- The keys macOS keeps for itself and what ⌘ does on the PC live in one
  **Keys** menu; the mouse mode is a menu that explains each choice.

### Staying reachable

- Latch Host starts with Windows by default and sets that again at every
  service start unless the owner turned it off. It holds the PC awake
  while plugged in (a new setting, on by default; setup also zeroes the AC
  sleep timers). The Mac's offer to sleep the PC after a session is off by
  default.
- PCs are remembered with their Tailscale address and when they were last
  seen, so they stay listed while Tailscale on the Mac is down, and every
  machine whose Tailscale node key is due to expire gets a warning.

### Sound

- The Mac plays at the output device's own rate, channel count and sample
  format (48 kHz stereo f32 that the DAC refused was silence, with the
  reason only in the log). A short pre-roll avoids a click on the first
  packet; stats and a toast say where sound goes, or why it does not.
- Latch Host reads Sunshine's log for a failed audio capture (no
  speakers, a missing sink). The lobby and the host window say so, with
  how to add a virtual device.

### Fixes

- Launched from Finder or the Dock, the Mac app reported "Tailscale is
  needed" with Tailscale running: the CLI inside Tailscale.app only answers
  when `SHLVL` is set.
- The Mac bundle has an icon.
- The Mac no longer POSTs the executable at a host older than 3.1 (which
  showed as a broken pipe); socket timeouts and closed connections read as
  such everywhere, and a push is retried on a transient error.
- The host's POST routes accept only JSON or an executable, so a web page
  open in a browser on the PC or on the Mac cannot sleep the PC, stop the
  service or replace its clipboard through a cross-origin form post.
- The Smooth preset (4 Mbps) survives a restart; the saved bitrate used to
  be raised to 5 Mbps on load.
- A downloaded app that fails its signature or version check is discarded
  and fetched again at the next check instead of failing the same way
  every fifteen minutes.
- Ctrl+Alt no longer toggles mouse capture every frame while the chord is
  held.
- VideoToolbox recreates its session after sleep/wake or a GPU reset
  instead of staying on a black picture until reconnect.
- An old Latch Host window no longer kills a just-updated service in a
  loop; it relaunches itself from the new exe.
- Setup scripts are UTF-8 with a BOM, so a Korean Windows username or
  adapter name is not mangled, and the Sunshine installer path is quoted
  for msiexec.
- Holding a key repeats on the PC; a cancelled connect is not shown as an
  error; Sunshine's certificate changing (a reinstall) pairs again instead
  of asking the user to edit a file.

## 3.0.1 (2026-09-06)

- The host never entered the Mac's PIN on a release build of Sunshine;
  pairing talks to both Sunshine's current PIN API and the next one.
- `install-host.ps1` finds the executable beside the script and closes the
  panel first.

## 3.0.0 (2026-09-06)

- The GameStream client is compiled into the Mac app (moonlight-common-c,
  VideoToolbox, Opus); there is no Moonlight to install.
- The Windows zip carries Sunshine's installer; setup installs it offline.
- A stream toolbar: mouse capture, ⌘ mapping, a Keys menu, stats, full
  screen, the PC's power menu, Disconnect.
- Wake: Fast Startup off, driver keywords for sleep, modern standby and
  shutdown, a wake-packet listener on the host and **Test wake** on the Mac.
- License: GPL-3.0-or-later.

## 2.0.0 (2026-09-05)

- Built on Sunshine, Moonlight and Tailscale; Latch keeps wake, pairing
  and power.

## 1.2.0 (2026-09-05)

- Mac fixes reviewed and verified on Windows; release preparation.

## 1.1.0 (2026-09-05)

- Both GUIs redesigned on a shared theme; Mac-reported issues fixed
  (colour, letterboxing, mouse release, audio, UI).
