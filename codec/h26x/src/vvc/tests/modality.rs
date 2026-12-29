use super::*;
use crate::VvcModalityType::{self, Infrared, Ultraviolet, Unspecified, Visible};

// H.274 V4 §8.34.1: exponent then mantissa, 780 nm through 1 mm.
const INFRARED: &[u8] = &[218, 5, 0x45, 0x33, 0x0c, 0x60, 1, 0x80];
const CANCEL: &[u8] = &[218, 1, 0xc0, 0x80];

fn value(messages: &VvcSeiMessages) -> Option<VvcModalityInfo> {
    let VvcSeiPayload::ModalityInfo(v) = codec(messages, 0) else {
        panic!("missing modality")
    };
    v
}

fn payload(kind: VvcModalityType, lo: (u8, u16), hi: (u8, u16)) -> [u8; 5] {
    let [a, b] = ((u16::from(lo.0) << 11) | lo.1).to_be_bytes();
    let [c, d] = ((u16::from(hi.0) << 11) | hi.1).to_be_bytes();
    [1 | (u8::from(kind) << 1), a, b, c, d]
}

fn info(body: &[u8]) -> VvcModalityInfo {
    value(&valid(Prefix, &frame_then_transfer(218, body)).0).unwrap()
}

#[test]
fn modality_wire_fields_spectrum_and_prefix_indication() {
    let (mi, tree) = valid(Prefix, INFRARED);
    let v = value(&mi).unwrap();
    assert_eq!(mi.messages[0].interpreted_bits, 40);
    assert!(v.mi_modality_info_persistence_flag);
    assert_eq!(v.mi_modality_type, Infrared);
    assert!(v.ignores_vui_colour());
    let range = v.spectrum.unwrap();
    assert_eq!(range.min_femtometres(), Some(780_000_000));
    assert_eq!(range.max_femtometres(), Some(1_000_000_000_000));
    for (name, byte, bit, width) in [
        ("mi_modality_info_cancel_flag", 2, 0, 1),
        ("mi_modality_info_persistence_flag", 2, 1, 1),
        ("mi_modality_type", 2, 2, 5),
        ("mi_spectrum_range_present_flag", 2, 7, 1),
        ("spectrum.mi_min_wavelength_exponent_plus15", 3, 0, 5),
        ("spectrum.mi_min_wavelength_mantissa", 3, 5, 11),
        ("spectrum.mi_max_wavelength_exponent_plus15", 5, 0, 5),
        ("spectrum.mi_max_wavelength_mantissa", 5, 5, 11),
    ] {
        let n = node(&tree, name);
        assert_eq!(n.span.start, BitPos::new(byte, bit));
        assert_eq!(n.span.effective_bits, width);
        assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
    }
    for bits in 1..=40 {
        check_prefix(
            218,
            &INFRARED[2..7],
            bits,
            matches!(bits, 1 | 2 | 7 | 8 | 13 | 24 | 29 | 40),
        );
    }
    assert_eq!(value(&valid(Prefix, CANCEL).0), None);
    assert_eq!(valid(Suffix, INFRARED).0.messages[0].data, SeiData::Opaque);
    let (m, tree) = valid(Prefix, &[218, 5, 1, 0, 0, 3, 1, 2, 0x80]);
    let upper = value(&m).unwrap().spectrum.unwrap();
    assert_eq!(upper.min_femtometres(), None);
    assert_eq!(upper.max_femtometres(), Some(258));
    assert_eq!(tree.ebsp_escapes, [5]);
    let n = node(&tree, "spectrum.mi_max_wavelength_mantissa");
    assert_eq!(n.span.start, BitPos::new(6, 5));
    assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
}

#[test]
fn modality_intersection_is_inclusive_exact_and_handles_unspecified_endpoints() {
    for (kind, lo, hi) in [
        (Visible, (38, 7), (78, 7)),
        (Infrared, (78, 7), (1, 12)),
        (Ultraviolet, (1, 6), (38, 7)),
    ] {
        let (l, e) = lo;
        let (h, f) = hi;
        let v = info(&payload(kind, (f, h), (f, h)));
        assert_eq!(v.ignores_vui_colour(), kind != Visible);
        info(&payload(kind, (e, l), (e, l)));
        info(&payload(kind, (0, 1), (31, 2047)));
        info(&payload(kind, (31, 0), (0, 0)));
        malformed_field(
            218,
            &payload(kind, (f, h + 1), (0, 0)),
            "spectrum.mi_min_wavelength_mantissa",
            false,
        );
        malformed_field(
            218,
            &payload(kind, (0, 0), (e - 1, 10 * l - 1)),
            "spectrum.mi_max_wavelength_mantissa",
            false,
        );
    }
    info(&payload(Unspecified, (31, 1), (30, 10)));
    malformed_field(
        218,
        &payload(Unspecified, (31, 1), (30, 9)),
        "spectrum.mi_max_wavelength_mantissa",
        false,
    );
    let reserved = info(&payload(VvcModalityType::Reserved(31), (31, 2047), (0, 1)));
    assert!(reserved.ignored());
    assert_eq!(
        reserved.spectrum.unwrap().min_femtometres(),
        Some(2047 * 10u128.pow(31))
    );
    assert!(!reserved.ignores_vui_colour());
    assert!(VvcModalityType::try_from(32).is_err());
    malformed_field(
        218,
        &INFRARED[2..6],
        "spectrum.mi_max_wavelength_mantissa",
        true,
    );
}

#[test]
fn modality_vtm24_extensions_do_not_select_a_different_syntax() {
    // VTM 24 alternates the order of the 5- and 11-bit fields relative
    // to §8.34.1 and appends ue(0). Interpret the bytes as published.
    let v = info(&[0x42, 0xc0]);
    assert_eq!(v.mi_modality_type, Visible);
    assert_eq!(v.spectrum, None);
    let v = info(&[7, 0, 0x26, 0x2f, 0x86, 0xc0]);
    assert_eq!(v.mi_modality_type, Ultraviolet);
    let range = v.spectrum.unwrap();
    assert_eq!(range.min_femtometres(), Some(38));
    assert_eq!(range.max_femtometres(), Some(192_600_000));
    malformed_field(
        218,
        &[0x45, 0x61, 0x86, 0, 0x2c, 0xc0],
        "spectrum.mi_min_wavelength_mantissa",
        false,
    );
}

#[test]
fn modality_nested_and_omitted_offsets_still_report_valid_updates() {
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let at = raw.len() as u32 + 5;
    raw.extend([133, 8, 0x30]);
    raw.extend(&INFRARED[..7]);
    raw.extend(CANCEL);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let updates: Vec<_> = sei
        .layer_payloads(0)
        .filter_map(|(h, o, ..)| Some((o, sei.modality_at(h, o)?)))
        .collect();
    assert_eq!(
        updates,
        [
            (at, VvcDisplayUpdate::Signalled(info(&INFRARED[2..7]))),
            (at + 7, VvcDisplayUpdate::Cancelled)
        ]
    );
}
