//! H.274 §§7.3 and 8.6.2. Frame-packing restrictions and CLVS identity.
use super::{buffering::Readers, sei_declarations::nested, *};

// VTM 24.0 --SEIFramePacking=1 --SEIFramePackingType=5
// --SEIFramePackingInterpretation=1. The first frame is constituent 1.
const TEMPORAL: &[u8] = &[45, 4, 0x82, 0x81, 0, 2];
const CANCEL: &[u8] = &[45, 1, 0xd0];

#[test]
fn non_packed_vui_checks_direct_nested_and_omitted_frame_packing() {
    let mut units = vtm()[..7].to_vec();
    let sps = units[1].clone();
    let with_vui =
        |byte| VvcNalUnit::try_new(sps.header(), sequence::with_vui(&sps, 897, &[byte])).unwrap();
    let mut readers = Readers::default();
    units.insert(5, prefix(0, TEMPORAL.to_vec()));
    readers.picture(&units, None); // no VUI
    units[1] = with_vui(0);
    readers.picture(&units, None);
    units[1] = with_vui(0x20);
    for message in [TEMPORAL, CANCEL] {
        for payload in [message.to_vec(), nested(message)] {
            for skip in [0, 4096] {
                let mut bytes = [42, 1, 0x55].repeat(skip);
                bytes.extend(&payload);
                units[5] = prefix(0, bytes);
                readers.picture(&units, Some(5));
            }
        }
    }
    // Invalid optional syntax and ignored declarations do not update
    // display state. Payload 45 is reserved in suffix SEI NAL units.
    for payload in [
        &[45, 0][..],
        &[45, 3, 0, 0x80, 0xf0],
        &[45, 4, 0x82, 0x83, 0, 2],
    ] {
        units[5] = prefix(0, payload.to_vec());
        readers.picture(&units, None);
    }
    units.remove(5);
    units.push(nal(VvcNaluType::SuffixSeiNut, &[45, 1, 0xd0, 0x80]));
    readers.picture(&units, None);
}

#[test]
fn a_nested_announcement_checks_its_real_sps_even_before_layer_extraction() {
    let mut units = first(SEPARATE, 15);
    units[9] = VvcNalUnit::try_new(
        units[9].header(),
        sequence::with_vui(&units[9], 898, &[0x20]),
    )
    .unwrap();
    // Only layer 3 forbids frame packing. The carrier is on layer 0.
    let mut base = nested(TEMPORAL);
    base[2] = 0x18;
    units.insert(7, prefix(0, base));
    assert!(physical(units.clone()).is_ok());
    units[7] = prefix(0, nested(TEMPORAL));
    assert_eq!(physical(units).err(), Some(7));
}

#[test]
fn cancellation_does_not_release_either_self_contained_flag_within_the_clvs() {
    let stream = first(include_bytes!("../../../../tests/vtm-atc-ccv.vvc"), 11);
    for flags in [0, 0x10, 0x08, 0x04, 0x0c] {
        let mut readers = Readers::default();
        let mut idr = stream[..7].to_vec();
        idr[2] = prefix(0, TEMPORAL.to_vec());
        readers.picture(&idr, None);
        let mut next = stream[7..9].to_vec();
        next.insert(0, prefix(0, CANCEL.to_vec()));
        readers.picture(&next, None);
        let mut last = stream[9..].to_vec();
        let mut message = TEMPORAL.to_vec();
        message[4] = flags;
        last.insert(0, prefix(0, nested(&message)));
        readers.picture(&last, (flags & 0x0c != 0).then_some(0));
        idr[2] = prefix(0, message);
        readers.picture(&idr, None);
    }
}

#[test]
fn intersecting_subpictures_must_agree_on_self_containment() {
    let nals = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 10);
    let restricted = |id, flags| vec![133, 8, 0x5a, id, 45, 4, 0x82, 0x81, flags, 2];
    let mut idr = nals[..6].to_vec();
    idr.insert(2, prefix(0, restricted(0xe0, 0)));
    for (body, expected) in [
        (restricted(0x60, 4), None),              // disjoint subpicture 1
        (restricted(0xe0, 4), Some(0)),           // same subpicture 3
        (vec![45, 4, 0x82, 0x81, 8, 2], Some(0)), // whole picture
    ] {
        let mut readers = Readers::default();
        readers.picture(&idr, None);
        let mut later = nals[6..].to_vec();
        later.insert(0, prefix(0, body));
        readers.picture(&later, expected);
    }
}
