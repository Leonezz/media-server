//! H.274 §8.26.2 compares complete CTI payloads on a common target.
//! VTM 24.0 shared chroma LUT, ID 0. Values precede emulation prevention.
use super::{buffering::Readers, sei_declarations::nested, *};
const LOCAL: &[u8] = &[
    142, 15, 130, 48, 0, 0, 0, 8, 3, 254, 0, 64, 48, 28, 15, 7, 224,
];
const CANCEL: &[u8] = &[142, 1, 0xe0];

#[test]
fn compare_by_id_including_payload_extensions_and_a_later_omitted_wrapper() {
    let idr = vtm()[..7].to_vec();
    let mut readers = Readers::default();
    for (first, last, ok) in [
        (LOCAL, LOCAL, true),
        (LOCAL, &[142, 1, 0x58], true), // ID 1
        (LOCAL, CANCEL, false),
        (CANCEL, &[142, 1, 0xf0], false), // same ID and cancel, different extension
        (CANCEL, &[142, 1, 0], true),     // invalid syntax supplies no ID
    ] {
        for omitted in [0, 4096] {
            let mut units = idr.clone();
            units.insert(5, prefix(0, first.to_vec()));
            let mut body = [42, 1, 0x59].repeat(omitted);
            body.extend(nested(last));
            units.insert(6, prefix(0, body));
            readers.picture(&units, (!ok).then_some(6));
            readers.picture(&idr, None);
        }
    }
}

#[test]
fn distinct_subpictures_may_use_the_same_id_but_intersections_must_agree() {
    let stream = include_bytes!("../../../../tests/vtm-subpic-id31.vvc");
    let sub3 = [&[133, 2 + LOCAL.len() as u8, 0x5a, 0xe0][..], LOCAL].concat();
    let mut readers = Readers::default();
    for (other, ok) in [
        (&[133, 5, 0x5a, 0x60, 142, 1, 0xe0][..], true),
        (&[133, 5, 0x5a, 0xe0, 142, 1, 0xe0], false),
        (CANCEL, false),
        (LOCAL, true),
    ] {
        let mut units = first(stream, 5);
        units.insert(2, prefix(0, sub3.clone()));
        units.insert(3, prefix(0, other.to_vec()));
        readers.picture(&units, (!ok).then_some(3));
    }
}
