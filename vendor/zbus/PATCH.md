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
as before. In `header.rs` it keeps the flag bits that 4.x understands.

The Wayland portal and AccessKit's AT-SPI adapter share this patch. AccessKit
Unix 0.13.1 and AT-SPI 0.22 require zbus 4. Updating only the portal would
leave the screen reader connection on the affected release. The same stack
requires zbus_names 3 and zvariant and zvariant_derive 4. Their maintenance
warnings remain visible in the audit.

Run `cargo test -p latch-engine --test dbus_headers` on Linux to check the
decoder. The advisories workflow separately checks the upstream version
because cargo-audit skips local paths. Remove that step and the Cargo patch
when both dependency paths can use zbus 6.9 or later.
