# Latch stream protocol, version 1

Latch streams a desktop with its own protocol, introduced in version 5. It replaces the
GameStream/Moonlight protocol that Sunshine and moonlight-common-c spoke
until Latch 4. Every byte of it is implemented in Rust in `crates/proto`.

Session authorization runs inside a Tailscale tailnet. The host's control
service decides which peers may stream using `tailscale whois` and local
control tokens. WireGuard protects the normal UDP path. Version 6 adds
an optional public TCP/TLS relay with its own end-to-end encryption and
keys exchanged over the existing authorized control connection. Both
transports require that connection to stay open.

Protocol 1 control and datagram integers are little-endian. Times are
microseconds. The relay's outer record framing uses big-endian lengths.

## Ports

| What | Where |
| --- | --- |
| Session control (TCP) | the control port, 47850, upgraded from HTTP |
| Media (UDP) | host UDP 47850; the viewer uses any local port |
| Public relay (TCP/TLS) | outbound to the configured public hostname, normally 443, ALPN `latch-relay/1` |

## Session start

The viewer opens a TCP connection to the host's control port and sends

```
POST /v1/stream HTTP/1.1
Host: <host ip>:47850
Connection: Upgrade
Upgrade: latch-stream/1
Content-Type: application/json
Content-Length: <n>

<StreamRequest JSON>
```

`StreamRequest`:

| Field | Type | Meaning |
| --- | --- | --- |
| `protocol` | u32 | 1 |
| `startup_timeout_secs` | u32 | optional total startup budget, currently 180 seconds. Absence retains the older viewer's 60-second budget. Wayland hosts reserve 45 seconds for preparation and allow at most 90 seconds for portal approval |
| `width`, `height` | u32 | picture size the viewer wants (even numbers) |
| `fps` | u32 | frames per second wanted |
| `bitrate_kbps` | u32 | video bitrate wanted (a ceiling: the host's rate control comes down from it) |
| `codecs` | [string] | what the viewer decodes, best first: `"av1"`, `"hevc"`, `"h264-high"`, `"h264-baseline"`; only hardware-supported codecs are advertised above Baseline; a name the host does not know is skipped |
| `udp_port` | u16 | the viewer's media socket port |
| `audio` | bool | send desktop audio |
| `name` | string | the viewer's machine name, for the host's log |
| `cursor` | bool | optional, default false; viewer can draw pointer locally and handle shape updates |
| `gamepads` | bool | optional, default false; the viewer sends gamepads (see [Gamepads](#gamepads-912)) |
| `reference_invalidation` | bool | optional, default false; after a loss the viewer asks for a recovery frame (see [RecoveryRequest](#recoveryrequest-14-and-recoveryack-15)) |
| `audio_channels` | u32 | optional; most channels the viewer plays (6 for 5.1, 8 for 7.1). Absent, or below 3, means stereo |
| `mic` | bool | optional, default false; the viewer offers its microphone (datagram kind 13) |
| `probe_trains` | bool | optional, default false; the viewer times probe trains (datagram kind 16) and reports their rate |
| `key_positions` | bool | optional, default false; offers additional physical keyboard positions in input kind 8 |
| `relay` | bool | optional, default false; the viewer supports the two-lane authenticated relay extension |
| `media_path_policy` | bool | optional, default false, omitted when false, offers sized probes and path controls |

| `display` | string | optional; the host display to share, by an `id` from its status `streamer.displays` (see [Choosing a display](#choosing-a-display-additive)); absent leaves the choice to the host |

A request is taken within 64 to 16384 pixels a side, 1 to 500 fps and
500 kbps to 1 Gbps (`latch_proto::control::MAX_*`). The host then meets
it with what the encoder for the codec it picked takes (see "Encoder
limits"): a larger picture is scaled down in proportion before the desktop
is sized for it, the frame rate is lowered to the codec level's pixel rate,
and the bitrate to the level's ceiling. `Accept` says what was granted.

The control service authorizes the caller exactly as for every other
route. A refusal is an ordinary HTTP error with an `Ack` JSON body. On
success the host answers

```
HTTP/1.1 101 Switching Protocols
Connection: Upgrade
Upgrade: latch-stream/1
```

and from then on the TCP connection carries control messages.

## Control messages (TCP)

Each message is `u32 length | u8 type | payload`, where `length` counts the
type byte and the payload and is at most 65 536. Payloads are JSON objects.

| Type | Name | Direction | Payload |
| --- | --- | --- | --- |
| 1 | `Accept` | host → viewer | see below; always the first message |
| 2 | `End` | either | `{"code": u32, "message": string}`; the sender closes after it (a host half-closes and reads for up to 100 ms first, so a report in flight cannot reset the connection before the viewer reads the End) |
| 3 | `Keepalive` | either | `{}` |
| 4 | `Notice` | host → viewer | `{"kind": "audio" \| "video" \| "input" \| "network", "message": string}`; `message` empty clears it |
| 5 | `Report` | either | `{"fps", "loss_pct", "decode_ms", "rtt_ms"}`, every 50 ms (older viewers: 250 ms or once a second), for bitrate and FEC feedback. A receiver bounds percentages to 0–100 and times to one minute, and treats an `rtt_ms` outside that as unmeasured |
| 6 | `Cursor` | host → viewer | `{"visible": bool, "shape": null \| {"serial": u32, "width": u32, "height": u32, "hot_x": u32, "hot_y": u32, "rgba": "<base64>"}}`; only after an `Accept` with `cursor` true; sent when visibility or shape changes (`shape` null: unchanged); straight-alpha sRGB RGBA, at most 96×96 |
| 7 | `DrawCursor` | viewer → host | `{"draw": bool}`; tells host whether to composite pointer into video |
| 8 | `Relay` | either | `{"session": u32, "attempt": u64, "action": RelayAction}`; negotiated only when request and accept both set `relay` |
| 9 | `Path` | either | negotiated `media_path_policy` controls described below |

Host network notices retain the version-1 type-4 `{"kind", "message"}` shape.
Each control session emits the active notice once, then emits only changed
kind/text. A new viewer receives the active notice independently. Clearing a
condition rearms it locally and preserves 6.0.0 frame compatibility.

`End` always uses the original control connection, including while relay is
active. Codes 0 (intentional end), 1 (takeover), and 5 (host stopping) stop
automatic reconnect. Code 6 is a recoverable transport failure, including
priority backpressure or a full bounded control inbox. Every cursor update
uses the original ordered connection, regardless of its serialized size.

Windows and Mac hosts use the shared shape/visibility tracker and serial
allocator. Protocol 1 carries the same `Cursor` and `DrawCursor` objects on
all host platforms. In focused free-mouse mode the viewer places the shape at
its local pointer, including while stationary and while video is blocked.
If an application warps the host pointer or another mouse moves it while the
focused viewer is driving it, the drawn cursor stays at the local position
until the user next moves the mouse. Host hover effects can therefore diverge
from the drawn cursor while local input is stationary.
An unfocused viewer keeps its OS pointer, paints no local plane and sends no
`DrawCursor` updates. Captured mode uses the host-composited cursor. Drawing
waits for valid stream geometry, using the negotiated size until complete stats
arrive. Shapes and visibility remain host-authoritative in every mode.

Windows publishes pointer-only DXGI shape and visibility changes through a
coalescing control mailbox before video conversion or encoding. The shared
tracker retains readable pixels across temporary failures and assigns a fresh
process-wide serial when the shape changes or capture restarts. Visibility-only
publication compares scalar state and copies pixels only for a new serial.
The mailbox retains an unsent shape across coalesced visibility updates and
deduplicates each viewer's wire state by serial and visibility. Local pointer
motion requires no cursor control traffic or host position sampling thread.

Colour cursors use straight-alpha sRGB on the wire. DXGI colour buffers are
straight-alpha BGRA, matching Microsoft's Desktop Duplication sample, which
uploads those bytes unchanged and blends using `SRC_ALPHA` and
`INV_SRC_ALPHA`. The GDI bitmap fallback unpremultiplies its colour bitmap
once on read. Mac sources that supply premultiplied pixels must likewise
unpremultiply before sending. Monochrome inversion uses white pixels with a
dark outline, and masked colour uses copy/transparent pixels plus the same
outlined inversion. Arbitrary colour XOR and unreadable shapes stay
composited, with plane visibility false during fallback. Hidden and off-output
pointers are reported invisible. The fallback caches by system cursor handle
and retries unsuccessful reads after 250 ms. Video has a zero cursor-wait bound.
If both the current bitmap and system arrow are unreadable, frames continue
with the last readable bitmap, or without one if none is available. The host logs
once per failure episode, and idle capture ticks repaint the pointer when a
bitmap becomes readable. Reopening the same captured output retains and
rescales its shape, including when the resolution changes, and re-sends it.
Changing outputs resets per-output cursor state. Reconnect resets the viewer's
cached texture because a restarted host can reuse shape serials.
[Microsoft's colour-buffer upload and blend state](https://github.com/microsoft/Windows-classic-samples/blob/main/Samples/DXGIDesktopDuplication/cpp/OutputManager.cpp)

On native HDR output, separate RGBA uses the viewer's SDR UI white, mapped by
its local compositor. The composited HDR path encodes the cursor at the host
SDR white level in nits (the host's white multiplier × 80, then BT.2020/PQ).
The cursor protocol carries no SDR white luminance metadata, so the viewer
cannot reproduce the host's chosen luminance in its UI plane. Consequently,
captured/free switches can change cursor brightness when those white levels
differ. SDR output uses sRGB white in both paths. Physical HDR cursor
brightness and live Windows capture of the separate plane remain unverified.

`Accept`:

| Field | Type | Meaning |
| --- | --- | --- |
| `session` | u32 | session id, in every datagram |
| `relay` | bool | optional, default false; host and viewer can negotiate the public relay |
| `media_path_policy` | bool | optional, default false, accepts the viewer's sized-probe and path-control offer |
| `token` | string | 32 hex digits (16 random bytes); proves a datagram's sender is this viewer |
| `codec` | string | one of the viewer's `codecs` |
| `width`, `height`, `fps` | u32 | what will actually be sent |
| `bitrate_kbps` | u32 | what the encoder was set to |
| `encoder` | string | e.g. `"VideoToolbox HEVC"`, `"Media Foundation H.264 (NVIDIA)"`, `"Latch software H.264"` |
| `audio` | object or null | `{"rate": 48000, "channels": 2, "frame_samples": 240, "codec": "lpcm-rice"}`; null when there is none |
| `audio_problem` | string | why there is no audio, when `audio` is null |
| `cursor` | bool | optional, default false; host supports omitting pointer from video and sending shape updates |
| `gamepads` | u8 | optional, default 0; gamepad slots the host emulates (0: none, so the viewer sends none) |
| `key_positions` | bool | optional, default false; accepts input kind 8, only when offered in the request |
| `gamepad_kinds` | [string] | optional; the pad kinds the host emulates as themselves, of `"xbox"`, `"playstation"`, `"generic"`; unknown names are skipped |
| `gamepad_problem` | string | optional; why the host takes no gamepads although the viewer offered them |
| `reference_invalidation` | bool | optional, default false; true only when the viewer asked and the session's encoder makes recovery frames |
| `mic` | object | optional; the format the viewer's microphone is to be sent in (`{"rate": 48000, "channels": 1, "frame_samples": 240, "codec": "lpcm-rice"}`), present only when the viewer offered it and the host has somewhere to play it |
| `mic_problem` | string | optional; why an offered microphone is not wanted, when `mic` is absent |

Either side sends `Keepalive` when it has sent nothing for one second. A
connection that has been silent for ten seconds is dead. The session ends
when the TCP connection closes, whoever closes it. `End` codes:

| Code | Meaning |
| --- | --- |
| 0 | ended on purpose (the viewer disconnected, or the host's owner stopped it) |
| 1 | another viewer took the host over |
| 2 | capture failed and could not be restarted |
| 3 | the encoder failed |
| 4 | the viewer stopped answering |
| 5 | the host is shutting down or updating |

## Datagrams (UDP)

At most 1 200 bytes, so a datagram fits Tailscale's 1 280-byte MTU over
IPv6 with room to spare. Every datagram starts with

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `kind` |
| 1 | 1 | `flags` (per kind) |
| 2 | 2 | `aux` (per kind, else 0) |
| 4 | 4 | `session` |

A datagram with an unknown kind, a wrong session id, or a length that does
not match its kind is dropped without an answer.

| Kind | Name | Direction |
| --- | --- | --- |
| 1 | `Hello` | both |
| 2 | `Video` | host → viewer |
| 3 | `Audio` | host → viewer |
| 4 | `Input` | viewer → host |
| 5 | `InputAck` | host → viewer |
| 6 | `KeyframeRequest` | viewer → host |
| 7 | `Ping` | both |
| 8 | `Pong` | both |
| 9 | `Pad` | viewer → host |
| 10 | `PadAck` | host → viewer |
| 11 | `PadFeedback` | host → viewer |
| 12 | `PadFeedbackAck` | viewer → host |
| 13 | `Mic` | viewer → host |
| 14 | `RecoveryRequest` | viewer → host |
| 15 | `RecoveryAck` | host → viewer |
| 16 | `Probe` | host → viewer |

### Hello (1)

Viewer → host: 16 bytes of `token` follow the header. The viewer sends one
every 50 ms until any datagram from the host arrives, then once a second.
The host accepts the first `Hello` with the right session and token, and
from then on sends media to the address it came from (under userspace
Tailscale that is a loopback address tailscaled maps back to the viewer).
A later valid `Hello` from another address moves the session there.

Host → viewer: header only. The host sends one every 50 ms to the
viewer's tailnet address and `udp_port` until the viewer's `Hello`
arrives. A stateful firewall in front of either program (Windows Defender
Firewall, the macOS application firewall) then sees each side's packets
as answers to its own.

### Video (2)

`flags` bit 0: the frame is a keyframe (IDR); a viewer that lost a
reference can start from it. Bit 1, only to a viewer whose `Accept` has
`reference_invalidation`: a recovery frame, which predicts only from the
frame `recovery` frames before it (offset 26). Other bits are 0, and bits 0
and 1 are never both set. `aux`: the host's capture-to-send time for this
frame in units of 0.1 ms (saturating).

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 4 | `frame` — frame number, +1 per encoded frame, wraps |
| 12 | 4 | `frame_len` — bytes in the whole encoded frame (Annex B for H.264/HEVC, low-overhead OBUs for AV1) |
| 16 | 2 | `shard` — index of this shard in its block: data shards first, then parity |
| 18 | 1 | `block` — index of the FEC block |
| 19 | 1 | `blocks` — FEC blocks in the frame |
| 20 | 2 | `data` — data shards in this block |
| 22 | 2 | `parity` — parity shards in this block |
| 24 | 2 | `shard_len` — bytes per shard in this frame |
| 26 | 2 | `recovery` — with flags bit 1: frame number minus the number of the frame it predicts from (≥ 1); otherwise 0 |
| 28 | `shard_len` | shard bytes |

Each video frame contains one access unit for one picture. Hosts encode
in display order and declare zero reordering in the bitstream. H.264 SPS
VUI includes `bitstream_restriction_flag = 1`, `max_num_reorder_frames = 0`
and `max_dec_frame_buffering = max(1, max_num_ref_frames)`. HEVC VPS/SPS
sublayer ordering declares `max_num_reorder_pics = 0` and
`max_latency_increase_plus1 = 1`, retaining the reference-picture capacity.
These are standard codec syntax and require no protocol negotiation.
Windows viewers normalize older 6.0.0 hosts' parameter sets before Media
Foundation decoding. Decoder output sample times identify submitted frames,
including when several pictures emerge together. Viewer statistics count
withheld pictures and unresolved inputs.

The host cuts the frame into `D = ceil(frame_len / shard_len)` data shards,
the last one padded with zeros, and splits them into
`blocks = ceil(D / 64)` consecutive blocks of nearly equal size (the first
`D mod blocks` blocks get one shard more). Each block gets
`parity = ceil(data * fec_percent / 100)` parity shards, at least one, at
most `255 - data`. Hosts may raise this within the existing field: keyframes
and negotiated recovery frames now get at least 30% and four parity shards;
normal frames cover an observed burst plus two shards, at most their data count.
No datagram size changes. The block's data and parity shards together form a
systematic Reed–Solomon code over GF(2⁸) (polynomial 0x11D) with a
Cauchy generator matrix, as specified in `crates/proto/src/fec.rs`: any
`data` of the block's shards rebuild it. `shard_len` is at most 1 172.

The viewer delivers frames in frame-number order. A frame is complete when
every block has `data` shards. It is lost when a later frame completes
while it is still incomplete, or 100 ms after its first shard arrived,
whichever comes first. A later incomplete frame's 100 ms timeout also
declares any entirely missing earlier frames lost. After a lost frame the
viewer decodes nothing until a keyframe arrives, and asks for one; with
`reference_invalidation` it asks for a recovery frame first, and also
resumes at a recovery frame whose reference is the last frame it delivered.
A recovery frame that predicts from any other frame is treated as lost.

### Audio (3)

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 4 | `seq` — packet number, +1 per packet |
| 12 | 4 | `pts` — capture time, host clock, µs, wraps |
| 16 | … | one encoded audio frame (`lpcm-rice`, see `crates/codec/src/audio.rs`) |

`flags` bit 0 marks a parity packet. After packets `4k … 4k+3` the host
sends a parity packet with `seq = 4k`: the XOR of the four packets'
`u16 length | payload`, each zero-padded to the longest. It rebuilds any
one lost packet of the four.

The receiver's normal in-order release rule is unchanged. A gap is detected
when `pop` finds later data or the group's parity. It releases concealment
20 ms after that detection, or when the next group's second data packet
arrives, whichever comes first. A consecutive missing run shares its timer
until a real frame delivers. Without later data or parity there is no
observed gap. Callers drain on arrivals and `next_deadline` timer wakeups.

For evenly spaced 5 ms data at 0/5/10/15 ms, parity is emitted immediately
after the fourth packet at 15 ms. Losing positions 1/2/3/4 detects the gap
at 5/10/15/20 ms if parity is absent. Timer-only releases are 25/30/35/40 ms.
Continued data triggers the progress cutoff at 25 ms for all four, giving
20/15/10/5 ms holds. Ideal parity repairs the first three after 10/5/0 ms
of holding and the fourth before later data detects its gap.

Desktop playback additionally retains a repair reservation after this
release, through `min(release + 20 ms, missing_frame_play_deadline - 1 ms)`.
The play deadline uses the queued source-sample prefix divided by the source
rate and the unchanged controller's maximum 1.002 playback-speed factor.
The existing faded concealment and all following frames are queued on the
original schedule. A late original or parity reconstruction can replace
only the complete reserved sample range. Under the queue lock, replacement
requires the whole frame and at least 1 ms of preceding samples still queued,
with matching decoded channel and sample counts. Device consumption or
ordinary restart/cap trimming invalidates the range. Following samples do
not extend the missing frame's deadline. There is no additional underrun
allowance and no additional playback delay.

This preserves the controller's queue lengths, arrival timestamps, jitter
samples, fades used for subsequent concealments and all steering decisions.
The low-point release remains 0.25 ms/s, trim remains ±0.2%, and an underrun
adds 2 ms of margin, up to 40 ms, decaying at 0.1 ms/s toward 2 ms. Post-loss
queue recovery remains main's existing behavior. The evaluation asserts
exact queue/controller equality through 96 s, including +10/+30/+60 s after
loss ends. Its damage summation tolerance is 1e-9 ms, with zero sample or
queue-depth tolerance. See [ENGINE.md](ENGINE.md#audio) for modeled results.

At most 64 encoded reservations are retained, each with four payloads of
at most 1182 bytes and parity of at most 1184 bytes. Their payload storage
is bounded to 378,368 bytes plus bounded metadata, and each expires within
20 ms of normal release. The ordinary 64-packet resynchronization also
clears this cache. Lost parity cannot delay playback or grow this cache
without bound. The 120 ms playback queue cap stays unchanged.

Unbudgeted `pop` callers retain main's exact 20 ms/progress rule, including
the host microphone receiver's existing arrival/200 ms timeout servicing.
Audio packet bytes, packetization and protocol-1 negotiation are unchanged,
with the existing 6.0.0 compatibility in both directions. No additional
physical capture, network parity or audible measurement was made for this
revision.

Each coded audio frame is at most `MAX_DATAGRAM - 18` (1 182) bytes,
leaving room for the 16-byte audio header and the parity packet's two-byte
length. The host picks `frame_samples` and announces it in `Accept`: 240
samples (5 ms at 48 kHz) for stereo, 80 for 5.1 and 60 for 7.1, the most
whose worst case fits. Stereo frames are `lpcm-rice` version 1, exactly as
5.1.0 sent them; more channels are version 2 (see the codec's module
documentation), which only a viewer that asked with `audio_channels`
receives. Channels are in WAVE order (5.1: FL FR FC LFE BL BR; 7.1 adds
SL SR).

### Input (4)

| Offset | Size | Field |
| --- | --- | --- |
| 8 | 4 | `first` — sequence number of the first event |
| 12 | 1 | `count` — events in this datagram |
| 13 | … | events `first, first+1, …` |

Events, each `u8 kind` then a fixed payload:

| Kind | Event | Payload |
| --- | --- | --- |
| 1 | relative mouse move | `i16 dx, i16 dy` |
| 2 | absolute mouse position | `u16 x, u16 y, u16 width, u16 height` — a point in a `width × height` picture |
| 3 | mouse button | `u8 button` (1 left, 2 middle, 3 right, 4 back, 5 forward), `u8 down` |
| 4 | key | `u16 vk` (Windows virtual-key code), `u8 down`, `u8 modifiers` (1 shift, 2 ctrl, 4 alt, 8 meta) |
| 5 | scroll | `i16 vertical, i16 horizontal` (120 per notch; up and right positive) |
| 6 | text | `u8 len` (1–64), UTF-8 bytes |
| 7 | release everything held | none |
| 8 | additional key position | `u16 usage` (USB HID keyboard page), `u8 down`, `u8 modifiers` with the same mask as kind 4. Negotiated with `key_positions`. |

Keys name physical US positions, interpreted using the host layout. Kind 4
preserves left/right modifiers with VK_LSHIFT/RSHIFT (`a0/a1`),
VK_LCONTROL/RCONTROL (`a2/a3`), VK_LMENU/RMENU (`a4/a5`) and
VK_LWIN/RWIN (`5b/5c`). Generic `10/11/12` from older viewers mean the
left side. The modifier mask describes aggregate held state and carries
no side information. UTF-8 text carries committed IME/dead-key characters.
Viewers suppress the physical presses that composed a text commit.

`StreamRequest.key_positions` and `Accept.key_positions` are optional
booleans, default false and omitted when false. A host answers true only
when the viewer offered true. Kind 8 is sent only after that acceptance.
Supported keyboard-page usages are `58` (keypad Enter), `67` (keypad
Equals), `87` (IntlRo), `88` (Kana), `89` (IntlYen), `8a` (Convert) and
`8b` (NonConvert), all hexadecimal. Unknown usages are parsed as fixed five-byte events and ignored individually.
The receiver acknowledges their sequence numbers and logs only the first
unknown usage per receiver. Datagram size and the existing reorder window
bound their memory use. Invalid lengths and boolean fields are rejected.
Other keys keep kind 4. Internally the Rust input type represents a kind-8
position as `Event::Key.vk = 0x100 + usage`. Those internal values never
appear as a kind-4 payload from the sender.

The Mac injector applies its ISO native-code swap only when the viewer
offered `key_positions`, preserving legacy injection for a 6.0.0 viewer.

A viewer connected to a host without `key_positions` uses the 6.0.0
egui/text translation path. Only the historical `input::vk` image and
existing modifier, Caps Lock and toolbar events can enter kind 4. ISO and
other native-only positions retain their old text behavior. The negotiated
native path is selected before physical-text suppression. An older viewer
sends its existing kind-4 keys to a new host. Input ordering, retransmission
and InputAck cover kind 8 in the same sequence space as every other event.

Default shortcut mapping preserves main's Mac Command → PC Ctrl and
clipboard Command toward Mac hosts in every mouse mode, including relative
capture and a 6.0.0 host. Recorded `bf5da0d` datagrams cover all viewer/host
pairs with default settings and released/relative mouse states. Negotiated
native input adds sided identities and the USING.md modifier swaps.
Only the new swap halves stop during actual relative capture. The explicit
Send keys as pressed setting sends physical modifiers, including clipboard
chords, in every mode. These are viewer policies and require no additional
wire capability. Viewer media controls remain local. Windows hook and X11
grab watchdogs release capture on a stalled UI and release remote held state
when UI dispatch resumes. Constructed-event tests verify serialization and
mapping. They provide no real-keyboard or cross-machine acceptance record.

The Windows elevated helper negotiates its pipe separately. New clients
try `LATCHIN2` and reconnect with `LATCHIN1` for an old helper. A new helper
echoes either handshake, preserving v1 clients. Only a v2 echo advertises
kind 8. A v1 helper receives legacy VK forms for extended positions.
Length-delimited unsupported requests receive an error reply and leave
the connection usable for later input and releases.

A separate local pipe connection uses `LATCHFR1` for secure desktop frames.
Only a verified SYSTEM agent in the host's session can grant the host a
shared frame mapping. The network stream keeps its existing codec and
framing. If capture cannot start while the desktop is locked, the host
reports HTTP 503 or, after upgrade, an `End` with `TRANSPORT_FAILED`. Both
carry the same explanation so the viewer can show it while retrying.

Input is reliable without retransmission timers: the viewer numbers every
event and keeps it until the host acknowledges it. Each `Input` datagram
carries every unacknowledged event, oldest first, as many as fit. The
viewer sends one whenever it has a new event, and again every 20 ms while
any event is unacknowledged. Adjacent absolute positions that have yet to
enter a datagram coalesce to the latest position. Coalescing stops at
every other event, preserving click locations and input order. Payloads
already sent remain immutable through acknowledgment. The host applies
events in sequence order, ignores ones it has applied, and keeps a later
event until the gap before it is filled. An injection failure holds the
acknowledgment and retries that event for up to two seconds. A persistently
failing event is then dropped so later events can proceed. The viewer
bounds pending input at 4,096 events and ends a session after five seconds
without acknowledgment progress. Teardown releases held keys and buttons.

### InputAck (5)

`u32 next` at offset 8 acknowledges every earlier event as consumed, either
applied or dropped after the bounded injection retry. Sent at once for every
`Input` datagram.

### KeyframeRequest (6)

`u32 last` at offset 8: the last frame the reassembler delivered to decode. The viewer sends
it when a frame is lost (with `reference_invalidation`, once a recovery
frame is out of reach; see below), and again every 50 ms (or the measured round
trip, if longer) until a keyframe newer than `last` arrives. Every further
frame lost meanwhile (perhaps the keyframe that answered) sends a repeat at
once. Older viewers repeat every 100 ms only.
The host answers with an IDR frame; it encodes at most one requested keyframe per max(50 ms, smoothed RTT).
A repeat with the same `last` is a duplicate, and ignored, until a keyframe
has gone out since the request it repeats and a round trip (smoothed RTT
less its variation) has passed since then: the viewer still asking means
that keyframe was lost too. After 250 ms a repeat is answered regardless.
Older hosts hold every repeat for 250 ms.

At session start the viewer waits for the host's first keyframe without
requesting another one, unless a frame is declared lost.

### RecoveryRequest (14) and RecoveryAck (15)

Only after a `StreamRequest` and an `Accept` that both have
`reference_invalidation` true; an older host or viewer never sees these
kinds, and loss goes on being answered with an IDR.

`RecoveryRequest` (24 bytes): `u32 last_delivered`, `u32 first_invalid`,
`u32 last_invalid`, `u32 id` at offsets 8, 12, 16, 20. `last_delivered`
has `KeyframeRequest`'s meaning: the last frame the reassembler handed to
the decoder, after which it delivered nothing. The invalid range (inclusive,
wrapping) runs from the frame after it to the newest frame the viewer has
seen. `id` is +1 per loss the viewer asks about (never 0); a repeat of the
same request keeps its `id`.

`RecoveryAck` (16 bytes): `flags` is the status, `u32 id` at offset 8 and
`u32 frame` at 12:

| Status | Meaning |
| --- | --- |
| 0 pending | received; the encoder will try with its next frame |
| 1 sent | `frame` is the recovery frame (sent just before it) |
| 2 refused | the encoder cannot; an IDR follows, under the usual max(50 ms, RTT) gate |

The host answers a new `id` at once with pending, hands it to the encoder
before the next frame, and answers again with sent or refused. A repeated
`id` gets the latest answer again; an older one is ignored. The encoder
refuses when it no longer holds a picture the viewer has: the frame is
older than what it keeps, an IDR was made after it, or the encoder has no
reference control at all. It also refuses a base from an earlier capture/
pipeline generation, even if that old frame was still queued when the
pipeline reopened: generation accompanies the encoded frame through the
sender queue and the wire-frame-to-picture map.

The viewer sends a request as soon as a frame is lost, once more halfway to
its answer deadline, max(100 ms, 1.5 × smoothed RTT), and falls back to
`KeyframeRequest` when no answer comes by then, when the host refuses, when
a pending answer is followed by no recovery frame within 250 ms more, or
when three recovery frames in a row are lost too. Otherwise it waits for
the recovery frame, delivers it after complete FEC reassembly, and decodes
on from it. Frames between the loss and the recovery frame are dropped:
they predict from what was lost.

A recovery frame is decodable by a decoder that has decoded the reference
frame and nothing after it. Encoders make it as follows:

| Encoder | Recovery frame |
| --- | --- |
| Latch software H.264 | keeps the last 300 ms of pictures (at least 4, at most 256 MB) and rolls back to the reference: the next frame predicts from it with the `frame_num` that follows it, so to the decoder the lost frames never existed (bit-exact; tested against the decoder) |
| AMF HEVC (AMD, Windows) | four long-term references, one picture marked every fps/30 frames round robin; the next frame is forced to predict from the newest one at or before the reference (`HevcForceLTRReferenceBitfield`) |
| VideoToolbox (opt-in, `LATCH_MAC_LTR=1`) | on 8-bit H.264 High/HEVC sessions accepting `EnableLTR`, acknowledge the tokens of pictures the viewer decoded at or before the base and force an LTR refresh; an H.264 loss of pictures carrying tokens, or a session that stalls or misses its pace, takes an IDR ([macOS mode](MACOS.md)) |
| Media Foundation H.264 (opt-in, `LATCH_MF_LTR=1`) | four application-controlled LTR slots on ~33 ms and ~667 ms cadences, only after an encoder-open loss/decode self-test with periodic content passes; a loss of a slot's first picture takes an IDR; otherwise IDR |
| Media Foundation HEVC/AV1, VA-API, NVENC | refused: an IDR, as before |



`Ping` carries `u64 time` at offset 8, the sender's clock. The receiver
answers at once with a `Pong` carrying the same `time`. The viewer pings
twice a second, the host fifty times a second (the lowest round trip between
two viewer reports tells a filling queue from the path's base), and each
keeps a smoothed round trip and its variance. No clocks are compared
across machines.

### Gamepads (9–12)

Only after a `StreamRequest` with `gamepads` true and an `Accept` with
`gamepads` above 0; an older host never sees these kinds (and would drop
them as unknown). A pad is a state, not a stream of events: each datagram
carries whole snapshots, and the newest replaces every older one.

`Pad` (9): `u8 count` (1–16) at offset 8, then `count` snapshots, at most
one per slot:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `slot`, 0–15, below the `Accept`'s `gamepads` |
| 1 | 1 | `kind`: 0 gone (unplugged), 1 Xbox, 2 PlayStation, 3 generic |
| 2 | 1 | `flags`: bit 0 motion follows, bit 1 touch follows; others 0 |
| 3 | 1 | reserved, 0 |
| 4 | 4 | `seq` — the slot's snapshot number, +1 per new snapshot, from 1 |
| 8 | 4 | `buttons`, by position on an Xbox-layout pad: bit 0 south (A, Cross), 1 east, 2 west, 3 north, 4 left shoulder, 5 right shoulder, 6 back (View, Share, Create), 7 start (Menu, Options), 8 guide (Xbox, PS), 9 left stick, 10 right stick, 11–14 d-pad up, down, left, right, 15 misc (Share, Mute, Capture), 16 touchpad click, 17–20 paddles 1–4 |
| 12 | 8 | `i16` left x, left y, right x, right y; right and up positive |
| 20 | 4 | `u16` left trigger, right trigger; 0 released, 65535 fully pulled |
| 24 | 12 | if motion: `i16` gyro x, y, z in 1/16 °/s and accelerometer x, y, z in 1/8192 g (x right, y up, z towards the player) |
| … | 10 | if touch: two fingers, each `u8` (bit 7 down, bits 0–6 finger id), `u16 x`, `u16 y` across the pad from the top left, 0–65535 |

The first snapshot of a slot with a kind plugs a pad in; one with kind 0
unplugs it. A host that cannot emulate `kind` emulates an Xbox pad. When
the session ends the host unplugs every pad.

`PadAck` (10) and `PadFeedbackAck` (12): `u8 count` (1–16), then `count`
× (`u8 slot`, `u32 seq`): the newest snapshot of that slot the sender has
applied. `PadAck` answers every `Pad` at once, for each slot in it.

`PadFeedback` (11): `u8 count` (1–16), then `count` × 20 bytes:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `slot` |
| 1 | 1 | `flags`: bit 0 the light colour is set |
| 2 | 1 | `player`: the number the host's system gave the pad, 1–8; 0 unknown |
| 3 | 1 | reserved, 0 |
| 4 | 4 | `seq` — per slot, as in `Pad` |
| 8 | 8 | `u16` large (low-frequency) motor, small (high-frequency) motor, left trigger motor, right trigger motor; 0 off to 65535 |
| 16 | 3 | light bar red, green, blue |
| 19 | 1 | reserved, 0 |

Reliability is the same in both directions. The sender sends a new
snapshot at once and, while any slot's newest snapshot is unacknowledged,
sends the newest snapshot of every such slot again every 10 ms. The
receiver applies a snapshot only if its `seq` is newer than the last it
applied for that slot (serial-number order), so a late or repeated
datagram never moves a stick back or restarts a rumble that stopped. The
viewer answers every `PadFeedback` with a `PadFeedbackAck`.

### Mic (13)

The viewer's microphone, laid out exactly as `Audio` (3) with its own
`seq` and parity groups, sent only after an `Accept` with `mic`, in that
format (5 ms of 48 kHz mono). The host takes it only from the address the
session's `Hello` came from. A host that does not know kind 13 drops it.

### Probe (16)

Only to a viewer whose `StreamRequest` has `probe_trains`; an older viewer
never sees it (and would drop it as unknown). `aux` is the train number;
`u8 index` at offset 8 and `u8 count` at offset 9 place the datagram in
its train, and zero padding follows (the host sends 1 200-byte datagrams,
at least 10 bytes parse). The host sends a train back to back while video
is idle: after 500 ms of it, two trains 200 ms apart, then one a second,
each 6 to 16 datagrams, skipped below an 8 Mbps retained budget. The
viewer deduplicates indexes and accepts only ordered, contiguous prefixes
of at least four packets (a lost tail is allowed). It uses the median
eight-position packet pair, rather than total span. Pair dispersion must
be at least twice the measured pair timing variation; a dominant stall
is rejected. Equal timestamps allow up to 1 ms of receive batching noise;
an entirely batched train supplies only a high timing bound.
The fastest usable rate goes in `probe_kbps`; zero means unknown.

These datagrams share the video sender's pacer and successful-send accounting.
The sender budgets payload plus the 80-byte per-datagram tunnel allowance in
its token bucket, and cancels a train between batches when video is queued or
fresh controller feedback reports pressure. An otherwise unpaced sender uses
2.5 times its current wire budget for probes. Viewer `received_kbps` continues
to count media only, preserving protocol-1 feedback semantics. Each train costs
7,680–20,480 modeled wire bytes; pacing bounds bursts but cannot prove safety
after an unknown capacity drop or through a small policer bucket. After a
completed train an ordinary 16-byte Ping (96 modeled wire bytes) independently
times its queue. Its echo is kept separate from the ordinary minimum RTT; it
must show delay above measured ping jitter before a train alone can lower the
target. Pacing itself may limit usable dispersion. Padding and these extra
pings add no new wire fields; old viewers receive neither train nor echo.

## Versioning

`protocol` in `StreamRequest` and the upgrade token's `/1` name the
version. A host that cannot speak the requested version answers 426 with
an `Ack` naming the versions it speaks. `/v1/status` reports
`streamer.protocol` (1 here; absent from Latch 4 hosts, which speak only
GameStream).

## Choosing a display (additive)

`/v1/status` → `streamer.displays` lists the displays a stream can
share. It is absent from older hosts, which share the display they pick,
and a viewer then offers no choice.

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | the opaque ID used by `StreamRequest.display`, with a CGDirectDisplayID on macOS, a monitor device path (or adapter LUID + target ID) on Windows, and a RandR monitor name (`DP-1`) on Linux |
| `name` | string | for people: `"Built-in display"`, a monitor's own name, `"Virtual display"` |
| `x`, `y` | i32 | where it sits on the host's desktop, in the platform's desktop coordinates (points on macOS, pixels on Windows and X11) |
| `width`, `height` | u32 | its size in pixels |
| `primary` | bool | the system's main display |
| `default` | bool | optional, default false; what a request naming no display shares. None is on a Linux host, which then shares its whole X screen |

A request naming a display the host does not have now (unplugged, or
renumbered after a restart) is served as if it named none; it is never
refused for that. A Windows host that would otherwise size its virtual
display to the viewer and turn the other monitors off for the session
does neither when another output is chosen; while a session runs its
status keeps listing the displays it had before. A Linux host shares one
RandR 1.5 monitor's rectangle of the X screen and does not resize it when
several are connected; its `capture_size` stays the whole screen's, and a
viewer that chose a monitor plans for that monitor's size instead.
Switching displays mid-stream is a new session; there is no control
message for it. The host places the pointer in the new picture before
relative input resumes. Windows codec negotiation probes the adapter that
drives the selected output, with capability results cached per adapter.
Windows cursor positions use the actual captured output's physical origin and
stream-content fit. Pointers on other outputs are reported invisible for both
separate-plane and composited drawing. Missing-display fallback switches cursor
ownership to the fallback output.

Windows choices saved as GDI source names by earlier versions follow the
missing-display fallback. New choices use monitor device paths so source
renumbering preserves the selected monitor. Windows keeps the pre-session
list throughout preparation and restoration as well as capture.

`streamer.captured_display`, when present, names the display the running
pipeline actually captures. macOS and Windows report this even when a missing
choice fell back to another display. The viewer uses it to mark the current
capture and allows choosing the requested display again after reconnecting
it. Older hosts omit this additive status field.

## Encoder limits (5.2, additive)

`/v1/status` → `streamer.codecs` lists what each codec's encoder takes on
that host, best first; it is empty from older hosts and until the host has
looked (shortly after it starts), and a viewer then assumes nothing:

| Field | Type | Meaning |
| --- | --- | --- |
| `codec` | string | wire name, as in `codecs` above |
| `max_side` | u32 | longest side of a picture, in pixels |
| `max_pixels` | u64 | largest picture, in pixels as coded: each side rounded up to 16 |
| `max_pixel_rate` | u64 | pixels a second (picture size × frame rate) |
| `max_kbps` | u32 | highest bitrate |

The values start from the codec's top level (H.264 6.2, HEVC Main 6.2
High tier, AV1 6.3 High tier: 8192 × 4352 pixels a picture, 4.28 billion
a second, 800 Mbps, H.264 High 1 Gbps) and are lowered where the
platform's encoder has a smaller limit it can be seen to have (macOS:
VideoToolbox is tried at a ladder of sizes until one encodes in hardware;
Linux: NVENC and VA-API say theirs).
A picture is counted as coded, in whole 16-pixel blocks
(`latch_proto::control::fit`, which host and viewer both use): an M3 Pro's
H.264 takes 4096 × 2160 and fails 3776 × 2352, fewer pixels but more
blocks.
`streamer.max_fps`, when not 0, is the software encoder's frame rate on
that CPU at `capture_size` (or 1920 × 1080), measured by the host rather
than guessed; a viewer asking for fewer pixels scales it up in proportion.
A Linux host whose hardware encodes some codecs reports 0 here and puts
the software rate in the other codecs' `max_pixel_rate` instead.
Until the measurement (taken when the host starts, about 1.5 s) ends, a
host encoding in software reports 30 fps at 1080p, and it holds every
request to what it reports, pixels a second, whatever the viewer asked:
the frame rate comes down first, to 30, then the picture in proportion.

## Additive transport feedback (5.0.x compatible)

Report retains its four original required fields. New JSON fields all have
serde defaults, so older endpoints ignore them and new hosts accept the
original four-field report. No datagram layout or protocol number changes;
the one new datagram kind, `Probe` (16), goes only to a viewer that asked
for it.

Viewer reports add `received_kbps` (received media rate), `frames_lost`
(unrecovered frames in the last measurement window), `unrecovered_loss_pct`
(optional; absence means legacy raw loss), `queue_ms` (decode queue age),
`loss_burst_packets` (longest data-shard erasure run, bounded to 32),
`probe_kbps` (fastest probe train, see [Probe](#probe-16); absent when none)
and `window_ms` (measurement duration). New measurements and reports use 50 ms
windows (older peers retain their 250 ms or one-second windows). Raw `loss_pct` includes FEC-recovered shards; recovery alone is
not congestion. RTT is milliseconds on the reporter's clock.

Hosts may reply using the existing Report type, adding
`requested_bitrate_kbps`, `applied_bitrate_kbps`, `pacing_queue_ms`,
`send_errors`, `send_retries`, `socket_send_bytes`, `socket_receive_bytes`,
`wire_budget_kbps` and `application_limited`. All have serde defaults.
`wire_budget_kbps` is the controller's wire budget, kept through idle;
the encoder's share of it shows in `applied_bitrate_kbps`.
Applied bitrate is the encoder target after wire overhead reservation;
requested bitrate is the session ceiling. Error/retry counts are cumulative.
Legacy viewers ignore host Reports as an unhandled existing message type.

Audio recovery derives PTS spacing from Accept's frame_samples/rate. The
host's 240-sample packets therefore advance by 5000 us at 48 kHz. Rice
encoding falls back to existing independent verbatim subframes when needed
to enforce the 3 + 2*(1 + 2*n) byte bound; no new audio format is introduced.

## Current transport behavior

Protocol 1 and every UDP layout remain unchanged. Cursor support is opt-in:
`StreamRequest.cursor` and `Accept.cursor` default to false, so plain #32 and
5.0.1 peers keep their host-drawn cursor. Unknown control message types remain
ignored. Added report fields default on read; old JSON readers ignore them.

`engine::congestion` is the only bitrate controller. New report windows are
50 ms; old 250 ms / one-second reports remain valid. Host pings at 50 Hz supply
each window's lowest RTT. A smoothed increasing delay gradient or standing rise
above max(6 ms, base RTT / 10, 3× ping jitter) is pressure (idle senders retain
a 3 ms jitter allowance). Severe residual loss on a loaded sender, or damage without usable rate
feedback remains pressure; so does >10% loss with a delivery deficit sustained
for 500 ms on an underfilled one. Moderate queue-free damage first raises FEC, then
lowers the rate actually sent by 20% after 500 ms (only at 4 Mbps or more sent);
mean loss falling by half against its mean before the test (or by over
max(35%, 2 points) above a random-loss floor) with the mean actual load
falling at least 10% while filling the reduced budget confirms a policer
after a horizon plus one second.
Inconclusive tests restore the budget and wait three seconds.
Delay/collapse cuts stay immediate under the existing two/one-window gates;
one damaged legacy window of 500 ms or more cuts at once.
Clean recovery doubles the budget per 400 ms of actual time between reports
(up to 2 s apart) back to just under the last sustainable rate, then probes
above it in bounded, RTT-aware steps; it is capped below a policer's rate for
three seconds after severe/legacy loss without queueing, ten after a confirmed
rate-correlation test. The wire floor is 1 Mbps. Legacy
reports without `unrecovered_loss_pct` count raw loss above 10% (or any lost
frame) as damage.
The session starts at its ceiling, and clean paths bypass pacing. Recovered
random loss alone enables neither cuts nor pacing. Parity uses fast-attack,
two-second-decay raw loss with a base-RTT floor (15% at 40 ms, 20% at 100 ms),
capped at 30% before the per-frame packet floors above. The sender reserves
rounded parity, padding and headers inside its wire budget, including the
protected-frame floor while a keyframe or recovery frame is owed (never more
than half the ordinary target). Four reports
below 80% of the encoder's allowance mark it application-limited; under half
of it is idle. Idle keeps the budget and the encoder's target: motion resumes
at once, unpaced on a clean path. While idle the host sends probe trains to a
viewer that times them. Two recent confident trains below 3/4 of the
budget also need independent queue delay (including their trailing ping)
or lossy delivery deficit before lowering it to 90% of the faster train.
Without corroboration they only constrain pacing; unknown trains keep the
target and initially pace at 1/20 of it. Delivery filling that pace without
loss or delay validates 25% pace increases once per feedback horizon;
a fresh fast train removes the limit. Later fast trains restore a confirmed cut. An underfilled stream cut by a standing delay that
still delivered everything gets back its earlier budget once the delay has
been gone for a second; an idle one (or an underfilled one at the floor)
regrows by time a second after a cut, never past the last trains. While
pacing, the pacer's own local queue is not sender pressure. Data shards precede parity computation and transmission; a
completed frame is handed to decode immediately, including mid-receive-batch.
Protocol 1 datagrams remain at most 1200 bytes. Negotiated media path policy
can select smaller video and input datagrams as described below.

## AV1 and decoder precision

`"av1"` is an additive codec name on protocol 1. Existing hosts skip unknown
offer names and choose a mutually supported codec; an AV1 Accept is only
sent to a viewer that offered AV1, and a host offers it only once a hardware
encoder has produced a trial keyframe. One AV1 frame carries a low-overhead
OBU temporal unit with sized OBUs (not length-prefixed Annex B). Keyframes
include the sequence header; the existing keyframe flag and recovery rules
apply; no UDP header or control message changes. The viewer supports Main
4:2:0, eight or ten bits, but AV1 streams negotiate 8-bit SDR only: Main10
and HDR10 are HEVC (see [Colour negotiation](#colour-negotiation)).

## Reference invalidation (additive)

Implemented as [RecoveryRequest and RecoveryAck](#recoveryrequest-14-and-recoveryack-15).
Measurements: [recovery frames against keyframes](measurements/2026-11-03/rfi/README.md).
The viewer test knobs `LATCH_TEST_VIDEO_LOSS=<percent>[:<burst>]` (drop
that share of video datagrams on arrival, in bursts) and
`LATCH_TEST_NO_RECOVERY=1` (do not ask for recovery frames) reproduce them.

## Colour negotiation

`StreamRequest.color` defaults to `{hdr:false, peak_nits:0, ten_bit:false}`.
HDR means the viewer can present HDR; peak_nits is display peak cd/m².
`Accept.color` carries H.273 CICP primaries, transfer, matrix, full_range,
bit_depth and optional ST 2086 / content-light metadata (`hdr`). Missing
colour means limited-range BT.709, 8-bit. Only HEVC negotiates 10-bit.
HDR requires ten_bit, hdr, a nonzero display peak and an HDR source.
HDR10 is Main10, limited-range BT.2020 NCL / ST 2084 PQ (9/16/9).
SDR Main10 keeps BT.709 (1/1/1). The P010 representation stores each
10-bit sample in bits 15:6; it does not change the negotiated range.
Mastering chromaticities are in 1/50000, luminance in 1/10000 cd/m²,
and MaxCLL/MaxFALL in cd/m². `chroma` is the 4:2:0 chroma siting, `left`
(H.273 type 0, also what a missing field means) or `center`; every current
host produces left-sited chroma. Live desktop HDR uses a canonical 1000-nit
BT.2020 container. Prefix SEI repeats the metadata at every HDR IDR.
Old peers ignore the new fields; missing capabilities never enable HDR.

### Choosing codec and colour together (additive)

Host status may advertise `streamer.prefer_color: true` (absent means false).
Only an Auto viewer seeing that offer sends `StreamRequest.prefer_color: true`.
False is omitted. The host then stably ranks offered, supported codecs by
negotiated HDR and bit depth before their existing codec order. Current
implementations provide ten-bit/HDR through HEVC. Explicit codec selection and
old viewers omit the flag; old hosts receive no new request field and keep
legacy selection. No version bump or new control message is introduced.

A viewer whose decoder cannot keep up notices it locally and says so; no
message asks the host for a lower frame rate, so the accepted rate holds
until the viewer reconnects. Recovery of a dropped decode queue uses the
existing keyframe messages.

## Public TCP/TLS relay

`crates/relay` provides two TLS carriers on the same public TCP port, normally
443. ALPN `latch-relay/1` selects the native carrier with the 6.0.0 framing.
ALPN `http/1.1` or an absent ALPN selects an HTTP/1.1 server. A WebSocket
client offers `h2, http/1.1` with the relay hostname as SNI. The daemon
selects HTTP/1.1 and upgrades `GET /relay` using RFC 6455 version 13.
Root GET/HEAD requests receive a small `200 OK` response. Unknown paths receive
404, unsupported methods 405 with Allow, malformed requests 400, failed upgrades
on `/relay` 426 with WebSocket version 13, and excessive headers 431. Responses
include ordinary content headers and close after one request.
Each endpoint opens separate outbound priority and video connections.

Production clients verify the relay hostname using public WebPKI roots. Private,
loopback, link-local, ULA and tailnet destinations remain filtered, including
100.64.0.0/10, fd7a:115c:a1e0::/48 and its 4via6 range. IPv4-mapped addresses
and the well-known `64:ff9b::/96` require a public embedded IPv4, independently
of relay A answers or discovery. The entire RFC 8215 local-use `64:ff9b:1::/48`
range is denied, including all subprefixes and suffixes.

RFC 7050 discovery is optional and runs only when a local route probe finds no
usable IPv4 source and relay answers include other public global IPv6 addresses.
IPv4-only and dual-stack routes issue no discovery. The dedicated bounded worker
runs independently of relay DNS, caches answers for five minutes and gives
callers at most 150 ms. A missing or unanswered `ipv4only.arpa` lookup never
rejects an address that independently passes public-address filtering.
Identified global network-specific /96 prefixes require a public embedded IPv4
and a zero reserved u octet. Identified shorter RFC 6052 prefixes require public
IPv4 under all six legal layouts. Discovery requires both 192.0.0.170 and .171
at one prefix length. Resolver assertions cannot authorize local-use, private or
tailnet addresses. Global network-specific translators remain a limit of this
filter. An undisclosed prefix is indistinguishable from native global IPv6, and
discovery cannot prove a translator's actual prefix/layout or bind it to a relay
A answer. Such global addresses retain ordinary IPv6 filtering when discovery is
absent. TLS hostname verification still applies after connecting.

IPv4 and IPv6 race with a 250 ms stagger and Windows socket readiness checks.
Explicit proxies may reside on local networks. The supplied systemd unit binds
`[::]:443` with IPv4-mapped connections enabled. Admission aggregates native
IPv6 by /64 and normalizes mapped IPv4 and well-known NAT64 /96 to IPv4.
Translators normally present a gateway IPv4. Other translated IPv6 sources share
a /64 bucket.

### Carrier ladder and diagnostics

Each cold route has a two-second DNS/TCP/TLS/upgrade budget. Native gets 750
ms and WebSocket gets the remaining time, including at least 1.25 s after a full
native timeout. Cloned configurations cache the winning carrier/address for 30
seconds, scoped to relay/proxy endpoints and the locally selected source
address. A packet-free UDP route probe invalidates the shortcut when that source
changes. Other route changes are detected by connection failure. Concurrent
lanes share initial fallback selection. Cached native probes get 750 ms and
cached WebSocket probes get 1.25 s. Failure clears the shortcut, refreshes DNS
and runs both cold rungs with a new two-second budget. Worst-case open bounds
are 2 s cold, 2.75 s after stale native and 3.25 s after stale WebSocket before
MSS recovery. Two silent TLS handshake deadlines permit an additional 500 ms for
1200- and 512-byte MSS probes. All routes share a four-second hard open bound.
The caller's earlier deadline bounds every probe and fallback.

Stable caching at 200 ms RTT gives 2 s cold grant + 1.25 s warm attach cohort +
four exchanges (0.8 s) = 4.05 s. Fresh attach configurations share fallback and
give 2 s + 2 s + 0.8 s = 4.8 s. After a full 750 ms native timeout, the
remaining 1.25 s WebSocket budget supports roughly 400 ms RTT direct and 300 ms
through CONNECT, with little DNS/scheduling allowance at that edge. End-to-end
grant/attach/confirmation/control takes about 5.2–5.6 s, leaving about 0.4–0.8 s
under the six-second application negotiation deadline. These estimates assume
working routes and TLS 1.3. DNS delays, TLS 1.2, a failed IPv6 path's 250 ms
stagger or stale cached paths consume further time. An earlier native failure
leaves more time for WebSocket. Applications cancel at their own deadline.
Budgets stay fixed. Tests delay each direction by 100 ms and cover stale-native
recovery at 140 ms each way (280 ms RTT). Carriers can differ between peers and
lanes. Native framing remains compatible with 6.0.0 clients and daemons.

`ClientConfig::proxy` accepts an explicit `ProxyConfig` with optional
`BasicCredentials`. Both rungs use that proxy when supplied. The client sends
HTTP CONNECT for the relay hostname and port, normally `host:443`, and then
performs relay TLS inside the tunnel. Proxy DNS may resolve to a local or
private address. Basic credentials and configuration Debug output are redacted.
Credential storage, plaintext encoding buffers and the pre-sized CONNECT request
are zeroizing. Base64 is written directly into the final request allocation.
Proxy transport uses HTTP over TCP. System and PAC discovery belong to the
caller.

`create_grant_with_info` returns the grant and `ConnectionInfo` with the selected
`Carrier`, proxy use, reduced-MSS status/cause and typed `AttemptFailure` history.
`Transport::connection_info(lane)` exposes the same per-lane data.
`ConnectError::from_io` and `Transport::failure()` expose user-facing `Failure`
variants for blocked/disconnected connections, `ClosedBeforeHandshake`, timeout,
untrusted or incomplete certificate chains, probable captive portal, proxy
authentication/refusal, ALPN/upgrade rejection and relay request rejection.
Issuer text is bounded and strips Unicode control/format characters.
Hostname mismatch and plaintext HTTP before verified TLS identify probable
captive portals. HTTP, HTML and redirects after verified relay TLS indicate
upgrade rejection and allow a remaining carrier attempt. Untrusted-issuer,
portal and proxy failures end the ladder. Public-root verification stays enabled.
An abrupt pre-handshake close cannot distinguish exhausted relay admission
from a network filter. `ClosedBeforeHandshake` displays "blocked or relay busy".

A silent drop after ClientHello is classified as blocked. Two silent TLS
handshake deadlines allow fresh 1200- then 512-byte MSS probes on Unix. A single blocked native
handshake followed by a working WebSocket retains normal MSS. Later automatic
MSS hints require small-record progress followed by a stalled large write or
partial large record, carried by private typed timeout payloads. Hints expire
after 30 seconds and are shared by clones. DNS, connect, idle, ACK and
session-lifetime timeouts leave the hint untouched. `reduce_mss_after_stall()`
records an external path-MTU stall. `ConnectionInfo::reduced_mss_reason` emits
`MssReason::{ExplicitStall, TlsHandshakeStall, WriteStall, RecordStall}`.
`ConnectionInfo::reduced_mss_value` reports the applied MSS.
Linux applies it before connect, shrinking the relay certificate flight. macOS
applies it after connect for outgoing data and relies on relay-side TCP MTU
probing for the certificate flight. Windows skips client MSS recovery rungs and
also relies on relay-side TCP MTU probing.
The Linux server enables `net.ipv4.tcp_mtu_probing=2` through the deployment
network script, covering its IPv4 and IPv6 sending paths.

### Authorization and negotiation

Both `StreamRequest.relay` and `Accept.relay` must be true. An older peer
omitting these fields continues over UDP. `Relay` control messages always
use the original authorized Tailscale TCP connection. Session ID and a
monotonically increasing nonzero attempt number scope each negotiation.
Stale or mismatched attempts are ignored.

The viewer sends `Request`. The host obtains a new grant and generates
fresh session keys. `Offer` contains a bounded serialized payload with the
session, attempt, endpoint, viewer attachment and session keys. The host
keeps its own attachment. The viewer checks its locally configured endpoint
against the offer. Each attachment has independent single-use tickets for
its role's priority and video lanes. Each attempt needs fresh tickets and
keys. Capability and key debug formatting is redacted.

After both lanes complete end-to-end key confirmation, the viewer sends
`Ready`. The host sends `Commit`, the viewer activates and replies
`Committed`, and the host activates. `Abort` resets the current attempt.
Negotiation has a six-second application deadline. Failed setup attempts cool
down for two seconds. Active failures wait two seconds with older peers and
100 ms with `media_path_policy` negotiated.
Three failures increase the cooldown to thirty seconds.
A single cancellable grant worker prevents preparation work accumulating.

UDP reassessment with an older peer uses `UdpProbe { first, kbps }`,
`UdpProbeResult { first, received, span_us }`, `Direct` and `DirectReady`,
with its original sixty-second dwell, one-second padding, 50 Mbps ceiling
and two-second handoff cooldown.

With `media_path_policy` negotiated, `UdpProbeSized { first, kbps,
datagram_size }` accepts 2,000–1,250,000 kbps and 576–1,200-byte datagrams.
The host sizes it from 110% of actual relay delivery, capped at 125% of the
request.
The receiver responds with `UdpProbeReady { first }`. After 100 ms settle,
padding ramps from 25% to 100% over 200 ms and holds for 400 ms. Both peers
round `kbps × 525 / 8 / (datagram_size + 80)` packets to whole sixteen-packet
trains. Scheduling slack may extend transmission by 250 ms. Sized train
identifiers occupy a wholly reserved range below `0x8000`. The existing
result shape counts every unique position and measures first-to-last arrival.
Its report window is two seconds from first arrival, with a three-second
host expiry. `UdpProbeCancel { first }` cancels a current test on loss or
relay pressure. Media and padding share the measured congestion budget.
Qualification and retry numbers are specified in ENGINE.md.

`Pause` withdraws a preparation trigger before an offer. The host can retain
the prepared grant for at most twenty seconds within its lifetime and reuse
it with a new attempt number. Active grant renewal retains `Renew`.
`Pause`, sized probes, readiness and cancellation controls require negotiation.
Host `Report.udp_damage` is an optional boolean, omitted when false and
emitted only under this capability. It indicates queue-free damage surviving
an actual rate reduction or confirmed policing. A reduced budget by itself
supplies no such evidence.

### Negotiated path controls

Control kind 9 is `Path { session, action }`, carried only over the original
authorized Tailscale TCP connection when both request and accept set
`media_path_policy`. Session mismatches and actions for the other role are
ignored. The capability works independently of public-relay opt-out.
Missing capabilities preserve the 6.0.0 media timers, fallback triggers,
controller behavior and held-input cleanup in either peer role. Local path
indicators and coalesced notices remain available with older peers because
they describe the transport already carrying media and require no wire change.

- `MtuProbe { serial }` announces a host size test. Three rounds 100 ms apart
  send existing kind-16 Probe datagrams at 1,200, 1,000, 800 and 576 bytes.
  `train` equals `serial` with its high bit set, `count` is 12 and `index`
  is `size_index * 3 + round`. These positions are consumed separately from
  ordinary throughput probes and relay reassessment.
- `MtuResult { serial, received }` is the viewer's response after 600 ms.
  `received` is four unique-position counts in size order, each from zero
  through three. The viewer retains early UDP positions for the next serial
  for up to one second, applying them after its TCP announcement. The host
  accepts only the pending serial after sending all
  three rounds. A smaller size qualifies with two or three deliveries and
  zero deliveries at every larger size. Tests repeat every ten seconds.
- `MtuApplied { datagram_size }` tells the viewer the selected size for input
  batching and path diagnosis. Sizes outside 576–1,200 are ignored. Existing
  per-frame video shard lengths remain authoritative for reassembly. Audio
  initially fit 1,000 bytes and use shorter self-describing PCM frames only
  after a smaller MTU is measured, down to the 576-byte floor including parity.
  Relay audio retains the 1,000-byte framing independently of UDP MTU.
  Audio sequence numbers and parity survive a size change. Microphone frames
  retain their existing size below the floor.

`PathChanged` is a local stream-session event, with no new on-wire user-facing
reason strings. Environment and carrier diagnostics can extend the local
state without changing existing control message meanings.

### Framing and cryptography

Outer TLS application records use `u32 big-endian length | record`, with
at most 16 KiB per record. WebSocket wraps exactly one complete length-prefixed
record in each binary message. Client frames are masked and server frames
are unmasked. Fragmented binary messages, ping/pong and close are supported.
Extensions and compression are disabled. HTTP headers have an 8 KiB ceiling
and 32-header parse bound. A WebSocket message is bounded to 16 KiB plus the
four-byte length, including fragments. Both carriers use the same admission,
durable encrypted-byte quota, queue backpressure and record/stall deadlines.
An upgraded relay rejection is a length-prefixed one-byte zero record, which
older clients already reject. It is sent only when existing credit can deliver
it. Rejections before TLS credit is available close the socket. The grant response contains a random rendezvous
ID, four independent lane tickets, an attachment expiry and session limits.
An attach request binds the rendezvous ID, role, lane and corresponding
ticket. The daemon pairs sockets and forwards bounded opaque records.

Four independent random 256-bit base keys cover both directions on both
lanes. RFC 5869 HKDF-SHA256 derives traffic keys with the rendezvous ID as
salt and authenticated context as expansion info. ChaCha20-Poly1305
protects each application record. Protocol version, rendezvous ID,
generation, lane, direction and a strict monotonically increasing counter
bind records to their context. Nonces use a zero prefix and 64-bit counter.
The first encrypted record confirms possession of the keys on each lane.
TLS termination at the relay leaves the inner records encrypted.

The video lane transfers complete encoded frames with frame number,
keyframe/recovery flags and host delay. It bypasses UDP reassembly and FEC.
A partially sent frame is completed or the attempt closes. Whole unsent
frames may be discarded under backpressure. End-to-end frame acknowledgments
bound stalls even after TCP accepts bytes.

The priority lane carries the existing datagram payloads for sound,
microphone, input, input acknowledgments, gamepads, feedback and timing.
Authenticated serialized control shares that lane up to 16,359 bytes.
Cursor and terminal messages keep the original authorized TCP path. Relay
negotiation, clipboard and service requests retain Tailscale control.

### Bounds, fallback and privacy

Default client limits are an 8 MiB complete frame, one queued outgoing
frame plus one in flight, 256 KiB queued priority bytes, and 9 MiB delivered
event bytes. Setup defaults to ten seconds at the transport layer. Frame
and send deadlines default to 750 ms. Video ACKs use that lane's measured
RTT plus four times its variation, bounded between the stall deadline and
five seconds. Peer idle defaults to thirty seconds. With media path policy negotiated, priority queue exhaustion resets routing
to UDP and permits a bounded fresh relay attempt. Older peers retain session
teardown on exhaustion. A closed attempt invalidates queued events. Session media
watchdogs remain independent of control keepalives.

The viewer requests recovery after 250 ms with no UDP arrival, after 700 ms
without a complete encoded picture, or after a trailing window establishes
UDP damage or busy bitrate limitation. The window needs at least 800 ms of
samples. Complete encoded frames suppress transport recovery for decoder-only
stalls. Video grace allows at least two frame intervals. Damage must affect at least 25% of sampled time, or three lost frames
must account for at least 10% of delivered-plus-lost frames with 10% mean raw
loss and repeated damage spanning 250 ms. Damage remains fresh for 250 ms.
Busy video must
meet the reduced-budget gate for 75%. Busy useful video below 60% of request
also qualifies when at least 75% of the window shows that deficit and mean
raw loss is at least 10%, accounting for high FEC cost. Repaired loss that
preserves requested quality keeps UDP.
Failed attempts restore UDP. Established routes retry after 100 ms, and
setup failures retain a two-second cooldown. Three failures
retain the thirty-second circuit breaker. Grant renewals also wait 100 ms.
The six-second application setup deadline and independent session media and
input watchdogs continue to apply. Full policy and the pre-change code audit
are in ENGINE.md.

Daemon defaults bound admission to four sessions globally and two per
creator source key. IPv6 keys cover /64, while mapped/well-known translated
IPv4 keys cover one IPv4 address. Defaults also allow 24 connections globally,
8 per key and 120 accepts per minute globally, 30 per key. The 256-entry rate
table evicts the oldest window when full. Per-key refusals consume no global
accept credit. A /48 holder can cycle 65,536 /64 keys, evict per-key rate windows
and consume the global accept allowance. A campus sharing one /64 also shares
its eight connections and two sessions. The global 120 accepts/minute,
24 connections, four sessions and byte quotas still bound total daemon load.
Decoy/scanner responses increment the periodic `http_responses`
counter and consume no per-event diagnostic budget. Grants have a 60-second attachment window, 900-second session lifetime
and 512 MiB per session. The CLI defaults to a 10 GiB monthly encrypted TCP
ingress-plus-egress reservation budget. Operators can override bounded
limits. A locked persistent ledger reserves byte leases and fsyncs them
before I/O. Missing or corrupt state fails closed. Cloud billing includes
additional headers and retransmissions, so this ledger alone cannot
establish the provider's billed transfer.

The relay observes public IP addresses, timing, traffic volume and
rendezvous metadata. Only the endpoints hold the inner session keys.
The viewer turns it on in **Settings → Stream relay → Recover automatically
through your Latch relay**. Host policy is `[relay]` in `host.toml`,
applied when the background service starts.

Graviola requires AES, PCLMULQDQ, BMI1, ADX, AVX and AVX2 on x86-64, or
NEON, AES, PMULL and SHA2 on AArch64. Configuration and cryptographic entry
points check these features before enabling relay support. Direct UDP and
codec hardware requirements remain separate constraints. There is no
default endpoint.
Field and scale validation are distinct from protocol conformance.
[Relay implementation](../crates/relay/README.md) ·
[Deployment](../deploy/relay-tcp/README.md)

## Network environment and anonymous HTTP probe

The configured relay hostname optionally serves plain HTTP on port 80.
`GET /netenv/probe` returns `204 No Content`, `Content-Length: 0` and
`Cache-Control: no-store`. The client sends Host, Connection and Cache-Control
headers without cookies, credentials, peer capabilities, device IDs or User-Agent.
It follows no redirects. A redirect provides a browser sign-in action. A 404,
timeout or unavailable probe from an older relay produces no warning by itself.
This endpoint is independent of the TLS relay framing and version-1 peer protocol.
Healthy sessions reuse discovery until the network key changes or a relay
connection fails. Confirmed portals retry with 1-to-4-second exponential
backoff. The first portal observation and first open result from a new discovery
round take effect immediately. After open has been observed on the current
network key, re-entry requires two consecutive redirect observations from
separate rounds. A returning portal adds one discovery round under the existing
backoff and discovery deadlines. Cached reads and partial unknown results
cannot confirm re-entry. Alternating redirect/open results clear the banner
once and preserve backoff. Relay failures refresh discovery within two seconds.
Incomplete PAC/WPAD results retain the prior proxy. After 60 seconds without a
successful verified connection through a retained proxy, new opens force direct
first, then try that proxy under the shared deadline. Successful proxy opens
restart the retention timer, including grants, renewals and attachment lanes.
The timer starts with the first incomplete result. Successful discovery replaces
the settings immediately. Monotonic clocks can
count system sleep differently, which can change ordering while retaining the
proxy fallback. Opening sign-in or returning to the app rechecks promptly.
Delivered media clears the portal banner. Waiting before media ends three
minutes after portal detection, and the normal media-stall deadline remains
active once pictures flow. Browser sign-in actions reject loopback and
unspecified IPs, localhost and its subdomains while allowing private portal
addresses.

`GET /.well-known/acme-challenge/<token>` serves a bounded regular file from
`WEBROOT/.well-known/acme-challenge`. Tokens use ASCII letters, digits, hyphens
and underscores, at most 128 bytes. Bodies are at most 4096 bytes. Other requests
get an empty 404. The listener permits eight concurrent requests, 4096 request
bytes and two seconds per connection. Normal admissions have global 120/minute
and per-source 30/minute caps, using the port-443 IPv4 /32 and IPv6 /64 keys.
Two request slots and 16 challenge admissions per minute form an ACME-only
reserve for existing challenge files under ordinary traffic. Missing files use
ordinary credit. Headers expire after 1.5 seconds from acceptance, allowing
300 ms one-way request delivery on a 600 ms RTT path plus a one-second initial
retransmission delay. Arriving bytes never extend the deadline. A source holds
at most one idle request and two total pending requests. Under slot pressure,
the oldest incomplete header yields to a new arrival. Completed responses keep
their slots. Once ordinary global or source admission credits are exhausted,
incomplete headers get a 250 ms grace for ACME classification. Idle requests
cannot occupy the two reserved slots. These bounds reduce ordinary-traffic starvation and cannot guarantee
availability under deliberate resource exhaustion. Monitor renewal failures and
certificate expiry. Accept errors log once and back off for one second while
port 443 continues.
It records no request addresses or paths.

Discovered proxy settings allow direct native TLS followed by direct HTTPS
WebSocket, then those carriers through HTTP CONNECT. A proxy-only result tries
the proxy first. Explicit relay-library `ClientConfig::proxy` callers retain
their authoritative proxy behavior. A verified winning carrier/route is reused
for 30 seconds and invalidates on route-source changes. Each cold carrier ladder
has a two-second window, native gets at most 750 ms, and WebSocket uses the
remaining time. Two silent TLS handshakes permit fresh 1200- and 512-byte MSS
probes on Unix, bounded to an additional 500 ms. Each failed socket supplies its
applied MSS, so concurrent default-MSS failures each choose 1200. Refusals,
resets, policy denials and Windows skip these rungs. A single blocked native ALPN leaves the
working WebSocket path's MSS alone. All route/carrier discovery shares a hard
four-second deadline and the existing ten-second setup deadline including DNS
and the grant response. The session's six-second relay negotiation window and
existing retry backoff still apply. Certificate or CONNECT-authentication errors
stop that ladder immediately.

CONNECT contains only the relay hostname/port and optional OS/environment Basic
proxy authorization. Relay grants and attachment capabilities are written only
inside hostname-verified TLS after a successful CONNECT. Plain HTTP forwarding
is unsupported. No stream/control fields change, so 6.0.0 peers and the deployed
relay remain compatible.

Host-local portal, CONNECT-refusal and TLS-interception diagnoses use existing
version-1 `Notice { kind: "network", message }` frames. Their fixed text begins
"The host's network" and contains no portal URL, issuer details or browser
action. Full details stay in the host log. Version 6.0.0 viewers already accept
arbitrary Notice kinds and display their plain text. This adds no wire field or
negotiated capability. Viewer-local portal URLs stay in the local `Event::Network`
diagnosis surface. Certificate substitution takes diagnostic priority over a
CONNECT refusal encountered on an earlier route.
