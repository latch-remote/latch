# D-Bus header extensions

This directory contains the library sources, manifest, README and MIT license
from the crates.io archive of zbus 4.4.0 (SHA-256
`bb97012beadd29e654708a0fdb4c84bc046f537aecfde2c3ee0a9e4b4d48c725`).
The changes are in three files under `src/message`. Two lines in `src/fdo.rs`
also have trailing spaces removed.

[RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724)
describes how a message with an unfamiliar header field or flag can disconnect
a client. This backport follows [zbus 6.9](https://github.com/z-galaxy/zbus/pull/2251)
using the 4.x representation. In `field.rs` and `fields.rs` the decoder reads
each field's complete variant, discards unknown fields and checks known ones
as before. Code zero stays an error, as required by the
[D-Bus header field table](https://dbus.freedesktop.org/doc/dbus-specification.html#message-protocol-header-fields).
In `header.rs` it keeps the flag bits that 4.x understands.

The Wayland portal and AccessKit's AT-SPI adapter share this patch. AccessKit
Unix 0.13.1 and AT-SPI 0.22 require zbus 4. Updating only the portal would
leave the screen reader connection on the affected release. The same stack
requires zbus_names 3 and zvariant and zvariant_derive 4. Their maintenance
warnings remain visible in the audit.

Run `cargo test -p latch-engine --test dbus_headers` on Linux to check the
decoder in both byte orders, including malformed fields. Check that both
consumers still resolve to this copy with
`cargo tree --locked --target x86_64-unknown-linux-gnu -i zbus`.
The advisories workflow separately checks the upstream version
because cargo-audit skips local paths. Remove the zbus entry, its advisory
exception and the Cargo patch when both paths can use zbus 6.9 or later.
