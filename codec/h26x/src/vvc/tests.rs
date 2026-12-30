mod acquisition;
mod ai_usage;
mod annotated_regions;
mod colour_transform;
mod depth;
mod encoder_optimization;
mod face;
mod film_grain;
mod image_format;
mod indications;
mod luminance;
mod modality;
mod multiview;
mod neural;
mod object_mask;
mod omni;
mod packed_regions;
mod processing;
mod signed_content;
mod source_timing;
mod text_description;

use std::collections::VecDeque;

use wire_codec::{
    BitHit, BitPos, ByteReader, InspectReport, NodeStatus, SyntaxNode, SyntaxTree, SyntaxValue,
    ebsp::rbsp_vec_to_ebsp_bytes,
};

use super::*;
use VvcComponents::{Colour, Monochrome};
use VvcPictureHash::{Checksum, Conflicting, Crc, Invalid, Md5, Reserved};
use VvcSei::{Prefix, Suffix};

fn node<'a>(tree: &'a SyntaxTree, path: &str) -> &'a SyntaxNode {
    tree.find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path} in {tree}"))
}

fn plain(placement: VvcSei, ebsp: &[u8]) -> Result<VvcSeiMessages, SeiError> {
    let mut cursor = ByteReader::from_slice(ebsp);
    let result = placement.read(&mut cursor, Sei::<()>::F.payload_bytes);
    assert!(cursor.is_empty());
    result
}

fn inspect(placement: VvcSei, ebsp: &[u8]) -> InspectReport<VvcSeiMessages, SeiError> {
    let report = inspect_rbsp(Sei::<()>::SCHEMA.root, ebsp, |b| {
        placement.read_rbsp(b, ebsp, None, None)
    });
    let decoded = plain(placement, ebsp);
    assert_eq!(
        decoded.as_ref().map_err(ToString::to_string),
        report.parsed.as_ref().map_err(ToString::to_string)
    );
    report
}

fn valid(placement: VvcSei, ebsp: &[u8]) -> (VvcSeiMessages, SyntaxTree) {
    valid_report(inspect(placement, ebsp), ebsp)
}

fn valid_report(
    report: InspectReport<VvcSeiMessages, SeiError>,
    ebsp: &[u8],
) -> (VvcSeiMessages, SyntaxTree) {
    let InspectReport { parsed, tree } = report;
    let values = parsed.unwrap();
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert!(!tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..ebsp.len());
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let children = tree.nodes.iter().filter(|n| n.parent == Some(parent.id));
        let mut next = parent.span.start;
        let mut total = 0;
        for child in children {
            while next < child.span.start {
                assert_eq!(next.bit, 0);
                assert!(
                    tree.ebsp_escapes.contains(&next.byte),
                    "gap before {}",
                    tree.node_path(child.id)
                );
                next.byte += 1;
            }
            assert_eq!(next, child.span.start);
            assert!(child.span.end <= parent.span.end);
            next = child.span.end;
            total += child.span.effective_bits;
        }
        if total > 0 {
            assert_eq!(next, parent.span.end, "{}", tree.node_path(parent.id));
            assert_eq!(total, parent.span.effective_bits);
        }
    }
    (values, tree)
}

#[test]
fn checksum_uses_signalled_components_and_physical_ebsp_coordinates() {
    // The first and third checksums each span one escape. The next header
    // starts at EBSP byte 18, but its payload starts at logical byte 18.
    let raw = [
        132, 14, 2, 0, 0, 3, 1, 2, 3, 0xfe, 0xdc, 0xba, 0x98, 0, 0, 3, 0, 1, 42, 1, 0x55, 0x80,
    ];
    let (sei, tree) = valid(Suffix, &raw);
    assert_eq!(sei.messages[0].interpreted_bits, 112);
    assert_eq!(sei.messages[1].rbsp_offset, 18);
    assert_eq!(tree.ebsp_escapes, [5, 15]);
    let expected = [0x0001_0203, 0xfedc_ba98, 1];
    assert!(sei.picture_hashes().iter().eq([Checksum(Colour(expected))]));
    let flag = node(&tree, "decoded_picture_hash.dph_sei_single_component_flag");
    assert_eq!(flag.value, SyntaxValue::Bool(false));
    assert_eq!(
        (flag.span.start, flag.span.end),
        (BitPos::new(3, 0), BitPos::new(3, 1))
    );
    for (i, range) in [4..9, 9..13, 13..18].into_iter().enumerate() {
        let item = node(
            &tree,
            &format!(
                "message[0].payload.decoded_picture_hash.component[{i}].dph_sei_picture_checksum"
            ),
        );
        assert_eq!(item.value, SyntaxValue::UInt(expected[i].into()));
        assert_eq!(item.span.byte_range(), range);
        assert_eq!(item.span.effective_bits, 32);
        assert_eq!(tree.node_at_bit(item.span.start), BitHit::Node(item.id));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.8.1"))
        );
        if i != 1 {
            let escape = tree.ebsp_escapes[i / 2];
            assert_eq!(
                tree.node_at_bit(BitPos::new(escape, 0)),
                BitHit::EmulationPreventionByte {
                    byte: escape,
                    enclosing_node: Some(item.id)
                }
            );
        }
    }
    for split in 1..raw.len() {
        let mut buf = VecDeque::with_capacity(raw.len());
        let pad = buf.capacity() - split;
        buf.resize(pad, 0);
        buf.extend(&raw[..split]);
        buf.drain(..pad);
        buf.extend(&raw[split..]);
        assert_eq!(buf.as_slices().0.len(), split);
        let mut cursor = ByteReader::new(buf);
        assert_eq!(
            Suffix
                .read(&mut cursor, Sei::<()>::F.payload_bytes)
                .unwrap(),
            sei
        );
        assert!(cursor.is_empty());
    }
}

#[test]
fn md5_octets_are_indexed_and_the_flag_is_not_inferred_from_length() {
    for single in [true, false] {
        let digests = [[0u8; 16], [0x77; 16], std::array::from_fn(|i| i as u8)];
        let count = if single { 1 } else { 3 };
        let mut rbsp = vec![
            132,
            (2 + count * 16) as u8,
            0,
            if single { 0x80 } else { 0 },
        ];
        rbsp.extend(digests[..count].iter().flatten());
        rbsp.push(0x80);
        let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
        let (sei, tree) = valid(Suffix, &ebsp);
        let hash = if single {
            Monochrome(digests[0])
        } else {
            Colour(digests)
        };
        assert!(sei.picture_hashes().iter().eq([Md5(hash)]));
        assert_eq!(hash.as_slice(), &digests[..count]);
        let method = node(&tree, "dph_sei_hash_type");
        assert_eq!(method.meaning.as_deref(), Some("MD5"));
        assert_eq!(method.span.byte_range(), 2..3);
        for (i, digest) in hash.as_slice().iter().enumerate() {
            for (j, &expected) in digest.iter().enumerate() {
                let field = node(
                    &tree,
                    &format!("component[{i}].octet[{j}].dph_sei_picture_md5"),
                );
                assert_eq!(field.value, SyntaxValue::UInt(expected.into()));
                assert_eq!(field.span.effective_bits, 8);
                assert_eq!(ebsp[field.span.start.byte as usize], expected);
                assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
            }
        }
    }
    // A legal HEVC single-component CRC has no flag/reserved octet.
    let report = inspect(Suffix, &[132, 3, 1, 0x80, 0x33, 0x80]);
    assert!(report.parsed.unwrap().picture_hashes().iter().eq([Invalid]));
    let crc = node(&report.tree, "component[0].dph_sei_picture_crc");
    assert_eq!(crc.status, NodeStatus::Truncated);
    assert_eq!(crc.span.byte_range(), 4..5);
    assert_eq!(report.tree.diagnostics[0].node_id, crc.id);
}

#[test]
fn hash_component_signals_keep_each_target_and_logical_offset_after_epbs_and_omission() {
    for lead in [0, MAX_SEI_MESSAGES] {
        let mut rbsp = [42, 1, 0x5a].repeat(lead);
        rbsp.extend([42, 4, 0, 0, 1, 2]);
        let start = rbsp.len() as u32;
        // All layers from 0, subpicture 3, then a direct reserved method.
        rbsp.extend([133, 8, 0x75, 0xc0, 132, 4, 1, 0xff, 0x12, 0x34]);
        rbsp.extend([132, 2, 0x91, 0, 0x80]);
        let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
        let report = inspect(Suffix, &ebsp);
        let sei = report.parsed.unwrap();
        if lead == 0 {
            let flag = node(
                &report.tree,
                "message[0].payload.decoded_picture_hash.dph_sei_single_component_flag",
            );
            assert_eq!(
                flag.span.start,
                BitPos {
                    byte: start + 8,
                    bit: 0
                }
            );
            assert_eq!(flag.span.effective_bits, 1);
        } else {
            assert_eq!(sei.omitted_messages, 3);
        }
        assert!(sei.picture_hash_signals(0).eq([
            (
                start + 6,
                u64::MAX,
                &[3][..],
                VvcHashSignal {
                    method: VvcHashMethod::Crc,
                    single_component: true
                }
            ),
            (
                start + 12,
                1,
                &[][..],
                VvcHashSignal {
                    method: VvcHashMethod::Reserved(0x91),
                    single_component: false
                }
            ),
        ]));
    }
    let prefix = plain(Prefix, &[132, 4, 1, 0x80, 0x12, 0x34, 0x80]).unwrap();
    assert!(prefix.picture_hash_signals(0).next().is_none());
    let suffix = plain(Suffix, &[132, 3, 1, 0x80, 0xab, 0x80]).unwrap();
    assert!(suffix.picture_hash_signals(0).next().is_none());
    assert!(suffix.picture_hashes().iter().eq([Invalid]));
}

#[test]
fn hash_placement_reserved_codes_and_ignored_bits_do_not_replace_known_methods() {
    let bytes = [132, 4, 1, 0x80, 0x12, 0x34, 0x80];
    let (prefix, tree) = valid(Prefix, &bytes);
    assert!(prefix.picture_hashes().iter().next().is_none());
    assert_eq!(prefix.messages[0].data, SeiData::Opaque);
    assert_eq!(
        node(&tree, "payload_type").meaning.as_deref(),
        Some("reserved_message")
    );
    assert_eq!(node(&tree, "payload_bytes").span.byte_range(), 2..6);
    let raw = [
        132, 4, 1, 0xff, 0x12, 0x34, 132, 4, 1, 0x80, 0x12, 0x34, 132, 4, 0x91, 0, 0x76, 0x00, 132,
        2, 0xab, 0x80, 0x80,
    ];
    let (suffix, tree) = valid(Suffix, &raw);
    assert!(suffix.picture_hashes().iter().eq([
        Crc(Monochrome(0x1234)),
        Reserved {
            hash_type: 0x91,
            single_component: false
        }
    ]));
    let SeiData::Codec(VvcSeiPayload::DecodedPictureHash(dph)) = suffix.messages[0].data else {
        panic!()
    };
    assert!(dph.single_component());
    assert_eq!(dph.dph_sei_reserved_zero_7bits, 127);
    assert_eq!(
        node(
            &tree,
            "message[0].payload.decoded_picture_hash.dph_sei_reserved_zero_7bits"
        )
        .span
        .effective_bits,
        7
    );
    assert_eq!(
        node(&tree, "message[2].payload.payload_bytes")
            .span
            .byte_range(),
        16..18
    );
    assert_eq!(suffix.messages[2].interpreted_bits, 16);
    let SeiData::Codec(VvcSeiPayload::DecodedPictureHash(dph)) = suffix.messages[3].data else {
        panic!()
    };
    assert_eq!(
        dph.hash(),
        Reserved {
            hash_type: 0xab,
            single_component: true
        }
    );
}

#[test]
fn hash_errors_are_local_and_only_committed_after_valid_alignment() {
    let raw = [
        132, 0, 132, 1, 0x80, 132, 4, 1, 0, 0x7b, 0x2d, 132, 5, 1, 0x80, 0x12, 0x34, 0, 132, 5, 1,
        0x80, 0xab, 0xcd, 0xa0, 42, 1, 0x77, 0x80,
    ];
    let report = inspect(Suffix, &raw);
    let sei = report.parsed.unwrap();
    assert!(
        sei.picture_hashes()
            .iter()
            .eq([Crc(Monochrome(0xabcd)), Invalid])
    );
    assert_eq!(sei.messages.len(), 6);
    for message in &sei.messages[..3] {
        assert_eq!(
            message.data,
            SeiData::Codec(VvcSeiPayload::Invalid(VvcSeiIssue::Truncated))
        );
    }
    assert!(matches!(
        sei.messages[3].data,
        SeiData::Codec(VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_)))
    ));
    assert_eq!(report.tree.diagnostics.len(), 4);
    let missing = node(&report.tree, "component[1].dph_sei_picture_crc");
    assert_eq!(missing.status, NodeStatus::Truncated);
    assert_eq!(missing.span.byte_range(), 11..11);
    let marker = node(&report.tree, "message[3].payload.payload_bit_equal_to_one");
    assert_eq!(marker.status, NodeStatus::Invalid);
    assert_eq!(marker.span.start, BitPos::new(17, 0));
    assert_eq!(
        node(&report.tree, "message[4].payload.payload_bit_equal_to_one")
            .span
            .start,
        BitPos::new(24, 2)
    );
    assert_eq!(
        node(&report.tree, "message[5].payload.payload_bytes")
            .span
            .byte_range(),
        27..28
    );
    assert_eq!(sei.messages[4].interpreted_bits, 32);
    assert_eq!(sei.messages[5].data, SeiData::Opaque);
}

#[test]
fn multiple_methods_coexist_while_same_method_conflicts_are_sticky_across_nals() {
    let first = [132, 8, 1, 0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc];
    let second = [132, 6, 2, 0x80, 0xfe, 0xdc, 0xba, 0x98];
    let other = [132, 8, 1, 0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbd];
    let hashes = |raw: &[u8]| {
        plain(Suffix, &[raw, &[0x80]].concat())
            .unwrap()
            .picture_hashes()
    };
    let combined = hashes(&first).merge(hashes(&second)).merge(hashes(&first));
    assert!(combined.iter().eq([
        Crc(Colour([0x1234, 0x5678, 0x9abc])),
        Checksum(Monochrome(0xfedc_ba98))
    ]));
    let conflict = combined.merge(hashes(&other));
    assert!(
        conflict
            .iter()
            .eq([Conflicting, Checksum(Monochrome(0xfedc_ba98))])
    );
    assert_eq!(conflict.merge(hashes(&first)), conflict);
    let raw = [&first[..], &second, &other, &first, &[0x80]].concat();
    let report = inspect(Suffix, &raw);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.picture_hashes(), conflict);
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert!(report.tree.diagnostics[0].message.contains("conflicting"));
    let bad = node(&report.tree, "message[2].payload.decoded_picture_hash");
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
    assert_eq!(report.tree.diagnostics[0].span, bad.span);
    assert_eq!(bad.span.byte_range(), 20..28);
    assert_eq!(
        node(&report.tree, "message[2].payload").status,
        NodeStatus::Invalid
    );
    assert_eq!(node(&report.tree, "message[3]").status, NodeStatus::Ok);
    assert_ne!(parsed.messages[0].data, parsed.messages[2].data);
}

#[test]
fn envelope_truncation_and_byte_limit_are_fatal_even_for_optional_metadata() {
    let raw = [132, 8, 1, 0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0x80];
    for n in 0..raw.len() {
        let report = inspect(Suffix, &raw[..n]);
        assert!(report.parsed.is_err(), "unexpected prefix success at {n}");
        assert!(!report.tree.diagnostics.is_empty());
    }
    let report = inspect(Suffix, &[132, 0xff, 0xff, 0x7f, 1, 0x80, 0, 1, 0x80]);
    assert!(matches!(
        report.parsed,
        Err(SeiError::Message {
            index: 0,
            kind: 132,
            ..
        })
    ));
    let oversized = vec![0; wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN + 1];
    let mut cursor = ByteReader::from_slice(&oversized);
    assert!(matches!(
        Suffix.read(&mut cursor, Sei::<()>::F.payload_bytes),
        Err(SeiError::Limit(_))
    ));
    assert_eq!(cursor.remaining(), oversized.len());
}

#[test]
fn vcl_association_depends_on_the_direct_payload_types() {
    // User data and unassigned payload numbers are not in VclAssociatedSeiList.
    let mut raw = [4, 3, 181, 0, 1, 228, 1, 0x80, 0x80];
    assert!(!valid(Prefix, &raw).0.has_vcl_associated());
    // The last assigned type in D.2.2 (IFM cancellation) constrains
    // the NAL layer even when preceded by ordinary user data.
    raw[5] = 227;
    raw[7] = 0xc0;
    assert!(valid(Prefix, &raw).0.has_vcl_associated());
}

#[test]
fn repetition_ranges_remain_logical_across_escapes_nesting_and_omission() {
    for omitted in [false, true] {
        let mut raw = [42, 1, 0x55].repeat(if omitted { MAX_SEI_MESSAGES } else { 0 });
        raw.extend([42, 4, 0, 0, 1, 2]);
        let start = raw.len() as u32;
        raw.extend([133, 7, 0x14, 147, 1, 18, 227, 1, 0xc0, 147, 1, 18, 0x80]);
        let input = rbsp_vec_to_ebsp_bytes(raw.clone());
        assert_eq!(input.len(), raw.len() + 1);
        let sei = inspect(Prefix, &input).parsed.unwrap();
        assert_eq!(sei.omitted_pu_payloads.len(), if omitted { 4 } else { 0 });
        assert_eq!(sei.pu_payload_count(), 4);
        assert!(
            sei.pu_payloads()
                .map(|(h, off)| (h.kind, h.size, off - start))
                .eq([(133, 7, 2), (147, 1, 5), (227, 1, 8), (147, 1, 11)])
        );
    }
}

#[test]
fn repetition_index_is_bounded_independently_of_du_and_user_messages() {
    let n = VvcSeiMessages::MAX_PU_PAYLOADS;
    let mut raw = [227, 1, 0xc0].repeat(n);
    raw.extend([130, 1, 0x80].repeat(5));
    raw.extend([4, 3, 181, 0, 1, 228, 1, 0x80, 0x80]);
    let sei = plain(Prefix, &raw).unwrap();
    assert_eq!(sei.pu_payload_count(), n);
    assert_eq!(sei.pu_payloads().count(), n);
    assert!(buffer_bytes(&sei.omitted_pu_payloads) <= 384 * 1024);
    assert_eq!(
        sei.timing_groups().next().unwrap().decoding_units().count(),
        5
    );
    raw.pop();
    raw.extend([203, 1, 0x55, 0x80]);
    assert!(matches!(inspect(Prefix, &raw).parsed,
        Err(SeiError::Framing(WireCodecError::LengthOverflow { value, max }))
        if max == n && value == n + 1
    ));
}

#[test]
fn late_hashes_and_framing_are_checked_after_detail_and_tree_omission() {
    let n = SyntaxTree::MAX_NODES / 5 + 2;
    let mut raw = [42, 1, 0x55].repeat(n);
    raw.extend([132, 4, 1, 0x80, 0xa1, 0xb2, 0x80]);
    let report = inspect(Suffix, &raw);
    let sei = report.parsed.unwrap();
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(sei.messages.len(), MAX_SEI_MESSAGES);
    assert_eq!(sei.omitted_messages as usize, n + 1 - MAX_SEI_MESSAGES);
    assert!(sei.has_vcl_associated());
    assert_eq!(
        sei.retained_heap_bytes(),
        MAX_SEI_MESSAGES * size_of::<SeiMessage<VvcSeiPayload>>()
            + sei.omitted_pu_payloads.capacity() * size_of::<(SeiPayload, u32)>()
            + sei.omitted_picture_signals.capacity()
                * size_of::<(u32, repetition::PictureSignal)>()
    );
    assert_eq!(sei.omitted_picture_signals.len(), 1);
    assert!(sei.picture_hashes().iter().eq([Crc(Monochrome(0xa1b2))]));
    raw.pop();
    raw.extend([132, 4, 1, 0x80, 0xa1, 0xb3, 132, 1, 0, 0x80]);
    let parsed = plain(Suffix, &raw).unwrap();
    assert!(parsed.picture_hashes().iter().eq([Conflicting, Invalid]));
    assert!(
        parsed
            .picture_hash_signals(0)
            .map(|(offset, ..)| offset)
            .eq([3 * n as u32 + 2, 3 * n as u32 + 8])
    );
    raw.pop();
    raw.extend([42, 3, 0x80]);
    assert!(matches!(
        plain(Suffix, &raw),
        Err(SeiError::Message { kind: 42, .. })
    ));
}

fn frame_then_transfer(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = vec![kind];
    msg.resize(1 + body.len() / 255, 255);
    msg.push((body.len() % 255) as u8);
    msg.extend(body);
    msg.extend([147, 1, 18, 0x80]);
    rbsp_vec_to_ebsp_bytes(msg).to_vec()
}

fn malformed_field(kind: u8, body: &[u8], path: &str, truncated: bool) {
    let report = inspect(Prefix, &frame_then_transfer(kind, body));
    let values = report.parsed.unwrap();
    assert!(
        matches!(codec(&values, 0), VvcSeiPayload::Invalid(_)),
        "{path}"
    );
    assert!(matches!(
        codec(&values, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    let field = node(&report.tree, path);
    assert_eq!(
        field.status,
        if truncated {
            NodeStatus::Truncated
        } else {
            NodeStatus::Invalid
        },
        "{path}"
    );
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    assert_eq!(report.tree.diagnostics[0].span, field.span);
}

fn check_prefix(kind: u8, body: &[u8], bits: u16, expected: bool) {
    let n = u8::try_from(bits.div_ceil(8)).unwrap();
    let mut raw = vec![201, 5 + n, 0, kind, 0];
    raw.extend((bits - 1).to_be_bytes());
    raw.extend(&body[..usize::from(n)]);
    if !bits.is_multiple_of(8) {
        *raw.last_mut().unwrap() |= u8::MAX >> (bits % 8);
    }
    raw.push(0x80);
    let values = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw))
        .parsed
        .unwrap();
    assert_eq!(
        matches!(codec(&values, 0), VvcSeiPayload::PrefixIndication(_)),
        expected,
        "{bits}"
    );
}

fn codec(sei: &VvcSeiMessages, i: usize) -> VvcSeiPayload {
    let SeiData::Codec(value) = &sei.messages[i].data else {
        panic!("expected VVC payload at index {i}");
    };
    value.clone()
}

#[test]
fn prefix_colour_fields_are_typed_cited_and_never_dispatched_in_suffix_nals() {
    use wire_codec::cicp::CicpTransferCharacteristics;
    let raw = [
        147, 1, 16, 148, 8, 0, 1, 0x86, 0xa0, 0x3d, 0x13, 0x40, 0x42, 147, 1, 253, 144, 4, 3, 0xe8,
        1, 0x90, 0x80,
    ];
    let (sei, tree) = valid(Prefix, &raw);
    assert_eq!(
        codec(&sei, 0),
        VvcSeiPayload::AlternativeTransfer(VvcAlternativeTransfer {
            preferred_transfer_characteristics: CicpTransferCharacteristics::Pq
        })
    );
    assert_eq!(
        codec(&sei, 1),
        VvcSeiPayload::AmbientViewing(VvcAmbientViewing {
            ambient_illuminance: 100_000,
            ambient_light_x: 15_635,
            ambient_light_y: 16_450,
        })
    );
    let VvcSeiPayload::AlternativeTransfer(tc) = codec(&sei, 2) else {
        panic!()
    };
    assert_eq!(tc.preferred_transfer_characteristics.as_u8(), 253);
    assert!(matches!(
        tc.preferred_transfer_characteristics,
        CicpTransferCharacteristics::FutureReserved(_)
    ));
    assert_eq!(
        sei.messages[3].data,
        SeiData::ContentLight(crate::ContentLight {
            max_content_light_level: 1000,
            max_pic_average_light_level: 400,
        })
    );
    for (field, clause, range, value) in [
        ("preferred_transfer_characteristics", "8.12.1", 2..3, 16),
        ("ambient_illuminance", "8.13.1", 5..9, 100_000),
        ("ambient_light_x", "8.13.1", 9..11, 15_635),
        ("ambient_light_y", "8.13.1", 11..13, 16_450),
    ] {
        let item = node(&tree, field);
        assert_eq!(item.span.byte_range(), range);
        assert_eq!(item.value, SyntaxValue::UInt(value));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some(clause))
        );
        assert_eq!(tree.node_at_bit(item.span.start), BitHit::Node(item.id));
    }
    assert_eq!(
        node(&tree, "preferred_transfer_characteristics")
            .meaning
            .as_deref(),
        Some("PQ (SMPTE 2084)")
    );
    assert_eq!(
        node(&tree, "ambient_illuminance").unit(),
        Some("0.0001 lux")
    );
    let (suffix, tree) = valid(Suffix, &raw);
    assert!(
        suffix
            .messages
            .iter()
            .all(|m| m.data == SeiData::Opaque && m.interpreted_bits == 0)
    );
    assert!(
        tree.find_by_path("preferred_transfer_characteristics")
            .is_none()
    );
    assert_eq!(
        node(&tree, "message[1].payload_type").meaning.as_deref(),
        Some("reserved_message")
    );
}

#[test]
fn parameter_sets_inclusion_at_keeps_nested_and_omitted_payload_positions() {
    for skip in [0, 4096] {
        let mut rbsp = [42, 1, 0x59].repeat(skip);
        rbsp.extend([42, 3, 0, 0, 1, 133, 4, 0x30, 129, 1, 0xc0, 0x80]);
        let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(rbsp));
        let messages = report.parsed.unwrap();
        let (header, offset, ..) = messages
            .layer_payloads(0)
            .find(|(h, ..)| h.kind == 129)
            .unwrap();
        assert_eq!(offset, (3 * skip + 10) as u32);
        assert!(
            messages
                .parameter_sets_inclusion_at(header, offset)
                .unwrap()
                .psii_self_contained_clvs_flag
        );
        assert!(
            messages
                .parameter_sets_inclusion_at(header, offset + 1)
                .is_none()
        );
        if skip == 0 {
            let field = node(&report.tree, "psii_self_contained_clvs_flag");
            assert_eq!(field.span.byte_range(), 11..12);
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
        }
    }
    for (placement, raw) in [
        (Suffix, &[129, 1, 0xc0, 0x80][..]),
        (Prefix, &[129, 0, 0x80]),
    ] {
        let messages = inspect(placement, raw).parsed.unwrap();
        let (header, offset, ..) = messages.layer_payloads(0).next().unwrap();
        assert!(
            messages
                .parameter_sets_inclusion_at(header, offset)
                .is_none()
        );
    }
}

#[test]
fn atc_binding_preserves_prefix_meaning_and_rbsp_offsets_after_omission() {
    // An EPB precedes the scalable nesting wrapper. All offsets below
    // address the logical RBSP even though the field's span skips the EPB.
    for skip in [0, 4096] {
        let mut rbsp = [42, 1, 0x59].repeat(skip);
        rbsp.extend([42, 3, 0, 0, 1, 133, 4, 0x30, 147, 1, 253, 0x80]);
        let encoded = rbsp_vec_to_ebsp_bytes(rbsp);
        let report = inspect(Prefix, &encoded);
        let messages = report.parsed.unwrap();
        let (h, offset, ..) = messages
            .layer_payloads(0)
            .find(|(h, ..)| h.kind == 147)
            .unwrap();
        assert_eq!(offset, (3 * skip + 10) as u32);
        assert_eq!(
            messages
                .alternative_transfer_at(h, offset)
                .unwrap()
                .preferred_transfer_characteristics
                .as_u8(),
            253
        );
        if skip == 0 {
            let field = node(&report.tree, "preferred_transfer_characteristics");
            assert_eq!(field.span.byte_range(), 11..12);
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
        }
    }
    for (placement, raw) in [(Suffix, &[147, 1, 16, 0x80][..]), (Prefix, &[147, 0, 0x80])] {
        let messages = inspect(placement, raw).parsed.unwrap();
        let (h, offset, ..) = messages.layer_payloads(0).next().unwrap();
        assert!(messages.alternative_transfer_at(h, offset).is_none());
    }
}

#[test]
fn content_colour_volume_retains_signed_coordinates_and_optional_luminances() {
    let mut rbsp = vec![149, 37, 0x7e];
    for coordinate in [-5_000_000i32, 5_000_000, -1, 1, 0, 0] {
        rbsp.extend(coordinate.to_be_bytes());
    }
    for luminance in [10u32, 100, 50] {
        rbsp.extend(luminance.to_be_bytes());
    }
    rbsp.extend([149, 1, 0xc0, 0x80]);
    let encoded = rbsp_vec_to_ebsp_bytes(rbsp);
    let (sei, tree) = valid(Prefix, &encoded);
    let VvcSeiPayload::ContentColourVolume(Some(volume)) = codec(&sei, 0) else {
        panic!()
    };
    assert!(volume.ccv_persistence_flag);
    assert_eq!(volume.ccv_reserved_zero_2bits, 2);
    assert_eq!(
        volume.primaries.unwrap()[0],
        VvcContentPrimary {
            ccv_primaries_x: -5_000_000,
            ccv_primaries_y: 5_000_000
        }
    );
    assert_eq!(volume.ccv_min_luminance_value, Some(10));
    assert_eq!(volume.ccv_max_luminance_value, Some(100));
    assert_eq!(volume.ccv_avg_luminance_value, Some(50));
    assert_eq!(codec(&sei, 1), VvcSeiPayload::ContentColourVolume(None));
    assert_eq!(
        node(&tree, "primary[1].ccv_primaries_x").value,
        SyntaxValue::Int(-1)
    );
    assert_eq!(
        node(&tree, "primary[2].ccv_primaries_y")
            .span
            .effective_bits,
        32
    );
    assert_eq!(
        node(&tree, "message[1].payload.payload_bit_equal_to_one")
            .span
            .start
            .bit,
        1
    );
    assert_eq!(sei.messages[1].interpreted_bits, 1);
}

#[test]
fn display_orientation_uses_table_19_before_horizontal_mirroring() {
    for (id, (rotation, mirror)) in [
        (0, false),
        (0, true),
        (180, false),
        (180, true),
        (90, true),
        (90, false),
        (270, true),
        (270, false),
    ]
    .into_iter()
    .enumerate()
    {
        let transform = VvcDisplayTransform::try_from(id as u8).unwrap();
        assert_eq!(transform.anticlockwise_degrees(), rotation);
        assert_eq!(transform.mirrors_horizontally(), mirror);
        assert_eq!(usize::from(u8::from(transform)), id);
    }
}

#[test]
fn reduced_resolution_phase_keeps_its_raw_spacing_position_and_omitted_target() {
    // VTM 24.0 PI for the half-size RPR picture. An EPB precedes ver_phase_num.
    let original = [212, 4, 0, 0, 3, 1, 0, 0x80];
    let (sei, tree) = valid(Prefix, &original);
    let (header, offset, ..) = sei.layer_payloads(0).next().unwrap();
    let expected = VvcPhaseIndication {
        pi_hor_phase_num: 0,
        pi_hor_phase_den_minus1: 0,
        pi_ver_phase_num: 1,
        pi_ver_phase_den_minus1: 0,
    };
    assert_eq!(sei.phase_indication_at(header, offset), Some(expected));
    let y = node(&tree, "pi_ver_phase_num");
    assert_eq!(y.span.start, BitPos::new(5, 0));
    assert_eq!(tree.node_at_bit(y.span.start), BitHit::Node(y.id));
    assert_eq!(
        plain(Suffix, &original)
            .unwrap()
            .phase_indication_at(header, offset),
        None
    );
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    raw.extend([133, 7, 0x30, 212, 4, 0, 0, 1, 0, 0x80]);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let (h, at, ..) = m.layer_payloads(0).next().unwrap();
    assert_eq!(at as usize, 3 * MAX_SEI_MESSAGES + 5);
    assert_eq!(m.phase_indication_at(h, at), Some(expected));
}

#[test]
fn cancellations_frame_structure_and_aspect_ratio_keep_exact_alignment() {
    use crate::vui::AspectRatioIdc;
    let raw = [
        47, 1, 0x6d, 47, 1, 0xc0, 129, 1, 0xc0, 145, 0, 168, 1, 0xe7, 168, 2, 0x60, 0x22, 204, 6,
        0x7f, 0xc0, 0x01, 0, 0, 0xe0, 204, 1, 0xc0, 212, 4, 255, 255, 1, 0, 0x80,
    ];
    let (sei, tree) = valid(Prefix, &raw);
    assert_eq!(
        codec(&sei, 0),
        VvcSeiPayload::DisplayOrientation(Some(VvcDisplayOrientation {
            display_orientation_persistence_flag: true,
            display_orientation_transform_type: VvcDisplayTransform::Rotate90,
            display_orientation_reserved_zero_3bits: 5,
        }))
    );
    assert_eq!(codec(&sei, 1), VvcSeiPayload::DisplayOrientation(None));
    assert_eq!(
        codec(&sei, 2),
        VvcSeiPayload::ParameterSetsInclusion(VvcParameterSetsInclusion {
            psii_self_contained_clvs_flag: true,
        })
    );
    assert_eq!(codec(&sei, 3), VvcSeiPayload::DependentRapIndication);
    assert_eq!(
        codec(&sei, 4),
        VvcSeiPayload::FrameFieldInfo(VvcFrameFieldInfo {
            structure: VvcPictureStructure::Field(VvcFieldInfo {
                ffi_bottom_field_flag: true,
                ffi_paired_with_next_field_flag: Some(false),
            }),
            ffi_source_scan_type: VvcSourceScanType::Progressive,
            ffi_duplicate_flag: true,
        })
    );
    assert_eq!(
        codec(&sei, 5),
        VvcSeiPayload::FrameFieldInfo(VvcFrameFieldInfo {
            structure: VvcPictureStructure::Frame(VvcFrameInfo {
                ffi_top_field_first_flag: Some(true),
                ffi_display_elemental_periods_minus1: 1,
            }),
            ffi_source_scan_type: VvcSourceScanType::Interlaced,
            ffi_duplicate_flag: false,
        })
    );
    assert_eq!(
        codec(&sei, 6),
        VvcSeiPayload::SampleAspectRatio(Some(VvcSampleAspectRatio {
            sari_persistence_flag: true,
            sari_aspect_ratio_idc: AspectRatioIdc::ExtendedSAR,
            extended: Some(VvcExtendedSar {
                sari_sar_width: 4,
                sari_sar_height: 3
            }),
        }))
    );
    assert_eq!(codec(&sei, 7), VvcSeiPayload::SampleAspectRatio(None));
    assert_eq!(
        codec(&sei, 8),
        VvcSeiPayload::PhaseIndication(VvcPhaseIndication {
            pi_hor_phase_num: 255,
            pi_hor_phase_den_minus1: 255,
            pi_ver_phase_num: 1,
            pi_ver_phase_den_minus1: 0,
        })
    );
    assert_eq!(node(&tree, "sari_sar_width").span.start.bit, 2);
    assert_eq!(node(&tree, "sari_sar_height").span.end.bit, 2);
    assert!(
        sei.messages
            .iter()
            .map(|m| m.interpreted_bits)
            .eq([8, 1, 1, 0, 7, 14, 42, 1, 32])
    );
    let (suffix, _) = valid(Suffix, &raw);
    assert!(suffix.messages.iter().all(|m| m.data == SeiData::Opaque));
}

#[test]
fn display_updates_use_logical_offsets_and_keep_wire_positions_after_an_escape() {
    use VvcDisplayUpdate::{Cancelled, Signalled};
    let payloads = [
        42, 3, 0, 0, 1, 47, 1, 0x6d, 204, 6, 0x7f, 0xc0, 1, 0, 0, 0xe0, 47, 1, 0xc0, 204, 1, 0xc0,
        0x80,
    ];
    for skip in [0, 4096] {
        let mut raw = [42, 1, 0x59].repeat(skip);
        let start = raw.len() as u32;
        raw.extend(payloads);
        let ebsp = rbsp_vec_to_ebsp_bytes(raw);
        let messages = if skip == 0 {
            let (messages, tree) = valid(Prefix, &ebsp);
            assert_eq!(
                node(&tree, "display_orientation_transform_type").span.start,
                BitPos::new(8, 2)
            );
            assert_eq!(node(&tree, "sari_sar_width").span.start, BitPos::new(12, 2));
            messages
        } else {
            plain(Prefix, &ebsp).unwrap()
        };
        let entries: Vec<_> = messages.pu_payloads().collect();
        assert!(
            entries
                .iter()
                .map(|&(_, offset)| offset - start)
                .eq([7, 10, 18, 21])
        );
        let orientation = |i: usize| messages.display_orientation_at(entries[i].0, entries[i].1);
        let ratio = |i: usize| messages.sample_aspect_ratio_at(entries[i].0, entries[i].1);
        let Some(Signalled(info)) = orientation(0) else {
            panic!()
        };
        assert_eq!(
            info.display_orientation_transform_type,
            VvcDisplayTransform::Rotate90
        );
        assert_eq!(info.display_orientation_reserved_zero_3bits, 5);
        let Some(Signalled(info)) = ratio(1) else {
            panic!()
        };
        assert_eq!(info.extended.unwrap().sari_sar_width, 4);
        assert_eq!(orientation(2), Some(Cancelled));
        assert_eq!(ratio(3), Some(Cancelled));
        for list in [
            plain(Suffix, &ebsp).unwrap(),
            plain(Prefix, &[47, 0, 204, 0, 0x80]).unwrap(),
        ] {
            for (h, pos) in list.pu_payloads() {
                assert_eq!(list.display_orientation_at(h, pos), None);
                assert_eq!(list.sample_aspect_ratio_at(h, pos), None);
            }
        }
    }
}

#[test]
fn malformed_prefix_fields_keep_wire_diagnostics_and_the_next_message() {
    for (kind, payload, field) in [
        (147, &[3][..], "preferred_transfer_characteristics"),
        (148, &[0, 0, 0, 0, 1, 2, 3, 4], "ambient_illuminance"),
        (148, &[0, 0, 0, 1, 0xc3, 0x51, 0, 0], "ambient_light_x"),
        (
            148,
            &[0, 0, 0, 1, 0xc3, 0x50, 0xff, 0xff],
            "ambient_light_y",
        ),
        (149, &[0], "ccv_avg_luminance_value_present_flag"),
        (149, &[0x20, 0, 0x4c, 0x4b, 0x41], "ccv_primaries_x"),
        (
            149,
            &[0x18, 0, 0, 0, 9, 0, 0, 0, 8],
            "ccv_max_luminance_value",
        ),
        (
            149,
            &[0x0c, 0, 0, 0, 5, 0, 0, 0, 6],
            "ccv_avg_luminance_value",
        ),
        (
            204,
            &[0x7f, 0xc0, 0x01, 0x00, 0x00, 0xa0],
            "sari_sar_height",
        ),
        (154, &[0, 0, 0xb4, 0, 0], "yaw_rotation"),
        (154, &[0, 0, 0, 0, 0, 0, 0x5a, 0, 1], "pitch_rotation"),
        (
            154,
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0x4b, 0xff, 0xff],
            "roll_rotation",
        ),
        (205, &[0, 0, 0, 0], "sii_time_scale"),
        (205, &[0, 0, 0, 1, 0x70], "sii_max_sub_layers_minus1"),
        (205, &[0, 0, 0, 1, 0], "sii_max_sub_layers_minus1"),
        (165, &[0, 0, 0x7f, 0xd0], "alpha_channel_incr_flag"),
        (165, &[0x20, 0x0c, 6, 0x50], "alpha_channel_incr_flag"),
        (45, &[0x82, 0xc0, 8, 2], "fp_quincunx_sampling_flag"),
        (45, &[0, 0, 0, 0, 0x80, 0, 0, 0, 0x70], "fp_arrangement_id"),
        (212, &[2, 0, 0, 1], "pi_hor_phase_den_minus1"),
        (129, &[0x80], "payload_bit_equal_to_one"),
        (47, &[0x80], "payload_bit_equal_to_one"),
    ] {
        let mut rbsp = vec![kind, payload.len() as u8];
        rbsp.extend(payload);
        rbsp.extend([147, 1, 18, 0x80]);
        let encoded = rbsp_vec_to_ebsp_bytes(rbsp);
        let report = inspect(Prefix, &encoded);
        let parsed = report.parsed.unwrap();
        assert!(
            matches!(
                codec(&parsed, 0),
                VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
            ),
            "{field}: {:?}",
            parsed.messages[0]
        );
        let bad = node(&report.tree, field);
        assert_eq!(bad.status, NodeStatus::Invalid, "{field}");
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].span, bad.span);
        assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
        assert!(matches!(
            codec(&parsed, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
        assert_eq!(node(&report.tree, "message[1]").status, NodeStatus::Ok);
    }
}

#[test]
fn filler_is_checked_in_both_placements_without_retaining_a_blob() {
    for placement in [Prefix, Suffix] {
        let mut raw = vec![3, 0xff, 0xff, 1];
        raw.extend([0xff; 511]);
        raw.push(0x80);
        let (sei, tree) = valid(placement, &raw);
        assert_eq!(codec(&sei, 0), VvcSeiPayload::Filler);
        assert_eq!(node(&tree, "ff_byte").span.byte_range(), 4..515);
        assert!(tree.nodes.len() < 16);
        let invalid = inspect(placement, &[3, 3, 0xff, 0xee, 0xff, 3, 1, 0xff, 0x80]);
        assert_eq!(node(&invalid.tree, "ff_byte").status, NodeStatus::Invalid);
        assert_eq!(codec(&invalid.parsed.unwrap(), 1), VvcSeiPayload::Filler);
    }
}

#[test]
fn shared_metadata_preserves_values_but_only_accounts_for_owned_memory() {
    use crate::tests::HDR10_PLUS;
    use codec_video_metadata::{
        CaptionConstruct,
        hdr10plus::{Anchor, Distribution, PeakCell, PeakGrid, PeakRow, ProcessingWindow},
    };
    const X265: u128 = 0x2ca2de09_b517_47db_bb55_a4fe7fc2fc4e;
    let mut rbsp = vec![4, HDR10_PLUS.len() as u8];
    rbsp.extend(HDR10_PLUS);
    rbsp.extend([4, 14, 0xb5, 0, 0x31]);
    rbsp.extend(b"GA94");
    rbsp.extend([3, 0xc1, 0xff, 0xfc, 0x94, 0x2c, 0xff, 5, 216]);
    rbsp.extend(X265.to_be_bytes());
    rbsp.extend([b'z'; 200]);
    rbsp.extend([137, 24]);
    for v in 1..=8u16 {
        rbsp.extend(v.to_be_bytes());
    }
    rbsp.extend(10_000_000u32.to_be_bytes());
    rbsp.extend(1u32.to_be_bytes());
    rbsp.push(0x80);
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (mut parsed, tree) = valid(Prefix, &ebsp);
    let (suffix, _) = valid(Suffix, &ebsp);
    assert_eq!(parsed.messages[..3], suffix.messages[..3]);
    assert_eq!(suffix.messages[3].data, SeiData::Opaque);
    assert_eq!(parsed.messages.len(), 4);
    assert_eq!(parsed.omitted_messages, 0);
    let SeiData::Registered(captions) = &parsed.messages[1].data else {
        panic!()
    };
    assert_eq!(captions.itu_t_t35_country_code, 0xb5);
    assert_eq!(
        captions.provider.as_ref().unwrap().itu_t_t35_provider_code,
        0x31
    );
    let SeiData::Unregistered(user) = &parsed.messages[2].data else {
        panic!()
    };
    assert_eq!(user.uuid_iso_iec_11578, X265);
    assert_eq!(user.encoder_info.as_deref(), Some(&[b'z'; 192][..]));
    assert_eq!(node(&tree, "encoder_info").span.effective_bits, 200 * 8);
    let SeiData::MasteringDisplay(display) = &parsed.messages[3].data else {
        panic!()
    };
    assert_eq!(display.display_primaries[2].display_primaries_y, 6);
    assert_eq!(display.white_point_y, 8);
    assert_eq!(display.max_display_mastering_luminance, 10_000_000);
    assert_eq!(display.min_display_mastering_luminance, 1);
    assert_eq!(
        node(&tree, "min_display_mastering_luminance")
            .span
            .effective_bits,
        32
    );
    let expected = size_of::<SeiMessage<VvcSeiPayload>>() * parsed.messages.capacity()
        + 2 * size_of::<RegisteredData>()
        + size_of::<CaptionConstruct>()
        + 192
        + size_of::<ProcessingWindow>()
        + 2 * size_of::<Distribution>()
        + 2 * size_of::<Anchor>();
    assert_eq!(parsed.retained_heap_bytes(), expected);

    // Exercise the two optional HDR10+ grids, including spare allocation.
    let SeiData::Registered(hdr) = &mut parsed.messages[0].data else {
        panic!()
    };
    let ProviderData::Cta(cta) = &mut hdr.provider.as_mut().unwrap().data else {
        panic!()
    };
    let Some(Application4::Known(hdr)) = &mut cta.hdr10_plus else {
        panic!()
    };
    let mut extra = 0;
    for dst in [
        &mut hdr.targeted_system_display_actual_peak_luminance,
        &mut hdr.mastering_display_actual_peak_luminance,
    ] {
        let mut row = Vec::with_capacity(5);
        extra += row.capacity() * size_of::<PeakRow>();
        for _ in 0..2 {
            let mut column = Vec::with_capacity(4);
            extra += column.capacity() * size_of::<PeakCell>();
            column.extend([PeakCell { peak_luminance: 7 }; 2]);
            row.push(PeakRow { column });
        }
        *dst = Some(PeakGrid { row });
    }
    assert_eq!(parsed.retained_heap_bytes(), expected + extra);
}

#[test]
fn nested_hdr_heap_limit_does_not_hide_late_hash_declarations() {
    use crate::tests::HDR10_PLUS;
    use codec_video_metadata::hdr10plus::{Anchor, Distribution, ProcessingWindow};
    let mut message = vec![4, HDR10_PLUS.len() as u8];
    message.extend(HDR10_PLUS);
    let cost = size_of::<RegisteredData>()
        + size_of::<ProcessingWindow>()
        + 2 * size_of::<Distribution>()
        + 2 * size_of::<Anchor>();
    let limit = MAX_SEI_DETAIL_HEAP_BYTES / cost;
    assert!(limit < MAX_SEI_MESSAGES);
    let mut raw = message.repeat(limit + 1);
    raw.extend([132, 4, 1, 0x80, 0x12, 0x34, 0x80]);
    let sei = plain(Suffix, &raw).unwrap();
    assert_eq!(sei.messages.len(), limit);
    assert_eq!(sei.omitted_messages, 2);
    assert_eq!(
        sei.retained_heap_bytes(),
        sei.messages.capacity() * size_of::<SeiMessage<VvcSeiPayload>>()
            + limit * cost
            + sei.omitted_pu_payloads.capacity() * size_of::<(SeiPayload, u32)>()
            + sei.omitted_picture_signals.capacity()
                * size_of::<(u32, repetition::PictureSignal)>()
    );
    assert_eq!(sei.omitted_picture_signals.len(), 1);
    assert!(sei.picture_hashes().iter().eq([Crc(Monochrome(0x1234))]));
}

#[test]
fn projection_and_rotation_keep_cancellation_guard_bands_and_signed_endpoints() {
    let mut rbsp = vec![
        150, 3, 0x62, 6, 8, // persistent, gradual transition
        150, 3, 0x3f, 2, 4, // reserved bits and guard band type
        150, 1, 0x04, // no guard bands
        150, 1, 0xc0, // cancellation
        154, 13, 0x7f, // persistent rotation with ignored reserved bits
    ];
    for angle in [-11_796_480i32, 5_898_240, 11_796_479] {
        rbsp.extend(angle.to_be_bytes());
    }
    rbsp.extend([154, 1, 0xc0, 207, 0, 0x80]);
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (sei, tree) = valid(Prefix, &ebsp);
    assert_eq!(
        codec(&sei, 0),
        VvcSeiPayload::EquirectangularProjection(Some(VvcEquirectangularProjection {
            erp_persistence_flag: true,
            erp_reserved_zero_2bits: 0,
            guard_band: Some(VvcGuardBand {
                erp_guard_band_type: VvcGuardBandType::GradualTransition,
                erp_left_guard_band_width: 6,
                erp_right_guard_band_width: 8
            }),
        }))
    );
    let VvcSeiPayload::EquirectangularProjection(Some(erp)) = codec(&sei, 1) else {
        panic!()
    };
    assert_eq!(erp.erp_reserved_zero_2bits, 3);
    assert_eq!(
        erp.guard_band.unwrap().erp_guard_band_type,
        VvcGuardBandType::Reserved(7)
    );
    assert_eq!(
        node(&tree, "guard_band.erp_guard_band_type").span.start,
        BitPos::new(2, 5)
    );
    assert_eq!(sei.messages[2].interpreted_bits, 5);
    assert!(matches!(
        codec(&sei, 2),
        VvcSeiPayload::EquirectangularProjection(Some(VvcEquirectangularProjection {
            guard_band: None,
            ..
        }))
    ));
    assert_eq!(
        codec(&sei, 3),
        VvcSeiPayload::EquirectangularProjection(None)
    );
    assert_eq!(
        codec(&sei, 4),
        VvcSeiPayload::SphereRotation(Some(VvcSphereRotation {
            sphere_rotation_persistence_flag: true,
            sphere_rotation_reserved_zero_6bits: 63,
            yaw_rotation: -11_796_480,
            pitch_rotation: 5_898_240,
            roll_rotation: 11_796_479,
        }))
    );
    assert_eq!(
        node(&tree, "yaw_rotation").value,
        SyntaxValue::Int(-11_796_480)
    );
    assert_eq!(codec(&sei, 5), VvcSeiPayload::SphereRotation(None));
    assert_eq!(
        codec(&sei, 6),
        VvcSeiPayload::ConstrainedRaslEncodingIndication
    );
    let (suffix, _) = valid(Suffix, &ebsp);
    assert!(suffix.messages.iter().all(|m| m.data == SeiData::Opaque));
}

#[test]
fn shutter_interval_lookup_uses_fully_parsed_message_offsets_past_the_detail_limit() {
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        let start = raw.len() as u32;
        // A zero exposure is meaningful for computer-generated content.
        raw.extend([133, 12, 0x30, 205, 9, 0, 0, 3, 0xe8, 0x80, 0, 0, 0, 0x40]);
        raw.extend([149, 1, 0xc0, 0x80]);
        let messages = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw))
            .parsed
            .unwrap();
        let mut records = messages.layer_payloads(0);
        let (h, offset, ..) = records.next().unwrap();
        assert_eq!(offset, start + 5);
        let shutter = messages.shutter_interval_at(h, offset).unwrap();
        assert_eq!(shutter.sii_time_scale, 1000);
        assert_eq!(shutter.ticks(6), Some(0));
        assert_eq!(shutter.ticks(7), None);
        assert_eq!(messages.content_colour_volume_at(h, offset), None);
        let (h, offset, ..) = records.next().unwrap();
        assert_eq!(offset, start + 16);
        assert!(messages.shutter_interval_at(h, offset).is_none());
        assert_eq!(
            messages.content_colour_volume_at(h, offset),
            Some(VvcDisplayUpdate::Cancelled)
        );
    }
    // VTM 24.0 low-delay P with one input duration writes a variable
    // table with max=0. H.266 D.12.10 requires fixed syntax in that case.
    let rbsp = [205, 9, 1, 0x9b, 0xfc, 0xc0, 0, 0, 0x89, 0x54, 0x48, 0x80];
    for place in [Prefix, Suffix] {
        let messages = inspect(place, &rbsp).parsed.unwrap();
        let m = &messages.messages[0];
        assert!(
            messages
                .shutter_interval_at(m.header, m.rbsp_offset)
                .is_none()
        );
        assert_eq!(
            matches!(m.data, SeiData::Codec(VvcSeiPayload::Invalid(_))),
            place == Prefix
        );
    }
}

#[test]
fn shutter_intervals_are_bounded_and_keep_their_temporal_sublayer_indexes() {
    // Independent bit packing. At 1000 Hz the fixed exposure is 100 ticks.
    // For the two variable sublayers the clock measures 25 and 50 ticks.
    let rbsp = vec![
        205, 9, 0, 0, 3, 0xe8, 0x80, 0, 0, 0x32, 0x40, 205, 13, 0, 0, 3, 0xe8, 0x10, 0, 0, 1, 0x90,
        0, 0, 3, 0x28, 0x80,
    ];
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (sei, tree) = valid(Prefix, &ebsp);
    assert_eq!(
        codec(&sei, 0),
        VvcSeiPayload::ShutterInterval(VvcShutterInterval {
            sii_time_scale: 1000,
            duration: VvcShutterDuration::Fixed(100),
        })
    );
    assert_eq!(sei.messages[0].interpreted_bits, 65);
    assert_eq!(sei.messages[1].interpreted_bits, 100);
    let VvcSeiPayload::ShutterInterval(sii) = codec(&sei, 1) else {
        panic!()
    };
    let VvcShutterDuration::SubLayers(layers) = sii.duration else {
        panic!()
    };
    assert_eq!(layers.as_slice(), [25, 50]);
    assert_eq!(
        node(&tree, "sii_num_units_in_shutter_interval")
            .span
            .effective_bits,
        32
    );
    let last = node(
        &tree,
        "sublayer[1].sii_sub_layer_num_units_in_shutter_interval",
    );
    assert_eq!(last.value, SyntaxValue::UInt(50));
    assert_eq!(last.span.effective_bits, 32);
    assert_eq!(tree.node_at_bit(last.span.start), BitHit::Node(last.id));
    let (suffix, _) = valid(Suffix, &ebsp);
    assert!(suffix.messages.iter().all(|m| m.data == SeiData::Opaque));

    // Maximum permitted count. A shorter payload cannot take ticks from the
    // next SEI message, even if the following header would complete a value.
    let mut max = vec![205, 33, 0, 0, 0, 1, 0x60];
    max.extend([0; 27]);
    max.push(8);
    max.extend([207, 0, 0x80]);
    let (parsed, _) = valid(Prefix, &rbsp_vec_to_ebsp_bytes(max.clone()));
    let VvcSeiPayload::ShutterInterval(sii) = codec(&parsed, 0) else {
        panic!()
    };
    let VvcShutterDuration::SubLayers(layers) = sii.duration else {
        panic!()
    };
    assert_eq!(layers.as_slice(), [0; 7]);
    max.remove(34);
    max[1] -= 1;
    let bad = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(max));
    let parsed = bad.parsed.unwrap();
    assert_eq!(
        codec(&parsed, 0),
        VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
    );
    assert_eq!(
        node(
            &bad.tree,
            "sublayer[6].sii_sub_layer_num_units_in_shutter_interval"
        )
        .status,
        NodeStatus::Truncated
    );
    assert_eq!(
        codec(&parsed, 1),
        VvcSeiPayload::ConstrainedRaslEncodingIndication
    );
}

#[test]
fn alpha_uses_one_extra_endpoint_bit_and_handles_optional_clipping() {
    let rbsp = vec![
        165, 4, 0, 0, 0x80, 0x78, // straight, 8-bit samples, 9-bit endpoints
        165, 4, 0x14, 0xff, 0xc0, 1, // premultiplied, 10-bit, no clip
        165, 6, 0x2f, 0xff, 0xfe, 0xff, 0xff, 0xa0, // maximum depth
        165, 4, 0x70, 0, 0x7f, 0xd0, // reserved use is ignored
        165, 1, 0xc0, 0x80,
    ];
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (sei, tree) = valid(Prefix, &ebsp);
    let alpha = |i| {
        let VvcSeiPayload::AlphaChannel(Some(v)) = codec(&sei, i) else {
            panic!()
        };
        v
    };
    assert_eq!(
        alpha(0),
        VvcAlphaChannel {
            alpha_channel_use_idc: VvcAlphaUse::Straight,
            alpha_channel_bit_depth_minus8: 0,
            alpha_transparent_value: 0,
            alpha_opaque_value: 256,
            alpha_channel_incr_flag: true,
            alpha_channel_clip_type_flag: Some(true),
        }
    );
    assert_eq!(alpha(1).alpha_channel_use_idc, VvcAlphaUse::Premultiplied);
    assert_eq!(alpha(1).alpha_transparent_value, 1023);
    assert_eq!(alpha(1).alpha_channel_clip_type_flag, None);
    assert_eq!(alpha(2).alpha_transparent_value, u16::MAX);
    assert_eq!(alpha(2).alpha_channel_clip_type_flag, Some(false));
    assert_eq!(alpha(3).alpha_channel_use_idc, VvcAlphaUse::Reserved(7));
    assert_eq!(codec(&sei, 4), VvcSeiPayload::AlphaChannel(None));
    for (i, width) in [9, 11, 16].into_iter().enumerate() {
        let value = node(
            &tree,
            &format!("message[{i}].payload.alpha_channel_info.alpha_opaque_value"),
        );
        assert_eq!(value.span.effective_bits, width);
        assert_eq!(tree.node_at_bit(value.span.start), BitHit::Node(value.id));
    }
    assert_eq!(valid(Suffix, &ebsp).0.messages[0].data, SeiData::Opaque);
}

#[test]
fn extended_drap_identifiers_keep_both_the_zero_irap_and_all_eight_slots() {
    let mut rbsp = vec![206, 6, 0, 0, 0x80, 0, 0, 0, 206, 20, 0xff, 0xff, 0x7f, 0xff];
    for id in [0u16, 1, 12, 9, 18, 7, 11, 0xffff] {
        rbsp.extend(id.to_be_bytes());
    }
    rbsp.push(0x80);
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (sei, tree) = valid(Prefix, &ebsp);
    let VvcSeiPayload::ExtendedDrap(first) = codec(&sei, 0) else {
        panic!()
    };
    assert!(first.edrap_leading_pictures_decodable_flag);
    assert_eq!(first.reference_ids(), [0]);
    let VvcSeiPayload::ExtendedDrap(last) = codec(&sei, 1) else {
        panic!()
    };
    assert_eq!(last.edrap_rap_id_minus1, u16::MAX);
    assert_eq!(last.edrap_reserved_zero_12bits, 0xfff);
    assert_eq!(last.reference_ids(), [0, 1, 12, 9, 18, 7, 11, 0xffff]);
    let value = node(&tree, "reference[7].edrap_ref_rap_id");
    assert_eq!(value.value, SyntaxValue::UInt(0xffff));
    assert_eq!(value.span.effective_bits, 16);
    assert_eq!(valid(Suffix, &ebsp).0.messages[1].data, SeiData::Opaque);
}

#[test]
fn vtm_frame_packing_preserves_grid_codes_and_physical_escapes() {
    use VvcConstituentFrame::{Frame0, Frame1};
    // VTM 24.0 --SEIFramePacking=1 --SEIFramePackingInterpretation=1,
    // --SEIFramePackingType=3 / 4. NAL header 00 b9 excluded.
    for (kind, interpretation, expected) in [(0x81, 0x81, (4, 8)), (0x82, 0x01, (8, 4))] {
        let ebsp = [45, 6, kind, interpretation, 0, 0, 3, 0, 2, 0x80];
        let (sei, tree) = valid(Prefix, &ebsp);
        let (header, offset, ..) = sei.layer_payloads(0).next().unwrap();
        assert_eq!(offset, 2);
        let packing = sei.frame_packing_at(header, offset).unwrap();
        assert!(!packing.ignored());
        let p = packing.arrangement.unwrap();
        assert_eq!(p.grid.unwrap().fp_frame0_grid_position_x, 0);
        assert_eq!(p.grid_position(Frame0), Some(expected));
        assert_eq!(p.grid_position(Frame1), Some(expected));
        assert_eq!(p.temporal_frame(), None);
        assert_eq!(tree.ebsp_escapes.as_slice(), [6]);
        let persistent = node(&tree, "fp_arrangement_persistence_flag");
        assert_eq!(persistent.span.start, BitPos::new(8, 6));
        assert_eq!(
            tree.node_at_bit(persistent.span.start),
            BitHit::Node(persistent.id)
        );
    }
}

#[test]
fn frame_packing_nested_lookup_outlives_the_detail_budget() {
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        let start = raw.len() as u32;
        raw.extend([133, 7, 0x30, 45, 4, 0x82, 0x81, 0, 2, 0x80]);
        let sei = inspect(Prefix, &raw).parsed.unwrap();
        let (header, offset, ..) = sei.layer_payloads(0).next().unwrap();
        assert_eq!(offset, start + 5);
        let p = sei.frame_packing_at(header, offset).unwrap();
        assert_eq!(
            p.arrangement.unwrap().temporal_frame(),
            Some(VvcConstituentFrame::Frame1)
        );
        assert_eq!(sei.frame_packing_at(header, offset + 1), None);
        assert_eq!(sei.omitted_arrays.len(), usize::from(skip != 0));
    }
}

#[test]
fn frame_packing_keeps_optional_grids_reserved_codes_and_cancelled_identifiers() {
    let rbsp = vec![
        45, 6, 0x81, 0x81, 0x09, 0x23, 0xfc, 0x03, // side by side
        45, 4, 0x82, 0x42, 0x08, 0x02, // quincunx
        45, 4, 0x82, 0x80, 0x18, 0x02, // temporal
        45, 6, 0x83, 0x84, 0x09, 0x23, 0xfc, 0x02, // reserved type and content
        45, 1, 0xf0, // cancel, aspect ratio after upconversion
        45, 3, 0, 0x80, 0xf0, // reserved identifier 256
        45, 9, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff, 0xc0, // maximum identifier
        0x80,
    ];
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (sei, tree) = valid(Prefix, &ebsp);
    let packing = |i| {
        let VvcSeiPayload::FramePacking(v) = codec(&sei, i) else {
            panic!()
        };
        v
    };
    let side = packing(0).arrangement.unwrap();
    use VvcConstituentFrame::{Frame0, Frame1};
    assert_eq!(side.grid_position(Frame0), Some((4, 8)));
    assert_eq!(side.grid_position(Frame1), None);
    assert_eq!(side.flipped_frame(), None);
    assert_eq!(
        VvcPackingParameters {
            fp_spatial_flipping_flag: true,
            ..side
        }
        .flipped_frame(),
        Some(Frame1)
    );
    assert_eq!(side.fp_arrangement_type, VvcPackingType::SideBySide);
    assert_eq!(
        side.fp_content_interpretation_type,
        VvcStereoViews::LeftThenRight
    );
    assert_eq!(
        side.grid,
        Some(VvcPackingGrid {
            fp_frame0_grid_position_x: 4,
            fp_frame0_grid_position_y: 8,
            fp_frame1_grid_position_x: 15,
            fp_frame1_grid_position_y: 15,
        })
    );
    assert_eq!(
        node(&tree, "grid.fp_frame0_grid_position_x").span.start,
        BitPos::new(4, 6)
    );
    let top = packing(1).arrangement.unwrap();
    assert_eq!(top.fp_arrangement_type, VvcPackingType::TopBottom);
    assert!(top.fp_quincunx_sampling_flag && top.grid.is_none());
    assert_eq!(top.grid_position(Frame0), None);
    let temporal = packing(2).arrangement.unwrap();
    assert_eq!(
        temporal.fp_arrangement_type,
        VvcPackingType::TemporalInterleaving
    );
    assert!(temporal.fp_current_frame_is_frame0_flag && temporal.grid.is_none());
    assert_eq!(temporal.temporal_frame(), Some(Frame0));
    assert_eq!(
        VvcPackingParameters {
            fp_spatial_flipping_flag: true,
            ..temporal
        }
        .flipped_frame(),
        None
    );
    assert_eq!(
        [0, 1, 2, 3, 4, 5, 6].map(|i| packing(i).ignored()),
        [false, false, false, true, false, true, true]
    );
    let reserved = packing(3).arrangement.unwrap();
    assert_eq!(reserved.fp_arrangement_type, VvcPackingType::Reserved(7));
    assert_eq!(
        reserved.fp_content_interpretation_type,
        VvcStereoViews::Reserved(4)
    );
    assert_eq!(
        packing(4),
        VvcFramePacking {
            fp_arrangement_id: VvcPackingId::Application(0),
            arrangement: None,
            fp_upsampled_aspect_ratio_flag: true
        }
    );
    assert_eq!(packing(5).fp_arrangement_id, VvcPackingId::Reserved(256));
    assert_eq!(
        packing(6).fp_arrangement_id,
        VvcPackingId::Reserved(u32::MAX - 1)
    );
    assert_eq!(sei.messages[6].interpreted_bits, 65);
    assert_eq!(valid(Suffix, &ebsp).0.messages[0].data, SeiData::Opaque);
}

#[test]
fn mounted_ebsp_offsets_and_diagnostics_include_the_enclosing_prefix_once() {
    use wire_codec::{StructSchema, WireInspectWith};

    #[derive(WireSchema)]
    #[wire(
        local,
        name = "sei_fixture",
        doc = "Test record with a two-byte prefix."
    )]
    struct Record {
        /// Prefix before the SEI byte domain.
        #[wire(local)]
        prefix: u16,
        /// Escaped NAL body.
        #[wire(local)]
        body: VvcSeiMessages,
    }

    impl WireInspectWith<VvcSei> for Record {
        type Error = SeiError;
        const SCHEMA: &'static StructSchema = &Record::SCHEMA;

        fn decode_wire_with<C: ByteCursor>(c: &mut C, placement: VvcSei) -> Result<Self, SeiError> {
            Ok(Self {
                prefix: c.u16_be(Self::F.prefix)?,
                body: placement.read(c, Self::F.body)?,
            })
        }
    }

    let raw = [
        0, 0xc1, 132, 6, 2, 0x80, 0, 0, 3, 1, 2, 132, 3, 1, 0x80, 0x66, 0x80,
    ];
    let report = Record::inspect_slice_with(&raw, Suffix);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.prefix, 0xc1);
    assert_eq!(parsed.body, plain(Suffix, &raw[2..]).unwrap());
    assert!(
        parsed
            .body
            .picture_hashes()
            .iter()
            .eq([Checksum(Monochrome(0x102)), Invalid])
    );
    assert_eq!(report.tree.ebsp_escapes, [8]);
    let checksum = node(&report.tree, "component[0].dph_sei_picture_checksum");
    assert_eq!(checksum.span.byte_range(), 6..11);
    assert_eq!(checksum.span.effective_bits, 32);
    assert_eq!(
        report.tree.node_at_bit(BitPos::new(8, 0)),
        BitHit::EmulationPreventionByte {
            byte: 8,
            enclosing_node: Some(checksum.id),
        }
    );
    let truncated = node(&report.tree, "component[0].dph_sei_picture_crc");
    assert_eq!(truncated.status, NodeStatus::Truncated);
    assert_eq!(truncated.span.byte_range(), 15..16);
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].span, truncated.span);
    assert_eq!(report.tree.diagnostics[0].node_id, truncated.id);
    assert_eq!(
        node(&report.tree, "rbsp_stop_one_bit").span.start,
        BitPos::new(16, 0)
    );
}

mod buffering;
mod dui;
mod nesting;
mod picture_timing;
mod subpicture;

#[test]
fn dependent_rap_lookup_keeps_the_original_offsets_and_placement() {
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        raw.extend([42, 4, 0, 0, 1, 2]); // one EPB before the nested signals
        let start = raw.len() as u32;
        raw.extend([133, 3, 0x30, 145, 0]); // zero bytes at the wrapper end
        raw.extend([133, 9, 0x18, 206, 6, 0xff, 0xff, 0x80, 0, 0, 0, 0x80]);
        let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
        let sei = report.parsed.unwrap();
        let mut signals = sei.layer_payloads(2).map(|(h, offset, layers, _)| {
            (
                offset - start,
                layers & 0xf,
                sei.dependent_rap_at(h, offset).unwrap(),
            )
        });
        assert_eq!(signals.next(), Some((5, 12, VvcDependentRap::Drap)));
        let Some((10, 4, VvcDependentRap::Extended(info))) = signals.next() else {
            panic!("expected the second wrapper's EDRAP")
        };
        assert_eq!(info.edrap_rap_id_minus1, u16::MAX);
        assert!(info.edrap_leading_pictures_decodable_flag);
        assert_eq!(info.reference_ids(), [0]);
        assert_eq!(signals.next(), None);
        if skip == 0 {
            assert!(sei.omitted_picture_signals.is_empty());
            let id = node(&report.tree, "edrap_rap_id_minus1");
            assert_eq!(id.span.start, BitPos::new(start + 11, 0));
            assert_eq!(id.span.effective_bits, 16);
            assert_eq!(report.tree.node_at_bit(id.span.start), BitHit::Node(id.id));
        } else {
            assert_eq!(sei.omitted_picture_signals.len(), 2);
        }
    }
    for (placement, raw) in [
        (Suffix, &[145, 0, 0x80][..]),
        (Suffix, &[206, 6, 1, 1, 1, 1, 1, 1, 0x80]),
        (Prefix, &[206, 1, 0x80, 0x80]),
    ] {
        let sei = inspect(placement, raw).parsed.unwrap();
        let m = &sei.messages[0];
        assert!(sei.dependent_rap_at(m.header, m.rbsp_offset).is_none());
    }
}

#[test]
fn frame_field_lookup_uses_typed_prefix_values_at_the_original_logical_offsets() {
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        raw.extend([42, 4, 0, 0, 1, 2]); // one EPB before the nested frame
        let start = raw.len() as u32;
        raw.extend([133, 5, 0x30, 168, 2, 0, 0x34]); // reserved scan code
        raw.extend([168, 1, 0x92, 0x80]);
        let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
        let sei = report.parsed.unwrap();
        let values = sei.layer_payloads(2).map(|(h, offset, layers, _)| {
            (
                offset - start,
                layers & 0xf,
                sei.frame_field_at(h, offset).unwrap().ffi_source_scan_type,
            )
        });
        assert!(values.eq([
            (5, 12, VvcSourceScanType::Reserved),
            (9, 4, VvcSourceScanType::Unspecified)
        ]));
        if skip == 0 {
            assert!(sei.omitted_picture_signals.is_empty());
            let scan = node(&report.tree, "ffi_source_scan_type");
            assert_eq!(scan.span.start, BitPos::new(start + 7, 2));
            assert_eq!(scan.span.effective_bits, 2);
            assert_eq!(
                report.tree.node_at_bit(scan.span.start),
                BitHit::Node(scan.id)
            );
        } else {
            assert_eq!(sei.omitted_picture_signals.len(), 2);
            assert_eq!(
                sei.retained_heap_bytes(),
                buffer_bytes(&sei.messages)
                    + buffer_bytes(&sei.omitted_pu_payloads)
                    + buffer_bytes(&sei.omitted_picture_signals)
                    + sei.omitted_targets.as_ref().unwrap().heap_bytes()
            );
        }
    }
    for (place, payload) in [(Suffix, 0x92), (Prefix, 0)] {
        let sei = inspect(place, &[168, 1, payload, 0x80]).parsed.unwrap();
        let m = &sei.messages[0];
        assert!(sei.frame_field_at(m.header, m.rbsp_offset).is_none());
    }
}

#[test]
fn layer_content_uses_original_masks_and_ranges_past_the_detail_budget() {
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        raw.extend([42, 4, 0, 0, 1, 2]);
        let start = raw.len() as u32;
        raw.extend([133, 5, 0x54, 0xb6, 147, 1, 18]); // subpictures 3, 1
        raw.extend([133, 5, 0x08, 0x38, 147, 1, 16]); // additional layer 3
        raw.extend([133, 4, 0x30, 147, 1, 9]); // all from layer 2
        raw.extend([147, 1, 14, 0x80]);
        let input = rbsp_vec_to_ebsp_bytes(raw);
        let messages = inspect(Prefix, &input).parsed.unwrap();
        assert!(
            messages
                .layer_payloads(2)
                .map(|(header, offset, ..)| {
                    messages
                        .alternative_transfer_at(header, offset)
                        .unwrap()
                        .preferred_transfer_characteristics
                        .as_u8()
                })
                .eq([18, 16, 9, 14])
        );
        assert!(
            messages
                .layer_payloads(2)
                .map(|(h, offset, layers, ids)| (h.kind, offset - start, layers & 0x3f, ids))
                .eq([
                    (147, 6, 4, &[3, 1][..]),
                    (147, 13, 12, &[]),
                    (147, 19, 60, &[]),
                    (147, 22, 4, &[])
                ])
        );
        assert_eq!(messages.omitted_targets.is_some(), skip != 0);
        if let Some(targets) = &messages.omitted_targets {
            assert_eq!(
                messages.retained_heap_bytes(),
                buffer_bytes(&messages.messages)
                    + buffer_bytes(&messages.omitted_pu_payloads)
                    + buffer_bytes(&messages.omitted_picture_signals)
                    + targets.heap_bytes()
            );
        }
    }
}

#[test]
fn layer_content_target_budget_includes_retained_and_omitted_wrappers() {
    let limit = VvcSeiMessages::MAX_LAYER_TARGETS;
    // 16 four-bit subpicture IDs, 0 through 15, one nested type 147.
    let wrapper = [
        133, 14, 0x50, 0x81, 0, 0x48, 0xd1, 0x59, 0xe2, 0x6a, 0xf3, 0x7b, 0xe0, 147, 1, 18,
    ];
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        raw.extend(wrapper.repeat(limit / 16));
        raw.push(0x80);
        let parsed = plain(Prefix, &raw).unwrap();
        assert_eq!(
            parsed
                .layer_payloads(0)
                .map(|(_, _, _, ids)| ids.len())
                .sum::<usize>(),
            limit
        );
        raw.pop();
        raw.extend([133, 5, 0x5a, 0x60, 147, 1, 18, 0x80]);
        assert!(matches!(inspect(Prefix,&raw).parsed,
            Err(SeiError::Framing(WireCodecError::LengthOverflow {value,max}))
            if value==limit+1 && max==limit));
    }
}

#[test]
fn ccv_lookup_keeps_original_ranges_and_charges_omitted_numeric_updates_once() {
    use VvcDisplayUpdate::{Cancelled, Signalled};
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        let start = raw.len() as u32;
        raw.extend([133, 8, 0x30, 149, 5, 0x44, 0, 0, 0, 11, 149, 1, 0xc0, 0x80]);
        let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
        let sei = report.parsed.unwrap();
        let mut updates = sei
            .layer_payloads(0)
            .map(|(h, offset, ..)| (offset - start, sei.content_colour_volume_at(h, offset)));
        let Some((5, Some(Signalled(volume)))) = updates.next() else {
            panic!()
        };
        assert!(volume.ccv_persistence_flag);
        assert_eq!(volume.ccv_avg_luminance_value, Some(11));
        assert_eq!(updates.next(), Some((12, Some(Cancelled))));
        assert!(updates.next().is_none());
        if skip == 0 {
            assert!(sei.omitted_arrays.is_empty());
            let avg = node(&report.tree, "ccv_avg_luminance_value");
            assert_eq!(avg.span.byte_range(), 6..11);
            assert_eq!(avg.span.effective_bits, 32);
            assert_eq!(
                report.tree.node_at_bit(avg.span.start),
                BitHit::Node(avg.id)
            );
            assert_eq!(report.tree.ebsp_escapes.as_slice(), [8]);
        } else {
            assert_eq!(sei.omitted_arrays.len(), 2);
            assert_eq!(
                sei.retained_heap_bytes(),
                buffer_bytes(&sei.messages)
                    + buffer_bytes(&sei.omitted_pu_payloads)
                    + buffer_bytes(&sei.omitted_arrays)
                    + sei.omitted_targets.as_ref().unwrap().heap_bytes()
            );
        }
    }
    for (place, bad) in [(Suffix, 0xc0), (Prefix, 0)] {
        let sei = inspect(place, &[149, 1, bad, 0x80]).parsed.unwrap();
        let m = &sei.messages[0];
        assert!(
            sei.content_colour_volume_at(m.header, m.rbsp_offset)
                .is_none()
        );
    }
}

#[test]
fn ccv_numeric_updates_do_not_bypass_the_per_nal_payload_limit() {
    let limit = VvcSeiMessages::MAX_PU_PAYLOADS;
    let mut raw = [149, 1, 0xc0].repeat(limit);
    raw.push(0x80);
    let messages = plain(Prefix, &raw).unwrap();
    assert_eq!(messages.omitted_arrays.len(), limit - MAX_SEI_MESSAGES);
    raw.pop();
    raw.extend([149, 1, 0xc0, 0x80]);
    assert!(matches!(plain(Prefix,&raw),
        Err(SeiError::Framing(WireCodecError::LengthOverflow {value,max}))
        if value==limit+1 && max==limit));
}
