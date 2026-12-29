use super::*;
use crate::{VvcDescriptionString, VvcTextPurpose, VvcTextStrings};

// One VTM 24.0 SEITextDescription message extracted verbatim from a PON.
// No processing-order semantics are implied by the direct prefix tests.
const COMMENT: &[u8] = b"\xdb\x0c\x03\x01\x6d\0en\0Blue\0\x80";
const LANG: &str = "content.strings[0].tdi_descr_string_lang";
const TEXT: &str = "content.strings[0].tdi_descr_string";

fn info(m: &VvcSeiMessages) -> VvcTextDescriptionInfo {
    let VvcSeiPayload::TextDescriptionInfo(t) = codec(m, 0) else {
        panic!("missing TDI")
    };
    t
}

fn decoded(body: &[u8]) -> VvcTextDescriptionInfo {
    info(&valid(Prefix, &frame_then_transfer(219, body)).0)
}

fn strings(m: &VvcTextDescriptionInfo) -> &[VvcDescriptionString] {
    let VvcTextStrings::Retained(entries) = &m.content.as_ref().unwrap().strings else {
        panic!("missing strings")
    };
    entries
}

fn single(lang: &[u8], text: &[u8]) -> Vec<u8> {
    [&[2, 0, 5, 0][..], lang, &[0], text, &[0]].concat()
}

#[test]
fn text_description_vtm24_uses_complete_strings_as_wire_and_d9_elements() {
    let (m, tree) = valid(Prefix, COMMENT);
    assert_eq!(m.messages[0].interpreted_bits, 96);
    let t = info(&m);
    assert_eq!(t.tdi_descr_purpose, VvcTextPurpose::Comment);
    assert_eq!(t.tdi_descr_id, Some(91));
    assert!(t.content.as_ref().unwrap().tdi_persistence_flag);
    assert_eq!(strings(&t)[0].tdi_descr_string_lang.as_ref(), "en");
    assert_eq!(strings(&t)[0].tdi_descr_string.as_ref(), "Blue");
    for (name, byte, bit, width) in [
        ("tdi_descr_purpose", 2, 0, 8),
        ("tdi_purpose_cancel_flag", 3, 0, 1),
        ("tdi_descr_id", 3, 1, 13),
        ("tdi_id_cancel_flag", 4, 6, 1),
        ("content.tdi_persistence_flag", 4, 7, 1),
        ("content.tdi_num_strings_minus1", 5, 0, 8),
        (LANG, 6, 0, 24),
        (TEXT, 9, 0, 40),
    ] {
        let n = node(&tree, name);
        assert_eq!(n.span.start, BitPos::new(byte, bit));
        assert_eq!(n.span.effective_bits, width);
        assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
    }
    for bits in 1..=96 {
        check_prefix(
            219,
            &COMMENT[2..14],
            bits,
            matches!(bits, 8 | 9 | 22 | 23 | 24 | 32 | 56 | 96),
        );
    }
    let by_id = decoded(&[3, 1, 0x6f]);
    assert_eq!(by_id.tdi_descr_id, Some(91));
    assert!(by_id.content.is_none());
    let purpose = decoded(&[3, 0xc0]);
    assert_eq!(purpose.tdi_descr_id, None);
    assert!(purpose.content.is_none());
    assert_eq!(valid(Suffix, COMMENT).0.messages[0].data, SeiData::Opaque);
}

#[test]
fn text_description_preserves_unknown_codes_and_ignores_reserved_ids() {
    for code in 0..=255 {
        let t = decoded(&[code, 0xc0]);
        assert_eq!(u8::from(t.tdi_descr_purpose), code);
        assert_eq!(t.ignored(), code >= 7);
    }
    for id in [0u16, 1, 8063, 8064, 8191] {
        let [a, b] = ((id << 2) | 3).to_be_bytes();
        let t = decoded(&[6, a, b]);
        assert_eq!(t.tdi_descr_id, Some(id));
        assert_eq!(t.ignored(), !(1..=8063).contains(&id));
    }
    let (m, tree) = valid(
        Prefix,
        &frame_then_transfer(219, &[0, 0, 1, 0, b'e', b'n', 0, 0]),
    );
    assert!(info(&m).ignored());
    let field = node(&tree, "tdi_descr_id");
    assert_eq!(field.span.start, BitPos::new(3, 1));
    assert_eq!(field.span.end, BitPos::new(5, 6));
    assert_eq!(field.span.effective_bits, 13);
    assert_eq!(tree.ebsp_escapes, [4]);
    assert_eq!(node(&tree, LANG).span.start, BitPos::new(7, 0));
}

#[test]
fn text_description_language_keys_utf8_and_termination() {
    let lang = format!("x{}-ab", "-abcdefgh".repeat(5));
    assert_eq!(lang.len(), 49);
    let t = decoded(&single(lang.as_bytes(), b""));
    assert_eq!(strings(&t)[0].tdi_descr_string_lang.as_ref(), lang);
    assert!(strings(&t)[0].tdi_descr_string.is_empty());
    for invalid in [
        b"en_US".as_slice(),
        b"",
        &[0xff],
        format!("{lang}x").as_bytes(),
    ] {
        malformed_field(219, &single(invalid, b""), LANG, false);
    }
    malformed_field(
        219,
        b"\x03\x01\x6d\x01en-US\0a\0EN-us\0b\0",
        "content.strings[1].tdi_descr_string_lang",
        false,
    );
    malformed_field(219, &COMMENT[2..8], LANG, true);
    malformed_field(219, &COMMENT[2..13], TEXT, true);
    for length in 252..=257 {
        let value = format!("{}🛰山{}", "a".repeat(length), "z".repeat(350));
        let text = decoded(&single(b"zh-Hans", value.as_bytes()));
        assert_eq!(strings(&text)[0].tdi_descr_string.as_ref(), value);
        let mut broken = vec![b'a'; length];
        broken.extend([0xf0, 0x9f, 0x9b]);
        malformed_field(219, &single(b"und", &broken), TEXT, false);
        broken.extend([0x7f]);
        malformed_field(219, &single(b"und", &broken), TEXT, false);
    }
    let mut body = vec![1, 0, 4, 255];
    for i in 0..=255 {
        body.extend(format!("x-{i}\0{i}\0").bytes());
    }
    let t = decoded(&body);
    assert_eq!(strings(&t).len(), 256);
    assert_eq!(strings(&t)[255].tdi_descr_string.as_ref(), "255");
}

#[test]
fn text_description_tag_uris_preserve_spelling_and_check_omitted_bytes() {
    let tag = |value: &[u8]| {
        let mut body = single(b"zxx", value);
        body[0] = u8::from(VvcTextPurpose::TagUri);
        body
    };
    for value in [
        "tag:timothy@hpl.hp.com,2001:web/externalHome",
        "TaG:Example.org,2026-01-01:Clip%20One?A#B",
        "tag:future!authority,2026:content",
    ] {
        let body = tag(value.as_bytes());
        let (m, tree) = valid(Prefix, &frame_then_transfer(219, &body));
        assert_eq!(&*strings(&info(&m))[0].tdi_descr_string, value);
        assert_eq!(
            node(&tree, TEXT).span.effective_bits as usize,
            (value.len() + 1) * 8
        );
    }
    for value in [
        "",
        "tag",
        "tags:abc",
        "https://example.org",
        "tag:bad space",
        "tag:a#b#c",
        "tag:a%A",
    ] {
        malformed_field(219, &tag(value.as_bytes()), TEXT, false);
    }
    let mut long = b"tag:example.org,2024:".to_vec();
    long.resize(MAX_SEI_DETAIL_HEAP_BYTES + 255, b'a');
    long.extend(b"%2F");
    assert!(matches!(
        decoded(&tag(&long)).content.unwrap().strings,
        VvcTextStrings::Omitted { count: 1 }
    ));
    long.push(b'%');
    malformed_field(219, &tag(&long), TEXT, false);

    // A reserved description ID ignores purpose semantics, not st(v) framing.
    let mut ignored = tag(b"other:scheme");
    ignored[2] = 1;
    assert!(decoded(&ignored).ignored());
}

#[test]
fn text_description_detail_limit_does_not_end_validation() {
    let capacity = MAX_SEI_DETAIL_HEAP_BYTES - size_of::<VvcDescriptionString>() - 3;
    let mut bytes = vec![b'a'; capacity];
    let exact = plain(Prefix, &frame_then_transfer(219, &single(b"zxx", &bytes))).unwrap();
    assert_eq!(
        detail_bytes(&exact.messages[0].data),
        MAX_SEI_DETAIL_HEAP_BYTES
    );
    assert_eq!(strings(&info(&exact))[0].tdi_descr_string.len(), capacity);
    bytes.extend([b'a'; 600]);
    let (m, tree) = valid(Prefix, &frame_then_transfer(219, &single(b"zxx", &bytes)));
    assert_eq!(detail_bytes(&m.messages[0].data), 0);
    assert_eq!(
        info(&m).content.unwrap().strings,
        VvcTextStrings::Omitted { count: 1 }
    );
    assert_eq!(
        node(&tree, TEXT).span.effective_bits as usize,
        (bytes.len() + 1) * 8
    );
    assert!(matches!(
        node(&tree, TEXT).value,
        SyntaxValue::BytesRange { .. }
    ));
    malformed_field(219, &single(b"zxx", &bytes)[..bytes.len() + 8], TEXT, true);
    bytes.push(0xff);
    malformed_field(219, &single(b"zxx", &bytes), TEXT, false);
}

#[test]
fn text_descriptions_share_one_detail_budget_and_validate_late_fields() {
    let charge = size_of::<VvcDescriptionString>() + 3;
    let mut large = vec![b'a'; MAX_SEI_DETAIL_HEAP_BYTES - 2 * charge];
    let messages = |body: &[u8]| {
        let mut m = vec![219];
        m.resize(1 + body.len() / 255, 255);
        m.push((body.len() % 255) as u8);
        m.extend(body);
        m
    };
    let first = messages(&single(b"und", &large));
    let second = messages(&single(b"und", b""));
    let bytes = rbsp_vec_to_ebsp_bytes([first.as_slice(), &second, &second, &[128]].concat());
    let m = plain(Prefix, &bytes).unwrap();
    assert_eq!(m.messages.len(), 3);
    assert_eq!(
        m.messages
            .iter()
            .map(|m| detail_bytes(&m.data))
            .sum::<usize>(),
        MAX_SEI_DETAIL_HEAP_BYTES
    );
    let VvcSeiPayload::TextDescriptionInfo(last) = codec(&m, 2) else {
        panic!()
    };
    assert_eq!(
        last.content.unwrap().strings,
        VvcTextStrings::Omitted { count: 1 }
    );

    large.extend([b'a'; 512]);
    let mut body = single(b"und", &large);
    body[3] = 1;
    body.extend(b"UND\0good\0");
    malformed_field(
        219,
        &body,
        "content.strings[1].tdi_descr_string_lang",
        false,
    );
    body.truncate(body.len() - 9);
    body.extend(b"en\0\xff\0");
    malformed_field(219, &body, "content.strings[1].tdi_descr_string", false);
}

#[test]
fn text_description_summaries_retain_nested_offsets_and_omission() {
    use crate::{VvcTextDescriptionRef, VvcTextOperation};
    for n in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(n);
        let start = raw.len() as u32;
        raw.extend([133, 15, 0x30]);
        raw.extend(&COMMENT[..14]);
        raw.extend([219, 2, 3, 0xc0, 128]);
        let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
        let u: Vec<_> = m
            .layer_payloads(0)
            .filter_map(|(h, o, mask, _)| Some((o, mask, m.text_description_at(h, o)?)))
            .collect();
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].0, start + 5);
        assert_eq!(u[0].1, u64::MAX);
        assert_eq!(u[1].0, start + 19);
        assert_eq!(u[1].1, 1);
        assert_eq!(matches!(u[0].2, VvcTextDescriptionRef::Omitted(_)), n > 0);
        assert_eq!(
            u[0].2.signal().operation,
            VvcTextOperation::Signalled {
                persistent: true,
                count: 1,
                omitted: n > 0
            }
        );
        assert_eq!(u[1].2.signal().operation, VvcTextOperation::Cancelled);
        assert_eq!(u[1].2.signal().id, None);
    }
    let s = plain(Suffix, COMMENT).unwrap();
    let (header, offset, ..) = s.layer_payloads(0).next().unwrap();
    assert_eq!(s.text_description_at(header, offset), None);
}
