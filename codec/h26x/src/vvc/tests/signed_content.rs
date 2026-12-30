//! H.274 V4 §§8.37.2–4. Independently constructed SEI with VTM 24.0
//! syntax readback. Neither the URI nor the signature denotes a credential.
use super::*;
use crate::{VvcSignatureRange, VvcSignedContentHash, VvcSignedContentMode};
use wire_codec::{BitWrite, MsbBitWriter};

const INIT: &[u8] = b"\xdc\x26\x07\x02\x51\x10\0\0\x03\0\0\x03\0\x04\0\x08\0\0\x03\0\0\x03\0\0\x03\0\x15\xe0urn:example:dsci\0\x80";
const SELECT: &[u8] = b"\xdd\x02\x07\0\x80";
const VERIFY: &[u8] = b"\xde\x09\x07\0\0\x03\0\x02\0\0\x03\x01\xc0\x80";
const UUID: u128 = 0x00000000_0000_4000_8000_000000000001;

fn init(m: &VvcSeiMessages) -> Arc<VvcSignedContentInitialization> {
    let VvcSeiPayload::SignedContentInitialization(value) = codec(m, 0) else {
        panic!("expected DSCI")
    };
    value
}

fn at(tree: &SyntaxTree, name: &str, byte: u32, bit: u8, width: u32) {
    let v = node(tree, name);
    assert_eq!(v.span.start, BitPos::new(byte, bit), "{name}");
    assert_eq!(v.span.effective_bits, width, "{name}");
    assert_eq!(tree.node_at_bit(v.span.start), BitHit::Node(v.id));
}

#[test]
fn vtm_signed_content_is_structural_only_and_has_physical_coordinates() {
    let (m, tree) = valid(Prefix, INIT);
    assert_eq!(m.messages[0].interpreted_bits, 38 * 8);
    let t = init(&m);
    assert_eq!(t.dsci_id, 7);
    assert_eq!(t.dsci_hash_method_type, VvcSignedContentHash::Sha256);
    assert_eq!(
        t.dsci_key_retrieval_mode_idc,
        VvcSignedContentMode::Certificate
    );
    assert_eq!(t.dsci_key_register_idx, Some(7));
    assert_eq!(t.dsci_content_uuid, Some(UUID));
    assert_eq!(t.num_verification_substreams(), 2);
    assert!(t.references(1, 0));
    assert!(!t.references(1, 1) && !t.references(0, 1));
    assert!(!t.references(2, 0));
    assert!(
        t.dsci_vss_implicit_association_mode_flag
            && t.dsci_signed_content_start_flag
            && t.dsci_sei_signing_flag
    );
    assert!(!t.ignored());
    assert_eq!(t.key_source_uri(), Some("urn:example:dsci"));
    assert_eq!(t.key_source_uri_len(), 16);
    assert!(!format!("{t:?}").contains("urn:"));
    assert_eq!(tree.ebsp_escapes.as_slice(), [8, 11, 18, 21, 24]);
    at(&tree, "dsci_key_register_idx", 4, 4, 7);
    at(&tree, "dsci_content_uuid", 5, 4, 128);
    at(&tree, "dsci_num_verification_substreams_minus1", 26, 4, 3);
    at(
        &tree,
        "substreams[1].references[0].dsci_ref_substream_flag",
        26,
        7,
        1,
    );
    at(&tree, "dsci_key_source_uri", 28, 0, 136);
    for place in [Prefix, Suffix] {
        let (m, tree) = valid(place, SELECT);
        assert_eq!(
            codec(&m, 0),
            VvcSeiPayload::SignedContentSelection(VvcSignedContentSelection {
                dscs_id: 7,
                dscs_verification_substream_id: 0
            })
        );
        at(&tree, "dscs_verification_substream_id", 3, 0, 8);
    }
    let (m, tree) = valid(Suffix, VERIFY);
    assert_eq!(
        codec(&m, 0),
        VvcSeiPayload::SignedContentVerification(VvcSignedContentVerification {
            dscv_id: 7,
            dscv_verification_substream_id: 0,
            dscv_signature: VvcSignatureRange { offset: 5, len: 3 },
            dscv_signed_content_end_flag: true
        })
    );
    assert_eq!(m.messages[0].interpreted_bits, 65);
    assert_eq!(tree.ebsp_escapes.as_slice(), [5, 10]);
    at(&tree, "dscv_signature_length_in_octets_minus1", 4, 0, 24);
    at(&tree, "dscv_signature", 8, 0, 24);
    at(&tree, "dscv_signed_content_end_flag", 12, 0, 1);
    assert_eq!(valid(Prefix, VERIFY).0.messages[0].data, SeiData::Opaque);
    assert_eq!(valid(Suffix, INIT).0.messages[0].data, SeiData::Opaque);
}

fn dsci(
    mode: u64,
    register: Option<u64>,
    uuid: bool,
    minus1: u64,
    reference: impl Fn(u64, u64) -> bool,
) -> Vec<u8> {
    let mut w = MsbBitWriter::new();
    w.write_bytes(&[7, 2]).unwrap();
    w.write_ue(mode).unwrap();
    if mode == 1 {
        w.write_bit(register.is_some());
        if let Some(idx) = register {
            w.write_ue(idx).unwrap();
        }
    }
    w.write_bit(uuid);
    if uuid {
        for byte in UUID.to_be_bytes() {
            w.write_bits(8, u64::from(byte)).unwrap();
        }
    }
    w.write_ue(minus1).unwrap();
    if minus1 < 256 {
        for i in 1..=minus1 {
            for j in 0..i {
                w.write_bit(reference(i, j));
            }
        }
    }
    w.write_bits(3, 7).unwrap();
    w.byte_align_zero();
    w.write_bytes(b"urn:example:dsci\0").unwrap();
    w.into_vec()
}

#[test]
fn d9_prefix_must_contain_the_complete_uuid_signature_or_uri() {
    let raw = dsci(1, Some(7), true, 1, |_, _| true);
    for bits in [
        7, 8, 15, 16, 19, 20, 26, 27, 28, 29, 92, 155, 156, 159, 160, 163, 168, 169, 176, 303, 304,
    ] {
        check_prefix(
            220,
            &raw,
            bits,
            matches!(bits, 8 | 16 | 19 | 20 | 27 | 28 | 156 | 159..=168 | 304),
        );
    }
    for bits in [7, 8, 9, 15, 16] {
        check_prefix(221, &SELECT[2..4], bits, bits % 8 == 0);
    }
    for bits in [7, 8, 12, 16, 24, 39, 40, 41, 48, 56, 63, 64, 65, 66, 72] {
        check_prefix(
            222,
            b"\x07\0\0\0\x02\0\0\x01\xc0",
            bits,
            matches!(bits, 8 | 16 | 40 | 64 | 65),
        );
    }
}

#[test]
fn dependency_closure_independence_and_reserved_values() {
    let parsed = |body: &[u8]| init(&plain(Prefix, &frame_then_transfer(220, body)).unwrap());
    let chain = dsci(1, Some(1023), false, 255, |_, _| true);
    let info = parsed(&chain);
    assert_eq!(info.num_verification_substreams(), 256);
    assert_eq!(info.dsci_key_register_idx, Some(1023));
    assert!(info.references(255, 254) && info.references(255, 0));
    let body = dsci(0, None, true, 2, |_, _| false);
    let info = parsed(&body);
    assert_eq!(
        info.dsci_key_retrieval_mode_idc,
        VvcSignedContentMode::TrustRecord
    );
    assert_eq!(info.dsci_content_uuid, Some(UUID));
    assert_eq!(info.dsci_key_register_idx, None);
    assert!(!info.references(2, 1));
    let mut reserved = dsci(1, None, false, 0, |_, _| false);
    for code in [0, 1, 2, 3, 4, 5, 6, 7, 255] {
        reserved[1] = code;
        let t = parsed(&reserved);
        assert_eq!(t.ignored(), code >= 7);
        assert_eq!(t.dsci_hash_method_type, code.into());
    }
    let future = parsed(&dsci(64, None, false, 0, |_, _| false));
    assert_eq!(
        future.dsci_key_retrieval_mode_idc,
        VvcSignedContentMode::Reserved(64)
    );
    assert!(future.ignored());
    malformed_field(
        220,
        &dsci(1, None, true, 2, |i, j| i != 2 || j != 0),
        "substreams[2].references[1].dsci_ref_substream_flag",
        false,
    );
    malformed_field(
        220,
        &dsci(1, None, false, 1, |_, _| false),
        "substreams[1].references[0].dsci_ref_substream_flag",
        false,
    );
    malformed_field(
        220,
        &dsci(1, Some(1024), true, 0, |_, _| false),
        "dsci_key_register_idx",
        false,
    );
    malformed_field(
        220,
        &dsci(1, None, true, 256, |_, _| false),
        "dsci_num_verification_substreams_minus1",
        false,
    );
    malformed_field(
        220,
        &dsci(0, None, false, 0, |_, _| false),
        "dsci_content_uuid_present_flag",
        false,
    );
    let mut bad = dsci(1, Some(7), true, 1, |_, _| true);
    bad[20] |= 0x10;
    malformed_field(220, &bad, "alignment[0].dsci_alignment_zero_bit", false);
}

#[test]
fn truncation_never_consumes_the_next_message_or_grows_to_the_declared_signature_length() {
    let init = dsci(1, Some(7), true, 1, |_, _| true);
    malformed_field(220, &init[..12], "dsci_content_uuid", true);
    malformed_field(221, &[7], "dscs_verification_substream_id", true);
    for (body, name) in [
        (&[7, 0, 0xff, 0xff, 0xff, 1][..], "dscv_signature"),
        (&[7, 0, 0, 0, 0, 1][..], "dscv_signed_content_end_flag"),
        (&[7, 0, 0, 0][..], "dscv_signature_length_in_octets_minus1"),
    ] {
        let mut raw = vec![222, body.len() as u8];
        raw.extend(body);
        raw.extend([221, 2, 7, 0, 0x80]);
        let report = inspect(Suffix, &rbsp_vec_to_ebsp_bytes(raw));
        let m = report.parsed.unwrap();
        assert_eq!(codec(&m, 0), VvcSeiPayload::Invalid(VvcSeiIssue::Truncated));
        assert!(matches!(
            codec(&m, 1),
            VvcSeiPayload::SignedContentSelection(_)
        ));
        let v = node(&report.tree, name);
        assert_eq!(v.status, NodeStatus::Truncated);
        assert_eq!(report.tree.diagnostics[0].node_id, v.id);
    }
}

#[test]
fn uri_omission_preserves_length_and_validates_through_the_nul() {
    let mut raw = dsci(1, None, false, 0, |_, _| false);
    let start = raw.len() - 17;
    let shared = std::alloc::Layout::new::<[usize; 2]>()
        .extend(std::alloc::Layout::new::<VvcSignedContentInitialization>())
        .unwrap()
        .0
        .pad_to_align()
        .size();
    let budget = MAX_SEI_DETAIL_HEAP_BYTES - shared;
    raw.resize(start + 16, b'x');
    raw.resize(start + budget, b'x');
    raw.push(0);
    let m = plain(Prefix, &frame_then_transfer(220, &raw)).unwrap();
    assert_eq!(init(&m).key_source_uri().unwrap().len(), budget);
    assert_eq!(detail_bytes(&m.messages[0].data), MAX_SEI_DETAIL_HEAP_BYTES);
    raw.insert(raw.len() - 1, b'y');
    let (m, tree) = valid(Prefix, &frame_then_transfer(220, &raw));
    assert!(init(&m).key_source_uri().is_none());
    assert_eq!(init(&m).key_source_uri_len() as usize, budget + 1);
    assert_eq!(detail_bytes(&m.messages[0].data), shared);
    // The dependency rows are boxed separately from the shared declaration.
    let full = dsci(1, None, false, 255, |_, _| true);
    let full = plain(Prefix, &frame_then_transfer(220, &full)).unwrap();
    assert_eq!(
        detail_bytes(&full.messages[0].data),
        shared + 255 * size_of::<[u64; 4]>() + b"urn:example:dsci".len(),
    );
    assert!(matches!(
        node(&tree, "dsci_key_source_uri").value,
        SyntaxValue::BytesRange { .. }
    ));
    raw.pop();
    for suffix in [&b"%T2\0"[..], &b"\xff\0"[..]] {
        malformed_field(
            220,
            &[raw.as_slice(), suffix].concat(),
            "dsci_key_source_uri",
            false,
        );
    }
    malformed_field(220, &raw, "dsci_key_source_uri", true);
}

#[test]
fn signed_content_sources_include_omitted_direct_and_scalable_records_only() {
    use crate::VvcSignedContentSignal::*;
    let mut raw = [147, 1, 18].repeat(MAX_SEI_MESSAGES);
    let start = raw.len() as u32;
    raw.extend([221, 2, 7, 3, 133, 5, 0x30, 221, 2, 8, 4, 221, 1, 0, 0x80]);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let rows = m.signed_content_payloads(1).collect::<Vec<_>>();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        (
            start + 2,
            Some(MAX_SEI_MESSAGES as u32),
            2,
            false,
            Selection(VvcSignedContentSelection {
                dscs_id: 7,
                dscs_verification_substream_id: 3
            })
        )
    );
    assert_eq!(
        rows[1],
        (
            start + 9,
            None,
            u64::MAX - 1,
            false,
            Selection(VvcSignedContentSelection {
                dscs_id: 8,
                dscs_verification_substream_id: 4
            })
        )
    );
    assert_eq!(
        rows[2],
        (
            start + 13,
            Some(MAX_SEI_MESSAGES as u32 + 2),
            2,
            false,
            InvalidSelection
        )
    );
    assert!(
        plain(Prefix, VERIFY)
            .unwrap()
            .signed_content_payloads(1)
            .next()
            .is_none()
    );
    assert!(
        plain(Suffix, INIT)
            .unwrap()
            .signed_content_payloads(1)
            .next()
            .is_none()
    );
}
