//! Exercise the zbus header decoder used by both the Wayland portal and AccessKit.
#![cfg(target_os = "linux")]

use zbus::message::{Flags, Header};
use zbus::zvariant::{serialized::Context, to_bytes, Endian, Value};

#[test]
fn dbus_header_extensions_preserve_known_flags_and_fields() {
    // D-Bus method call, serial 1, no body. A future field can precede a known one.
    for (flags, extra) in [(0x81u8, false), (1, true), (0x81, true)] {
        let mut fields = Vec::new();
        if extra {
            fields.push((42u8, Value::from(vec![1u32, 2])));
        }
        fields.push((3, Value::from("Start")));
        let data = to_bytes(
            Context::new_dbus(Endian::Little, 0),
            &((b'l', 1u8, flags, 1u8, 0u32, 1u32), fields),
        )
        .unwrap();
        let (header, used) = data.deserialize::<Header<'_>>().unwrap();
        assert_eq!(used, data.len());
        assert!(header.primary().flags().contains(Flags::NoReplyExpected));
        assert_eq!(header.member().unwrap().as_str(), "Start");
    }
}

#[test]
fn known_dbus_fields_still_require_their_declared_type() {
    // The member field must be a string, even after an extension.
    let fields = vec![(42u8, Value::from("extra")), (3, Value::from(7u32))];
    let data = to_bytes(
        Context::new_dbus(Endian::Little, 0),
        &((b'l', 1u8, 0u8, 1u8, 0u32, 1u32), fields),
    )
    .unwrap();
    assert!(data.deserialize::<Header<'_>>().is_err());
}
