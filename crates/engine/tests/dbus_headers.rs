//! Exercise the zbus header decoder used by both the Wayland portal and AccessKit.
#![cfg(target_os = "linux")]

use zbus::message::{Flags, Header};
use zbus::zvariant::{
    serialized::{Context, Data},
    to_bytes, Endian, Value,
};

fn method_call(endian: Endian, flags: u8, fields: Vec<(u8, Value<'_>)>) -> Data<'static, 'static> {
    let marker = match endian {
        Endian::Little => b'l',
        Endian::Big => b'B',
    };
    // D-Bus method call, serial 1, no body.
    to_bytes(
        Context::new_dbus(endian, 0),
        &((marker, 1u8, flags, 1u8, 0u32, 1u32), fields),
    )
    .unwrap()
}

#[test]
fn dbus_header_extensions_preserve_known_flags_and_fields() {
    for (flags, extra) in [(0x81, false), (1, true), (0x81, true)] {
        let mut fields = Vec::new();
        if extra {
            fields.push((42, Value::from(vec![1u32, 2])));
        }
        fields.push((2, Value::from("org.freedesktop.portal.ScreenCast")));
        fields.push((3, Value::from("Start")));
        let data = method_call(Endian::Little, flags, fields);
        let (header, used) = data.deserialize::<Header<'_>>().unwrap();
        assert_eq!(used, data.len());
        assert_eq!(header.primary().flags(), Flags::NoReplyExpected);
        assert_eq!(
            header.interface().unwrap().as_str(),
            "org.freedesktop.portal.ScreenCast"
        );
        assert_eq!(header.member().unwrap().as_str(), "Start");
    }
}

#[test]
fn extensions_can_surround_known_fields_in_big_endian_headers() {
    let fields = vec![
        (10, Value::from(vec![1u64, 2])),
        (2, Value::from("org.a11y.atspi.Accessible")),
        (255, Value::from("extra")),
        (3, Value::from("GetChildren")),
    ];
    let data = method_call(Endian::Big, 0xff, fields);
    let (header, used) = data.deserialize::<Header<'_>>().unwrap();
    assert_eq!(used, data.len());
    assert_eq!(header.primary().flags().bits(), 0x07);
    assert_eq!(
        header.interface().unwrap().as_str(),
        "org.a11y.atspi.Accessible"
    );
    assert_eq!(header.member().unwrap().as_str(), "GetChildren");
}

#[test]
fn known_dbus_fields_still_require_their_declared_type() {
    // The member field must be a string, even after an extension.
    let fields = vec![(42, Value::from("extra")), (3, Value::from(7u32))];
    let data = method_call(Endian::Little, 0, fields);
    assert!(data.deserialize::<Header<'_>>().is_err());
}

#[test]
fn reserved_field_zero_is_not_an_extension() {
    let fields = vec![(0, Value::from("invalid")), (3, Value::from("Start"))];
    let data = method_call(Endian::Little, 0, fields);
    assert!(data.deserialize::<Header<'_>>().is_err());
}

#[test]
fn a_truncated_extension_is_not_silently_skipped() {
    let fields = vec![(3, Value::from("Start")), (42, Value::from(7u64))];
    let data = method_call(Endian::Little, 0, fields);
    let truncated = data.slice(..data.len() - 1);
    assert!(truncated.deserialize::<Header<'_>>().is_err());
}
