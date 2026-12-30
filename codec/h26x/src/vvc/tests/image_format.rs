//! H.274 V4 §8.40 and H.266 D.2.1, D.9.2. URI and mixed-type bytes
//! below are VTM 24.0 --SEIIfmEnabled prefix messages with trailing bits.
use super::*;
use crate::{
    VvcIccSpecification, VvcIccVersion, VvcImageFormatRef, VvcImageFormatSummary,
    VvcImageMetadataData::*, VvcImageMetadataType,
};
use wire_codec::{BitWrite, MsbBitWriter};

const URI: &[u8] = b"\xe3\x1e\x65\x80urn:example:blue%20sky#view\0\x80";
const CARRIER: &str = "payloads[0].ifm_data_payload_byte";
const URL: &str = "payloads[0].ifm_data_uri";

fn info(m: &VvcSeiMessages) -> VvcImageFormatMetadata {
    let VvcSeiPayload::ImageFormatMetadata(Some(info)) = codec(m, 0) else {
        panic!("missing IFM")
    };
    info
}

fn head(count: u64) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap();
    b.write_ue(count - 1).unwrap();
    b
}

fn inline(b: &mut MsbBitWriter, kind: u64, bytes: &[u8]) {
    b.write_ue(kind).unwrap();
    b.write_bit(false);
    b.write_ue((bytes.len() - 1) as u64).unwrap();
    b.byte_align_zero();
    b.write_bytes(bytes).unwrap();
}

fn single(kind: u64, bytes: &[u8]) -> Vec<u8> {
    let mut b = head(1);
    inline(&mut b, kind, bytes);
    b.into_vec()
}

#[test]
fn image_format_vtm24_uri_positions_and_d9_string_boundaries() {
    let (m, tree) = valid(Prefix, URI);
    let t = info(&m);
    assert_eq!(m.messages[0].interpreted_bits, 240);
    assert_eq!(
        t.summary(),
        VvcImageFormatSummary {
            persistent: true,
            count: 1,
            reserved: 0,
            omitted: false
        }
    );
    assert_eq!(t.payloads[0].ifm_type_id, VvcImageMetadataType::Xmp);
    assert_eq!(t.payloads[0].data(), Uri("urn:example:blue%20sky#view"));
    assert!(!format!("{t:?}").contains("blue"));
    for (name, byte, bit, width) in [
        ("ifm_cancel_flag", 2, 0, 1),
        ("ifm_persistence_flag", 2, 1, 1),
        ("ifm_num_metadata_payloads_minus1", 2, 2, 1),
        ("payloads[0].ifm_type_id", 2, 3, 5),
        ("payloads[0].ifm_uri_present_flag", 3, 0, 1),
        ("payloads[0].alignment[0].ifm_bit_equal_to_zero_b", 3, 1, 1),
        ("payloads[0].alignment[6].ifm_bit_equal_to_zero_b", 3, 7, 1),
        (URL, 4, 0, 224),
    ] {
        let field = node(&tree, name);
        assert_eq!(field.span.start, BitPos::new(byte, bit));
        assert_eq!(field.span.effective_bits, width);
        assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    }
    for bits in [1, 2, 3, 4, 7, 8, 9, 12, 16, 17, 24, 232, 239, 240] {
        check_prefix(227, &URI[2..32], bits, matches!(bits,1..=3|8..=16|240));
    }
    assert_eq!(valid(Suffix, URI).0.messages[0].data, SeiData::Opaque);
    let cancel = valid(Prefix, &[227, 1, 0xc0, 128]).0;
    assert_eq!(
        cancel.image_format_at(cancel.messages[0].header, 2),
        Some(VvcImageFormatRef::Cancelled)
    );
}

#[test]
fn image_format_icc_versions_are_computed_from_original_bytes_with_escapes() {
    use VvcIccSpecification::*;
    for (major, minor, spec) in [
        (4, 2, Iso15076Part1),
        (4, 3, Iso15076Part1),
        (4, 4, Iso15076Part1),
        (5, 0, Iso20677),
        (4, 5, Unspecified),
        (255, 15, Unspecified),
    ] {
        let fields = [0, 0, 1, 1, 2, 3, 4, 5, major, minor << 4 | 15];
        let body = single(5, &fields);
        let raw = frame_then_transfer(227, &body);
        let (m, tree) = valid(Prefix, &raw);
        let t = info(&m);
        assert_eq!(t.payloads[0].data(), Inline(&fields));
        let version = t.payloads[0].icc_version().unwrap();
        assert_eq!(version, VvcIccVersion { major, minor });
        assert_eq!(version.specification(), spec);
        let n = node(&tree, CARRIER);
        assert_eq!(n.span.byte_range(), 4..15);
        assert!(tree.coverage_map().is_opaque(n.id));
        assert_eq!(n.span.effective_bits, 80);
        assert_eq!(&tree.ebsp_escapes[..], &[6]);
        assert_eq!(tree.node_at_bit(BitPos::new(12, 0)), BitHit::Node(n.id));
        assert_eq!(raw[13], major);
        for (name, value) in [
            ("payloads[0].icc_major_ver", major),
            ("payloads[0].icc_minor_ver", minor),
        ] {
            let v = node(&tree, name);
            assert_eq!(v.span.effective_bits, 0);
            assert_eq!(v.value, SyntaxValue::UInt(value.into()));
        }
    }
    let body = single(5, &[1; 10]);
    for bits in 9..=96 {
        check_prefix(227, &body, bits, bits == 9 || (bits >= 16 && bits % 8 == 0));
    }
    let icc_uri = info(&valid(Prefix, &frame_then_transfer(227, b"\x66\x80urn:x:\0")).0);
    assert_eq!(icc_uri.payloads[0].icc_version(), None);
}

#[test]
fn image_format_explicit_limits_and_each_alignment_bit_are_checked() {
    let mut b = head(64);
    for i in 0..64 {
        inline(&mut b, i, &[0x42; 10]);
    }
    let t = info(&valid(Prefix, &frame_then_transfer(227, &b.into_vec())).0);
    assert_eq!((t.summary().count, t.summary().reserved), (64, 57));
    for (i, p) in t.payloads.iter().enumerate() {
        assert_eq!(u8::from(p.ifm_type_id), i as u8);
        assert_eq!(p.ifm_type_id.ignored(), i > 6);
        assert_eq!(p.data(), Inline(&[0x42; 10]));
    }
    let mixed = b"\xe3\x29\x50\x04\x02urn:example:reserve\0\x3curn:example:tiff\0\x80";
    let t = info(&valid(Prefix, mixed).0);
    assert_eq!(
        t.payloads[0].ifm_type_id,
        VvcImageMetadataType::Reserved(255)
    );
    assert_eq!(t.payloads[1].ifm_type_id, VvcImageMetadataType::TiffEp);
    assert_eq!(t.summary().reserved, 1);
    // Unknown items are still framed as st(v), but their contents
    // cannot invalidate the known item that follows (H.274 §8.40.2).
    let reserved = b"\x50\x04\x02relative\0\x3curn:example:tiff\0";
    let t = info(&valid(Prefix, &frame_then_transfer(227, reserved)).0);
    assert_eq!(t.payloads[0].data(), Uri("relative"));
    assert_eq!(t.payloads[1].data(), Uri("urn:example:tiff"));
    malformed_field(227, b"\x62\x20\xff\0", URL, false);
    malformed_field(227, b"\x62\x20x", URL, true);
    let max = vec![0x55; 131072];
    let t = info(&valid(Prefix, &frame_then_transfer(227, &single(0, &max))).0);
    assert_eq!(t.payloads[0].data(), Inline(&max));
    malformed_field(
        227,
        &head(65).into_vec(),
        "ifm_num_metadata_payloads_minus1",
        false,
    );
    malformed_field(227, &single(256, &[1]), "payloads[0].ifm_type_id", false);
    let mut b = head(1);
    b.write_ue(0).unwrap();
    b.write_bit(false);
    b.write_ue(131072).unwrap();
    let len = "payloads[0].ifm_payload_len_minus1";
    malformed_field(227, &b.into_vec(), len, false);
    malformed_field(227, &single(5, &[1; 9]), len, false);
    malformed_field(227, &single(5, &[1; 10])[..11], CARRIER, true);
    // VTM 24.0 omits alignment a. This 17-octet example begins with
    // a one where H.274 V4 requires the first of six zero bits.
    malformed_field(
        227,
        &[0x66, 4, 0x60, 0],
        "payloads[0].alignment[0].ifm_bit_equal_to_zero_a",
        false,
    );
    malformed_field(
        227,
        &[0x65, 0x81, 0],
        "payloads[0].alignment[6].ifm_bit_equal_to_zero_b",
        false,
    );
    let corrected = single(5, &[0x80; 17]);
    let (_, tree) = valid(Prefix, &frame_then_transfer(227, &corrected));
    assert_eq!(node(&tree, CARRIER).span.byte_range(), 5..22);
}

#[test]
fn image_format_uris_keep_original_octets_and_validate_even_after_omission() {
    for bad in [
        b"\0".as_slice(),
        b"relative\0",
        b"http://[\0",
        b"x:bad%2g\0",
        b"urn:\xff\0",
        b"http://u x\0",
    ] {
        malformed_field(227, &[&[0x65, 0x80][..], bad].concat(), URL, false);
    }
    malformed_field(227, b"\x65\x80urn:n", URL, true);
    let mut large = b"\x65\x80urn:".to_vec();
    let budget = MAX_SEI_DETAIL_HEAP_BYTES - size_of::<crate::VvcImageMetadataPayload>();
    large.resize(2 + budget, b'x');
    large.push(0);
    let m = plain(Prefix, &frame_then_transfer(227, &large)).unwrap();
    assert_eq!(detail_bytes(&m.messages[0].data), MAX_SEI_DETAIL_HEAP_BYTES);
    assert!(!info(&m).summary().omitted);
    large.pop();
    large.extend(b"#fragment\0");
    let (m, tree) = valid(Prefix, &frame_then_transfer(227, &large));
    let t = info(&m);
    assert_eq!(t.payloads[0].data(), OmittedUri((large.len() - 3) as u32));
    assert!(t.summary().omitted);
    assert!(matches!(
        node(&tree, URL).value,
        SyntaxValue::BytesRange { .. }
    ));
    large.pop();
    large.extend(b"%g0\0");
    malformed_field(227, &large, URL, false);
    large.truncate(large.len() - 4);
    malformed_field(227, &large, URL, true);
}

#[test]
fn image_format_keeps_icc_version_and_late_payloads_across_budget_boundaries() {
    use crate::VvcDisplayUpdate::{Cancelled, Signalled};
    let mut b = head(5);
    let mut data = vec![0x44; 131072];
    data[8..10].copy_from_slice(&[5, 0x0f]);
    for _ in 0..4 {
        inline(&mut b, 5, &data);
    }
    inline(&mut b, 1, &[0x5a]);
    let body = b.into_vec();
    let m = plain(Prefix, &frame_then_transfer(227, &body)).unwrap();
    assert!(detail_bytes(&m.messages[0].data) <= MAX_SEI_DETAIL_HEAP_BYTES);
    let t = info(&m);
    assert_eq!(t.payloads[3].data(), OmittedInline(131072));
    assert_eq!(
        t.payloads[3].icc_version(),
        Some(VvcIccVersion { major: 5, minor: 0 })
    );
    assert_eq!(t.payloads[4].data(), Inline(&[0x5a]));
    for n in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(n);
        raw.extend([133, 33, 0x30]);
        raw.extend(&URI[..32]);
        raw.extend([227, 1, 0xc0, 128]);
        let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
        let updates: Vec<_> = m
            .layer_payloads(0)
            .filter_map(|(h, offset, mask, _)| {
                Some((offset, mask, m.image_format_at(h, offset)?.update()))
            })
            .collect();
        let start = 3 * n as u32;
        assert_eq!(
            updates,
            [
                (
                    start + 5,
                    u64::MAX,
                    Signalled(VvcImageFormatSummary {
                        persistent: true,
                        count: 1,
                        reserved: 0,
                        omitted: n != 0
                    })
                ),
                (start + 37, 1, Cancelled),
            ]
        );
    }
}
