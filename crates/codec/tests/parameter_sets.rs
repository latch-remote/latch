use latch_codec::bitstream::{low_delay, parameter_set_pass_throughs, Format};

// Isolate the process counter from the mutation tests in the library.
#[test]
fn counts_rejected_units_even_when_the_warning_is_suppressed() {
    let rejected = [0, 0, 1, 0x67, 0, 0, 1, 0x67];
    let slice = [0, 0, 1, 0x65, 1];
    assert_eq!(low_delay(&slice, Format::H264).as_ref(), slice);
    assert_eq!(parameter_set_pass_throughs(), 0);
    for expected in 1..=2 {
        assert_eq!(low_delay(&rejected, Format::H264).as_ref(), rejected);
        assert_eq!(parameter_set_pass_throughs(), expected);
    }
}
