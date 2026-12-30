//! H.274 V4 §8.38. VTM 24.0 --SEIAUREnabled produces the CATEGORIES,
//! context-zero and duplicate cases below (with the older "aur" spelling).
use super::*;
use crate::{
    VvcAiRestriction::{self, Any, GenerativeInference, Inference, Reserved, Training},
    VvcAiUsageContext, VvcAiUsageEntry, VvcAiUsageRef, VvcAiUsageSummary,
};
use wire_codec::{BitWrite, MsbBitWriter};

const CATEGORIES: &[u8] = &[225, 7, 0x5a, 0x80, 2, 0x9a, 0x68, 0, 0x46, 0x80];

fn request(m: &VvcSeiMessages) -> VvcAiUsageRestrictionsRequest {
    let VvcSeiPayload::AiUsageRestrictionsRequest(Some(info)) = codec(m, 0) else {
        panic!()
    };
    info
}

#[test]
fn ai_usage_fields_are_requests_in_coded_order_and_have_exact_spans() {
    let (m, tree) = valid(Prefix, CATEGORIES);
    let v = request(&m);
    assert!(v.aurr_persistence_flag);
    assert_eq!(m.messages[0].interpreted_bits, 54);
    let [a, b, c] = v.restrictions.as_ref() else {
        panic!()
    };
    assert_eq!(
        [a.aurr_restriction, b.aurr_restriction, c.aurr_restriction],
        [Training, Inference, GenerativeInference]
    );
    assert_eq!(
        a.interpreted_context().map(u16::from),
        Some(VvcAiUsageContext::COMMERCIAL | VvcAiUsageContext::OFFICIAL_GOVERNMENT)
    );
    assert!(b.aurr_context.is_none());
    assert_eq!(
        c.interpreted_context().map(u16::from),
        Some(VvcAiUsageContext::RESEARCH_AND_ACADEMIC)
    );
    assert!(!a.aurr_sei_exclusion_flag && b.aurr_sei_exclusion_flag && c.aurr_sei_exclusion_flag);
    for (path, start, width) in [
        ("aurr_cancel_flag", 0, 1),
        ("aurr_persistence_flag", 1, 1),
        ("aurr_num_restrictions_minus1", 2, 3),
        ("restrictions[0].aurr_restriction", 5, 3),
        ("restrictions[0].aurr_context_present_flag", 8, 1),
        ("restrictions[0].aurr_context", 9, 16),
        ("restrictions[0].aurr_sei_exclusion_flag", 25, 1),
        ("restrictions[1].aurr_context_present_flag", 29, 1),
        ("restrictions[1].aurr_sei_exclusion_flag", 30, 1),
        ("restrictions[2].aurr_context", 37, 16),
        ("restrictions[2].aurr_sei_exclusion_flag", 53, 1),
    ] {
        let n = node(&tree, path);
        assert_eq!(n.span.start, BitPos::new(2 + start / 8, (start % 8) as u8));
        assert_eq!(n.span.effective_bits, width);
        assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
    }
    for bits in [
        1, 2, 3, 4, 5, 6, 8, 9, 10, 24, 25, 26, 27, 29, 30, 31, 36, 37, 53, 54,
    ] {
        check_prefix(
            225,
            &CATEGORIES[2..9],
            bits,
            matches!(
                bits,
                1 | 2 | 5 | 8 | 9 | 25 | 26 | 29 | 30 | 31 | 36 | 37 | 53 | 54
            ),
        );
    }
    assert_eq!(
        valid(Suffix, CATEGORIES).0.messages[0].data,
        SeiData::Opaque
    );
    let cancel = valid(Prefix, &[225, 1, 0xc0, 128]).0;
    assert_eq!(
        cancel.ai_usage_at(cancel.messages[0].header, 2),
        Some(VvcAiUsageRef::Cancelled)
    );
}

fn future_body() -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap();
    b.write_ue(255).unwrap();
    for id in [0, 255].into_iter().chain(1..255) {
        b.write_ue(id).unwrap();
        b.write_bit(true);
        b.write_bits(
            16,
            match id {
                255 => 65535,
                _ => id,
            },
        )
        .unwrap();
        b.write_bit(false);
    }
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    b.into_vec()
}

#[test]
fn ai_usage_preserves_distinct_future_codes_before_interpretation() {
    let (m, t) = valid(Prefix, &frame_then_transfer(225, &future_body()));
    let info = request(&m);
    assert_eq!(
        info.summary(),
        VvcAiUsageSummary {
            persistent: true,
            count: 256,
            has_reserved: true,
            omitted: false
        }
    );
    for (entry, raw) in info
        .restrictions
        .iter()
        .zip([0, 255].into_iter().chain(1..255))
    {
        assert_eq!(u8::from(entry.aurr_restriction), raw);
        assert_eq!(
            entry.aurr_restriction.interpreted(),
            if raw > 5 {
                Any
            } else {
                VvcAiRestriction::from(raw)
            }
        );
        let mask = u16::from(entry.aurr_context.unwrap());
        assert_eq!(mask, if raw == 255 { 65535 } else { u16::from(raw) });
        assert_eq!(
            entry.interpreted_context().is_some(),
            (1..=15).contains(&mask)
        );
    }
    assert_eq!(info.restrictions[1].aurr_restriction, Reserved(255));
    assert!(!t.ebsp_escapes.is_empty());
    let last = node(&t, "restrictions[255].aurr_context");
    assert_eq!(
        last.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Bitmask)
    );
    assert_eq!(last.span.effective_bits, 16);
    assert_eq!(t.node_at_bit(last.span.start), BitHit::Node(last.id));
    let zero = request(&valid(Prefix, &[225, 4, 0x64, 0x80, 0, 0x60, 128]).0);
    assert_eq!(zero.restrictions[0].aurr_context.map(u16::from), Some(0));
    assert_eq!(zero.restrictions[0].interpreted_context(), None);
}

#[test]
fn ai_usage_invalid_codes_and_duplicate_categories_stop_at_the_original_field() {
    for (minus_one, code, path) in [
        (256, 0, "aurr_num_restrictions_minus1"),
        (0, 256, "restrictions[0].aurr_restriction"),
    ] {
        let mut b = MsbBitWriter::new();
        b.write_bits(2, 1).unwrap();
        b.write_ue(minus_one).unwrap();
        b.write_ue(code).unwrap();
        malformed_field(225, &b.into_vec(), path, false);
    }
    // VTM accepts two entries with the same category but different contexts.
    // H.274 §8.38.2 requires the original category values to be distinct.
    malformed_field(
        225,
        &[0x52, 0x80, 0, 0xd4, 0, 9],
        "restrictions[1].aurr_restriction",
        false,
    );
    malformed_field(225, &CATEGORIES[2..4], "restrictions[0].aurr_context", true);
}

#[test]
fn ai_usage_is_bounded_and_recoverable_after_omission_and_nesting() {
    let body = future_body();
    let mut message = vec![225];
    message.resize(1 + body.len() / 255, 255);
    message.push((body.len() % 255) as u8);
    message.extend(body);
    let mut raw = message.repeat(550);
    raw.extend([133, 10, 0x30]);
    raw.extend(&CATEGORIES[..9]);
    raw.extend([225, 1, 0xc0, 128]);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let each = 256 * size_of::<VvcAiUsageEntry>();
    assert_eq!(m.messages.len(), MAX_SEI_DETAIL_HEAP_BYTES / each);
    let mut signals = m
        .layer_payloads(0)
        .filter_map(|(h, off, layers, _)| Some((layers, m.ai_usage_at(h, off)?)))
        .skip(549);
    assert!(
        matches!(signals.next(),Some((1,VvcAiUsageRef::Omitted(v))) if v.omitted && v.has_reserved && v.count==256)
    );
    assert!(
        matches!(signals.next(),Some((u64::MAX,VvcAiUsageRef::Omitted(v))) if v.persistent && v.omitted && !v.has_reserved && v.count==3)
    );
    assert_eq!(signals.next(), Some((1, VvcAiUsageRef::Cancelled)));
    assert_eq!(signals.next(), None);
}
