use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitPos, BitSpan, ByteReader, ByteWriter, NodeStatus, SyntaxTree, SyntaxValue,
    WireDecode, WireDecodeWith, WireEncode, WireEncodeWith, WireFrame, WireInspect,
    WireInspectWith,
};

use crate::{
    errors::MoqFormatError,
    loc::LocProperty,
    primitives::{
        GroupId, Location, ObjectId, PublisherPriority, RequestId, SubgroupId, TrackAlias,
    },
    transport::{
        error_codes::SessionErrorCode,
        kvp::{RawKeyValuePair, RawParamValue},
        params::GroupOrder,
    },
};

use super::{
    FetchHeader, FetchObjectRecord, FetchRangeKind, FetchStreamState, ObjectDatagram,
    ObjectPropertyMode::Opaque, ObjectStatus, SubgroupIdMode, SubgroupObjectRecord,
    UniStreamHeader, validate_opaque_properties,
};

fn location(group: u64, object: u64) -> Location {
    Location {
        group: GroupId(group),
        object: ObjectId(object),
    }
}

fn object(g: u64, s: Option<u64>, o: u64, p: u8, data: &'static [u8]) -> FetchObjectRecord {
    FetchObjectRecord::Object {
        group_id: GroupId(g),
        subgroup_id: s.map(SubgroupId),
        object_id: ObjectId(o),
        publisher_priority: PublisherPriority(p),
        properties: Vec::new(),
        payload: Bytes::from_static(data),
    }
}

fn gap(kind: FetchRangeKind, group: u64, object: u64) -> FetchObjectRecord {
    FetchObjectRecord::EndOfRange {
        kind,
        end: location(group, object),
    }
}

fn assert_coverage(tree: &SyntaxTree, len: usize) {
    assert_eq!(tree.root().unwrap().span, BitSpan::from_byte_range(0, len));
    assert!(!tree.output_budget_exhausted);
    for parent in &tree.nodes {
        let mut end = parent.span.start;
        for child in tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id) && n.span.wire_bits() != 0)
        {
            assert_eq!(child.span.start, end, "gap or overlap at {}", child.name());
            assert!(child.span.end <= parent.span.end);
            end = child.span.end;
        }
        if end != parent.span.start {
            assert_eq!(end, parent.span.end, "unclaimed tail of {}", parent.name());
        }
    }
}

fn encode(state: &mut FetchStreamState, record: &FetchObjectRecord) -> Bytes {
    let mut buf = BytesMut::new();
    state
        .encode(record, &mut ByteWriter::new(&mut buf))
        .unwrap();
    buf.freeze()
}

fn vectors(order: GroupOrder, entries: &[(&[u8], FetchObjectRecord)]) {
    let mut tx = FetchStreamState::new(order);
    let mut rx = FetchStreamState::new(order);
    let mut stream = BytesMut::from(
        entries
            .iter()
            .flat_map(|(b, _)| b.iter().copied())
            .collect::<Vec<_>>()
            .as_slice(),
    );
    for &(raw, ref expected) in entries {
        let prior = rx.clone();
        for cut in 0..raw.len() {
            let prefix = &raw[..cut];
            let mut buf = BytesMut::from(prefix);
            let capacity = buf.capacity();
            assert_eq!(rx.try_decode(&mut buf).unwrap(), None, "{raw:x?} at {cut}");
            assert_eq!(rx, prior);
            assert_eq!(buf, prefix);
            assert_eq!(buf.capacity(), capacity);
            let mut reader = ByteReader::from_slice(prefix);
            let plain = FetchObjectRecord::decode_with(&mut reader, &rx).unwrap_err();
            let (report, left) =
                FetchObjectRecord::inspect_prefix_with(Bytes::copy_from_slice(prefix), &rx);
            assert_eq!(
                std::mem::discriminant(&report.parsed.unwrap_err()),
                std::mem::discriminant(&plain)
            );
            assert_eq!(reader.remaining(), left.len());
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated)
            );
            let split = crate::transport::SplitBytes(prefix, &raw[cut..]);
            assert_eq!(
                FetchObjectRecord::decode_with_exact(split, &rx).unwrap(),
                *expected
            );
        }

        let (report, remaining) =
            FetchObjectRecord::inspect_prefix_with(Bytes::copy_from_slice(&stream), &rx);
        assert_eq!(report.parsed.unwrap(), *expected);
        assert_eq!(remaining, &stream[raw.len()..]);
        assert_coverage(&report.tree, raw.len());
        assert_eq!(
            FetchObjectRecord::decode_with_exact(raw, &rx).unwrap(),
            *expected
        );
        assert_eq!(encode(&mut tx, expected), raw);
        let address = stream.as_ptr();
        let record = rx.try_decode(&mut stream).unwrap().unwrap();
        assert_eq!(record, *expected);
        if let FetchObjectRecord::Object { payload, .. } = &record
            && !payload.is_empty()
        {
            assert_eq!(
                payload.as_ptr(),
                address.wrapping_add(raw.len() - payload.len())
            );
        }
        assert_eq!(stream, remaining);
        assert_eq!(tx, rx);
    }
    assert!(stream.is_empty());
    assert_eq!(rx.try_decode(&mut stream).unwrap(), None);
}

#[test]
fn shared_fetch_preserves_empty_payloads_prior_subgroups_and_range_boundaries() {
    use crate::tests::INTEROP;

    let header = UniStreamHeader::Fetch(FetchHeader {
        request_id: RequestId(128),
    });
    assert_eq!(
        UniStreamHeader::decode_exact(INTEROP.fetch_header.as_slice()).unwrap(),
        header
    );
    assert_eq!(
        header.encode_to_bytes().unwrap().as_ref(),
        INTEROP.fetch_header.as_slice()
    );
    let [first, empty, unknown, skipped, group_end, next, track_end] = &INTEROP.fetch_records;
    vectors(
        GroupOrder::Ascending,
        &[
            (
                first,
                FetchObjectRecord::Object {
                    group_id: GroupId(42),
                    subgroup_id: Some(SubgroupId(2)),
                    object_id: ObjectId(7),
                    publisher_priority: PublisherPriority(128),
                    properties: vec![LocProperty::Timestamp(10)],
                    payload: Bytes::from_static(b"X"),
                },
            ),
            (empty, object(42, Some(2), 8, 128, b"")),
            (unknown, gap(FetchRangeKind::Unknown, 42, 10)),
            (skipped, object(42, Some(3), 13, 128, b"Y")),
            (group_end, FetchObjectRecord::EndOfGroup),
            (next, object(43, Some(0), 0, 128, b"Z")),
            (track_end, FetchObjectRecord::EndOfTrack),
        ],
    );
}

#[test]
fn ascending_fetch_uses_distinct_delta_biases_and_keeps_the_last_actual_fields() {
    vectors(
        GroupOrder::Ascending,
        &[
            (
                &[0x1f, 9, 3, 5, 0xf7, 1, b'a'],
                object(9, Some(3), 5, 0xf7, b"a"),
            ),
            (&[0x01, 0], object(9, Some(3), 6, 0xf7, b"")),
            (&[0x06, 0, 1, b'b'], object(9, Some(4), 8, 0xf7, b"b")),
            (&[0x81, 0x0c, 0, 1], gap(FetchRangeKind::Unknown, 9, 10)),
            (&[0x82, 0x0c, 2, 6], gap(FetchRangeKind::TimedOut, 11, 6)),
            (&[0x01, 0], object(11, Some(4), 7, 0xf7, b"")),
            // Missing Object ID means prior + 1 even in a different group.
            (&[0x09, 0, 0], object(12, Some(4), 8, 0xf7, b"")),
            (&[0x80, 0x80], FetchObjectRecord::EndOfGroup),
            (&[0x0d, 0, 0, 0], object(13, Some(4), 0, 0xf7, b"")),
            (&[0x80, 0x81], FetchObjectRecord::EndOfTrack),
        ],
    );
}

#[test]
fn descending_fetch_inherits_locations_from_leading_gaps_and_keeps_objects_ascending() {
    vectors(
        GroupOrder::Descending,
        &[
            (&[0x84, 0x0c, 7, 8], gap(FetchRangeKind::Gone, 7, 8)),
            (&[0x80, 0x8c, 0, 1], gap(FetchRangeKind::NonExistent, 7, 10)),
            (&[0x10, 9, 0], object(7, Some(0), 11, 9, b"")),
            // End of Track still permits earlier groups in descending order.
            (&[0x80, 0x81], FetchObjectRecord::EndOfTrack),
            (&[0x0e, 1, 4, 0], object(5, Some(1), 4, 9, b"")),
            (&[0x40, 1, b'x'], object(5, None, 5, 9, b"x")),
            (&[0x40, 0], object(5, None, 6, 9, b"")),
            (&[0x80, 0x80], FetchObjectRecord::EndOfGroup),
            (&[0x80, 0x8c, 1, 2], gap(FetchRangeKind::NonExistent, 4, 2)),
            (&[0x00, 1, b'c'], object(4, Some(0), 3, 9, b"c")),
        ],
    );
}

#[test]
fn descending_fetch_cannot_move_the_end_of_track_before_an_observed_object() {
    for end_sent in [false, true] {
        let mut state = FetchStreamState::new(GroupOrder::Descending);
        encode(&mut state, &object(9, None, 0, 1, b""));
        if end_sent {
            encode(&mut state, &FetchObjectRecord::EndOfTrack);
        }
        encode(&mut state, &object(8, None, 0, 1, b""));
        assert_rejected(
            &state,
            &[0x80, 0x81],
            SessionErrorCode::MalformedObject,
            "serialization_flags",
        );
        let before = state.clone();
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(
            state
                .encode_opaque(
                    &FetchObjectRecord::EndOfTrack,
                    &mut ByteWriter::new(&mut output),
                    &Bytes::new()
                )
                .is_err()
        );
        assert_eq!(state, before);
        assert_eq!(output.as_ref(), b"prefix");
        encode(&mut state, &FetchObjectRecord::EndOfGroup);
    }
}

#[test]
fn every_ordinary_flag_combination_selects_exactly_the_fields_in_tables_9_and_10() {
    for order in [GroupOrder::Ascending, GroupOrder::Descending] {
        let mut prior = FetchStreamState::new(order);
        encode(&mut prior, &object(9, Some(5), 4, 17, b""));
        for flags in 0..=0x7fu8 {
            let datagram = flags & 0x40 != 0;
            let mode = flags & 3;
            let mut raw = vec![flags];
            let group = if flags & 8 != 0 {
                raw.push(1);
                if order == GroupOrder::Ascending {
                    11
                } else {
                    7
                }
            } else {
                9
            };
            let subgroup = if datagram {
                None
            } else {
                Some(match mode {
                    0 => 0,
                    1 => 5,
                    2 => 6,
                    _ => {
                        raw.push(9);
                        9
                    }
                })
            };
            let id = if flags & 4 != 0 {
                raw.push(2);
                if group == 9 { 8 } else { 2 }
            } else {
                5
            };
            let priority = if flags & 0x10 != 0 {
                raw.push(0x80);
                0x80
            } else {
                17
            };
            let mut expected = object(group, subgroup, id, priority, b"z");
            if flags & 0x20 != 0 {
                raw.extend_from_slice(&[2, 16, 5]);
                if let FetchObjectRecord::Object { properties, .. } = &mut expected {
                    properties.push(LocProperty::Timestamp(5));
                }
            }
            raw.extend_from_slice(&[1, b'z']);
            let report = FetchObjectRecord::inspect_slice_with(&raw, &prior);
            assert_eq!(report.parsed.unwrap(), expected, "{flags:#x}");
            let code = report.tree.find_by_path("serialization_flags").unwrap();
            assert_eq!(code.value, SyntaxValue::UInt(flags.into()));
            assert_eq!(code.value_info().unwrap().label, "Object");
            assert_coverage(&report.tree, raw.len());
            let mut input = BytesMut::from(raw.as_slice());
            let mut state = prior.clone();
            assert_eq!(state.try_decode(&mut input).unwrap().unwrap(), expected);
            assert!(input.is_empty());
            if datagram {
                raw[0] &= !3;
            }
            assert_eq!(encode(&mut prior.clone(), &expected), raw);

            let first = FetchStreamState::new(order);
            let valid_first = flags & 0x1c == 0x1c && (datagram || mode == 0 || mode == 3);
            let decoded = FetchObjectRecord::decode_with_exact(&raw[..], &first);
            assert_eq!(decoded.is_ok(), valid_first, "{flags:#x}");
            if !valid_first {
                assert!(matches!(decoded, Err(MoqFormatError::MalformedObject(_))));
            }
        }
    }
}

fn assert_rejected(state: &FetchStreamState, raw: &[u8], code: SessionErrorCode, field: &str) {
    let mut rx = state.clone();
    let mut buf = BytesMut::from(raw);
    let err = rx.try_decode(&mut buf).unwrap_err();
    assert_eq!(err.session_error_code(), code, "{raw:x?}");
    assert_eq!(buf, raw);
    assert_eq!(&rx, state);
    let mut reader = ByteReader::from_slice(raw);
    let err = FetchObjectRecord::decode_with(&mut reader, state).unwrap_err();
    assert_eq!(err.session_error_code(), code);
    let (report, remaining) =
        FetchObjectRecord::inspect_prefix_with(Bytes::copy_from_slice(raw), state);
    assert_eq!(report.parsed.unwrap_err().session_error_code(), code);
    assert_eq!(reader.remaining(), remaining.len());
    let node = report.tree.find_by_path(field).unwrap();
    assert_eq!(node.status, NodeStatus::Invalid, "{field}, {raw:x?}");
    assert!(report.tree.diagnostics.iter().any(|d| d.span == node.span));
}

#[test]
fn indicators_and_empty_or_datagram_history_cannot_invent_prior_fields() {
    let mut state = FetchStreamState::new(GroupOrder::Ascending);
    let reject = |state: &FetchStreamState, bytes: &[u8]| {
        assert_rejected(
            state,
            bytes,
            SessionErrorCode::MalformedObject,
            "serialization_flags",
        );
    };
    for bytes in [
        &[0x80, 0x80][..],
        &[0x80, 0x81],
        &[0x80, 0x82],
        &[0x80, 0xff],
        &[0xff; 9],
        &[0x1d],
        &[0x1e],
        &[0x0c],
        &[0x10],
        &[0x14],
        &[0x18],
    ] {
        reject(&state, bytes);
    }
    encode(&mut state, &gap(FetchRangeKind::Unknown, 0, 4));
    for flags in [0x00, 0x01, 0x11, 0x12, 0x40] {
        reject(&state, &[flags]);
    }
    reject(&state, &[0x80, 0x80]);
    encode(&mut state, &object(0, None, 5, 0, b""));
    reject(&state, &[0x01]);
    reject(&state, &[0x02]);
    encode(&mut state, &gap(FetchRangeKind::TimedOut, 0, 6));
    reject(&state, &[0x01]);
    encode(&mut state, &object(0, Some(1), 7, 0, b""));
    encode(&mut state, &FetchObjectRecord::EndOfTrack);
    reject(&state, &[0x0c, 0, 0, 0]);
    reject(&state, &[0x80, 0x81]);
}

#[test]
fn fetch_limits_use_the_full_u64_domain_and_never_wrap() {
    let max = u64::MAX;
    let mut full = vec![0x1f];
    full.extend_from_slice(&[0xff; 27]); // three independent 9-octet vi64s
    full.extend_from_slice(&[255, 0]);
    vectors(
        GroupOrder::Ascending,
        &[(&full, object(max, Some(max), max, 255, b""))],
    );
    let mut asc = FetchStreamState::new(GroupOrder::Ascending);
    encode(&mut asc, &object(max, Some(max), max, 255, b""));
    let overflow = SessionErrorCode::DeltaEncodingOverflow;
    for (raw, field) in [
        (&[0x08, 0][..], "group_id_delta"),
        (&[0x00], "serialization_flags"),
        (&[0x02], "serialization_flags"),
        (&[0x04, 0], "object_id_delta"),
        (&[0x81, 12, 1], "group_id_delta"),
        (&[0x82, 12, 0, 0], "object_id_delta"),
    ] {
        assert_rejected(&asc, raw, overflow, field);
    }
    let mut desc = FetchStreamState::new(GroupOrder::Descending);
    encode(&mut desc, &object(0, Some(max), 0, 2, b""));
    assert_rejected(&desc, &[0x0c, 0], overflow, "group_id_delta");
    assert_rejected(&desc, &[0x80, 0x8c, 1], overflow, "group_id_delta");
    assert_rejected(&desc, &[0x02], overflow, "serialization_flags");
    let mut large = vec![0x04];
    large.extend_from_slice(&[0xff; 9]);
    assert_rejected(&desc, &large, overflow, "object_id_delta");
    large[0] = 0x08;
    assert_rejected(&desc, &large, overflow, "group_id_delta");

    let mut ended = FetchStreamState::new(GroupOrder::Ascending);
    encode(&mut ended, &object(0, Some(0), 1, 2, b""));
    encode(&mut ended, &FetchObjectRecord::EndOfGroup);
    assert_rejected(&ended, &[0x00], overflow, "serialization_flags");
    assert_rejected(&ended, &[0x08, 0], overflow, "serialization_flags");
    assert_rejected(&ended, &[0x84, 12, 0, 0], overflow, "object_id_delta");
}

#[test]
fn invalid_writes_roll_back_both_stream_history_and_the_output_prefix() {
    for order in [GroupOrder::Ascending, GroupOrder::Descending] {
        let mut state = FetchStreamState::new(order);
        let mut output = BytesMut::from(&b"prefix"[..]);
        let mut reject = |state: &mut FetchStreamState, record| {
            let before = state.clone();
            assert!(
                state
                    .encode(&record, &mut ByteWriter::new(&mut output))
                    .is_err()
            );
            assert_eq!(before, *state);
            assert_eq!(output.as_ref(), b"prefix");
        };
        reject(&mut state, FetchObjectRecord::EndOfTrack);
        encode(&mut state, &object(2, Some(0), 8, 3, b""));
        let wrong_group = if order == GroupOrder::Ascending { 1 } else { 3 };
        reject(&mut state, object(wrong_group, None, 10, 3, b"x"));
        reject(&mut state, gap(FetchRangeKind::Gone, wrong_group, 0));
        reject(&mut state, object(2, Some(7), 8, 4, b"duplicate"));
        reject(&mut state, gap(FetchRangeKind::TimedOut, 2, 7));
        let mut bad = object(2, Some(1), 9, 0, b"not logged");
        if let FetchObjectRecord::Object { properties, .. } = &mut bad {
            properties.push(LocProperty::Unknown(RawKeyValuePair {
                key: 1,
                value: RawParamValue::VarInt(42),
            }));
        }
        assert!(!format!("{bad:?}").contains("not logged"));
        reject(&mut state, bad);
        assert_eq!(
            encode(&mut state, &object(2, Some(1), 9, 3, b"")),
            &[2, 0][..]
        );
    }
}

#[test]
fn properties_share_the_bounded_parent_cursor_and_keep_bit_coordinates() {
    // Types 8 and 9. The latter carries a one-octet video frame marking.
    let raw = [0, 5, 8, 64, 1, 1, 0xe0, 1, b'x'];
    let sg = SubgroupObjectRecord::inspect_slice_with(&raw, true);
    let subgroup = sg.parsed.unwrap();
    assert_eq!(
        subgroup,
        SubgroupObjectRecord::decode_with_exact(&raw[..], true).unwrap()
    );
    assert_eq!(subgroup.encode_with_to_bytes(true).unwrap(), &raw[..]);
    assert_coverage(&sg.tree, raw.len());
    for cut in 0..raw.len() {
        let prefix = &raw[..cut];
        let mut buf = BytesMut::from(prefix);
        assert_eq!(
            SubgroupObjectRecord::try_decode(true, &mut buf).unwrap(),
            None
        );
        assert_eq!(buf, prefix);
        let plain = SubgroupObjectRecord::decode_with_exact(prefix, true).unwrap_err();
        let traced = SubgroupObjectRecord::inspect_slice_with(prefix, true)
            .parsed
            .unwrap_err();
        assert_eq!(
            std::mem::discriminant(&plain),
            std::mem::discriminant(&traced),
            "subgroup prefix of {cut} bytes"
        );
    }
    let fetch = [0x3c, 1, 2, 64, 5, 8, 64, 1, 1, 0xe0, 1, b'x'];
    let state = FetchStreamState::new(GroupOrder::Ascending);
    let fr = FetchObjectRecord::inspect_slice_with(&fetch, &state);
    let record = fr.parsed.unwrap();
    assert!(
        matches!(&record, FetchObjectRecord::Object { properties, .. } if properties == &subgroup.properties)
    );
    vectors(GroupOrder::Ascending, &[(&fetch, record)]);
    let datagram = [0x0d, 1, 2, 5, 8, 64, 1, 1, 0xe0, b'x'];
    let dg = ObjectDatagram::inspect_slice(&datagram);
    let object = dg.parsed.unwrap();
    assert_eq!(object.properties, subgroup.properties);
    assert_eq!(object.payload.as_ref(), b"x");
    assert_eq!(object.encode_to_bytes().unwrap(), &datagram[..]);
    assert_coverage(&dg.tree, datagram.len());
    for (tree, offset) in [(&sg.tree, 2), (&fr.tree, 5), (&dg.tree, 4)] {
        let node = |path| {
            tree.find_by_path(path)
                .unwrap_or_else(|| panic!("missing {path}"))
        };
        assert_eq!(
            node("properties").span,
            BitSpan::from_byte_range(offset, offset + 5)
        );
        assert_eq!(
            node("properties.entry[0].value").span,
            BitSpan::from_byte_range(offset + 1, offset + 2)
        );
        assert_eq!(node("properties.entry[1].key").value, SyntaxValue::UInt(1));
        assert_eq!(
            node("properties.entry[1].key").span,
            BitSpan::from_byte_range(offset + 2, offset + 3)
        );
        assert_eq!(
            node("properties.entry[1].resolved_key").value,
            SyntaxValue::UInt(9)
        );
        assert_eq!(
            node("properties.entry[1].length").span,
            BitSpan::from_byte_range(offset + 3, offset + 4)
        );
        let marker = node("properties.entry[1].value.flags.independent");
        assert_eq!(marker.span.start, BitPos::new((offset + 4) as u32, 2));
        assert_eq!(tree.node_at_bit(marker.span.start), BitHit::Node(marker.id));
    }
    assert_eq!(
        sg.tree.find_by_path("payload_len").unwrap().span,
        BitSpan::from_byte_range(7, 8)
    );
    assert_eq!(
        fr.tree.find_by_path("payload_len").unwrap().span,
        BitSpan::from_byte_range(10, 11)
    );
    // The marking declares two octets but the properties block contains only one.
    // The following payload length must remain outside the bounded cursor.
    let truncated = [0, 3, 9, 2, 0xe0, 1, b'x'];
    let mut sg_buf = BytesMut::from(&truncated[..]);
    let out_of_bounds = [0x3c, 1, 2, 64, 3, 9, 2, 0xe0, 1, b'x', 0, 0];
    let mut buf = BytesMut::from(&out_of_bounds[..]);
    let mut rx = state.clone();
    for error in [
        SubgroupObjectRecord::try_decode(true, &mut sg_buf).unwrap_err(),
        SubgroupObjectRecord::inspect_slice_with(&truncated, true)
            .parsed
            .unwrap_err(),
        SubgroupObjectRecord::decode_with_exact(&truncated[..], true).unwrap_err(),
        rx.try_decode(&mut buf).unwrap_err(),
        FetchObjectRecord::inspect_slice_with(&out_of_bounds, &state)
            .parsed
            .unwrap_err(),
        FetchObjectRecord::decode_with_exact(&out_of_bounds[..], &state).unwrap_err(),
    ] {
        assert!(matches!(
            error,
            MoqFormatError::TruncatedKeyValue {
                key: 9,
                block_offset: 2,
                ..
            }
        ));
    }
    assert_eq!(sg_buf, &truncated[..]);
    assert_eq!(rx, state);
    assert_eq!(buf, &out_of_bounds[..]);
    let invalid = [0, 2, 8, 0, 1, b'x'];
    let sg_bad = SubgroupObjectRecord::inspect_slice_with(&invalid, true);
    assert!(sg_bad.parsed.is_err());
    let bad = [0x3c, 1, 2, 64, 2, 8, 0, 1, b'x'];
    let bad_report = FetchObjectRecord::inspect_slice_with(&bad, &state);
    assert!(bad_report.parsed.is_err());
    for (tree, offset) in [(&sg_bad.tree, 3), (&bad_report.tree, 6)] {
        let value = tree.find_by_path("properties.entry[0].value").unwrap();
        assert_eq!(value.status, NodeStatus::Invalid);
        assert_eq!(value.span, BitSpan::from_byte_range(offset, offset + 1));
    }
    let unknown = [0, 6, 9, 4, 1, 2, 3, 4, 1, b'x'];
    let record = SubgroupObjectRecord::inspect_slice_with(&unknown, true)
        .parsed
        .unwrap();
    assert!(matches!(
        record.properties.as_slice(),
        [LocProperty::Unknown(_)]
    ));
    assert_eq!(record.encode_with_to_bytes(true).unwrap(), &unknown[..]);
}

#[test]
fn raw_properties_keep_original_vi64_widths_and_exclude_the_length() {
    // Non-minimal length, key and timestamp. Re-encoding would change all three.
    const BODY: &[u8] = &[0x80, 16, 0x80, 6];
    let mut sg = BytesMut::from(&[2, 0x80, 4, 0x80, 16, 0x80, 6, 1, b'x', 1, 0, 0, 3][..]);
    let address = sg.as_ptr();
    let (record, raw) = SubgroupObjectRecord::try_decode_with_raw_properties(true, &mut sg)
        .unwrap()
        .unwrap();
    assert_eq!(record.properties, [LocProperty::Timestamp(6)]);
    assert_eq!(raw, BODY);
    assert_eq!(raw.as_ptr(), address.wrapping_add(3));
    assert_eq!(sg, &[1, 0, 0, 3][..]);
    assert!(
        SubgroupObjectRecord::try_decode_with_raw_properties(true, &mut sg)
            .unwrap()
            .unwrap()
            .1
            .is_empty()
    );
    let datagram = Bytes::from_static(&[0x80, 0x0d, 1, 2, 0x80, 4, 0x80, 16, 0x80, 6, b'y']);
    let address = datagram.as_ptr();
    let (d, raw) = ObjectDatagram::decode_with_raw_properties(datagram).unwrap();
    assert_eq!(d.properties, record.properties);
    assert_eq!(raw, BODY);
    assert_eq!(raw.as_ptr(), address.wrapping_add(6));
    let mut fetch = BytesMut::from(
        &[
            0x3c, 1, 2, 3, 0x80, 4, 0x80, 16, 0x80, 6, 1, b'z', 0, 0, 0x80, 0x80,
        ][..],
    );
    let address = fetch.as_ptr();
    let mut rx = FetchStreamState::new(GroupOrder::Ascending);
    let (value, raw) = rx
        .try_decode_with_raw_properties(&mut fetch)
        .unwrap()
        .unwrap();
    assert!(
        matches!(value, FetchObjectRecord::Object { properties, .. } if properties == d.properties)
    );
    assert_eq!(raw, BODY);
    assert_eq!(raw.as_ptr(), address.wrapping_add(6));
    assert_eq!(
        rx.try_decode_with_raw_properties(&mut fetch)
            .unwrap()
            .unwrap(),
        (object(1, Some(0), 3, 3, b""), Bytes::new())
    );
    assert_eq!(
        rx.try_decode_with_raw_properties(&mut fetch)
            .unwrap()
            .unwrap(),
        (FetchObjectRecord::EndOfGroup, Bytes::new())
    );
    assert!(fetch.is_empty());
}

#[test]
fn opaque_objects_preserve_order_widths_and_nested_bytes_across_all_layouts() {
    // The LOC interpretation would reject the zero timescale, both frame
    // markings and the codec string. All are valid opaque MOQT KVPs.
    let body = &[
        0x80, 8, 0x80, 0, // 8, non-minimal key and integer
        1, 0, 0, 5, 1, 2, 3, 4, 5, // 9 repeated
        2, 0x80, 6, 0x80, 2, 0x80, 3, 6, 0, // 11, immutable 2 and 8
        6, 1, 0xff, // 17, invalid UTF-8
        0x68, 0x80, 6, b's', b'e', b'c', b'r', b'e', b't', // 0x79
        0, 1, b'z', // 0x79 repeated
    ][..];
    let n = body.len() as u8;
    let subgroup = [&[2, n][..], body, b"\x07PAYLOAD"].concat();
    let datagram = [&[0x09, 1, 2, 2, n][..], body, b"PAYLOAD"].concat();
    let fetch = [&[0x3c, 2, 2, 8, n][..], body, b"\x07PAYLOAD"].concat();
    let initial = FetchStreamState::new(GroupOrder::Ascending);
    assert!(SubgroupObjectRecord::decode_with_exact(&subgroup[..], true).is_err());
    assert!(ObjectDatagram::decode_exact(&datagram[..]).is_err());
    assert!(FetchObjectRecord::decode_with_exact(&fetch[..], &initial).is_err());

    let sg = SubgroupObjectRecord::inspect_slice_with(&subgroup, (true, Opaque));
    let dg = ObjectDatagram::inspect_slice_with(&datagram, Opaque);
    let fr = FetchObjectRecord::inspect_slice_with(&fetch, (&initial, Opaque));
    let s = sg.parsed.unwrap();
    let d = dg.parsed.unwrap();
    let f = fr.parsed.unwrap();
    assert_eq!(s.properties, d.properties);
    assert!(
        matches!(&f, FetchObjectRecord::Object { properties, .. } if *properties == s.properties)
    );
    assert!(
        s.properties
            .iter()
            .all(|p| matches!(p, LocProperty::Unknown(_)))
    );
    assert_eq!(
        s.properties.iter().map(LocProperty::id).collect::<Vec<_>>(),
        [8, 9, 9, 11, 17, 0x79, 0x79]
    );
    assert_eq!(
        s.properties[5].to_raw().unwrap().value,
        RawParamValue::Bytes(Bytes::from_static(b"secret"))
    );
    assert_eq!(
        s.properties[6].to_raw().unwrap().value,
        RawParamValue::Bytes(Bytes::from_static(b"z"))
    );
    let debug = format!(
        "{s:?} {d:?} {f:?} {:?} {:?}",
        s.properties,
        s.properties[5].to_raw().unwrap()
    );
    assert!(!debug.contains("secret") && !debug.contains("PAYLOAD"));

    for (tree, raw, offset) in [
        (&sg.tree, &subgroup, 2),
        (&dg.tree, &datagram, 5),
        (&fr.tree, &fetch, 5),
    ] {
        assert_coverage(tree, raw.len());
        let nested = tree
            .find_by_path("properties.entry[3].value.entry[0].value")
            .unwrap();
        assert_eq!(nested.value, SyntaxValue::UInt(3));
        assert_eq!(nested.span.byte_range(), offset + 18..offset + 20);
        assert_eq!(tree.node_at_bit(nested.span.start), BitHit::Node(nested.id));
        let last = tree.find_by_path("properties.entry[6].value").unwrap();
        assert_eq!(&raw[last.span.byte_range()], b"z");
    }
    for cut in 0..subgroup.len() {
        let (left, right) = subgroup.split_at(cut);
        let mut buf = BytesMut::from(left);
        assert_eq!(
            SubgroupObjectRecord::try_decode_opaque(true, &mut buf).unwrap(),
            None
        );
        assert_eq!(buf, left);
        assert_eq!(
            SubgroupObjectRecord::decode_with_exact(
                crate::transport::SplitBytes(left, right),
                (true, Opaque)
            )
            .unwrap(),
            s
        );
    }
    for cut in 0..fetch.len() {
        let (left, right) = fetch.split_at(cut);
        let mut buf = BytesMut::from(left);
        let mut state = initial.clone();
        assert_eq!(state.try_decode_opaque(&mut buf).unwrap(), None);
        assert_eq!(state, initial);
        assert_eq!(buf, left);
        assert_eq!(
            FetchObjectRecord::decode_with_exact(
                crate::transport::SplitBytes(left, right),
                (&initial, Opaque)
            )
            .unwrap(),
            f
        );
    }
    for cut in 0..datagram.len() {
        let (left, right) = datagram.split_at(cut);
        assert_eq!(
            ObjectDatagram::decode_with_exact(crate::transport::SplitBytes(left, right), Opaque)
                .unwrap(),
            d
        );
    }

    let mut buf = BytesMut::from(&subgroup[..]);
    buf.extend_from_slice(&[0, 0, 0, 3]);
    let start = buf.as_ptr();
    let (record, raw) = SubgroupObjectRecord::try_decode_opaque(true, &mut buf)
        .unwrap()
        .unwrap();
    assert_eq!(record, s);
    assert_eq!(raw, body);
    assert_eq!(raw.as_ptr(), start.wrapping_add(2));
    assert_eq!(record.payload.as_ptr(), start.wrapping_add(3 + body.len()));
    assert_eq!(buf, &[0, 0, 0, 3][..]);
    let mut output = BytesMut::new();
    record
        .encode_opaque(&mut ByteWriter::new(&mut output), true, &raw)
        .unwrap();
    assert_eq!(output.split(), subgroup);

    let buf = Bytes::copy_from_slice(&datagram);
    let start = buf.as_ptr();
    let (mut record, raw) = ObjectDatagram::decode_opaque(buf).unwrap();
    assert_eq!(record, d);
    assert_eq!(raw, body);
    assert_eq!(raw.as_ptr(), start.wrapping_add(5));
    record.properties.clear(); // relay can use the validated body as its only source
    record
        .encode_opaque(&mut ByteWriter::new(&mut output), &raw)
        .unwrap();
    assert_eq!(output.split(), datagram);

    let mut buf = BytesMut::from(&fetch[..]);
    buf.extend_from_slice(&[0x80, 0x80]);
    let start = buf.as_ptr();
    let mut rx = initial.clone();
    let (record, raw) = rx.try_decode_opaque(&mut buf).unwrap().unwrap();
    assert_eq!(record, f);
    assert_eq!(raw, body);
    assert_eq!(raw.as_ptr(), start.wrapping_add(5));
    let mut tx = initial;
    tx.encode_opaque(&record, &mut ByteWriter::new(&mut output), &raw)
        .unwrap();
    assert_eq!(output, fetch);
    assert_eq!(tx, rx);
    assert_eq!(
        rx.try_decode_opaque(&mut buf).unwrap().unwrap(),
        (FetchObjectRecord::EndOfGroup, Bytes::new())
    );
    assert!(buf.is_empty());
}

#[test]
fn malformed_opaque_properties_preserve_record_boundaries_and_error_scope() {
    let initial = FetchStreamState::new(GroupOrder::Ascending);
    let cases: &[(&[u8], Option<SessionErrorCode>)] = &[
        (&[0x80], Some(SessionErrorCode::MalformedKeyValue)), // incomplete delta
        (&[0x78, 0x80], Some(SessionErrorCode::MalformedKeyValue)),
        (&[0x79, 2, 0], Some(SessionErrorCode::MalformedKeyValue)),
        (
            &[0x79, 0xc1, 0, 0],
            Some(SessionErrorCode::FieldLengthExceeded),
        ),
        (
            &[
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 1, 0,
            ],
            Some(SessionErrorCode::DeltaEncodingOverflow),
        ),
        // The following failures invalidate the track only (§12.1).
        (&[4, 0], None), // MAX_CACHE_DURATION on an object
        (&[14, 9], None),
        (&[0x22, 1], None),
        (&[0x30, 1], None),
        (&[2, 1, 0, 2], None),
        (&[6, 1, 0, 2], None),
        (&[0x3c, 0, 0, 1], None),
        (&[0x3e, 0, 0, 1], None),
        (&[11, 0, 0, 0], None),      // repeated wrapper
        (&[11, 2, 11, 0], None),     // nested wrapper
        (&[11, 2, 4, 0], None),      // track-only property inside wrapper
        (&[2, 1, 9, 2, 2, 1], None), // duplicate across both lists
        (&[11, 2, 6, 0x80], None),   // incomplete inner value
    ];
    for &(body, code) in cases {
        let n = body.len() as u8;
        let sg = [&[1, n][..], body, &[1, b'p', 0, 0, 0, 3]].concat();
        let dg = [&[0x0d, 17, 1, n][..], body, b"p"].concat();
        let fr = [&[0x3c, 1, 2, 8, n][..], body, &[1, b'p', 0, 0]].concat();
        let mut buf = BytesMut::from(&sg[..]);
        let mut fetch_buf = BytesMut::from(&fr[..]);
        let mut state = initial.clone();
        let errors = [
            SubgroupObjectRecord::try_decode_opaque(true, &mut buf).unwrap_err(),
            ObjectDatagram::decode_opaque(Bytes::from(dg)).unwrap_err(),
            state.try_decode_opaque(&mut fetch_buf).unwrap_err(),
            validate_opaque_properties(&Bytes::copy_from_slice(body), location(1, 2)).unwrap_err(),
        ];
        assert_eq!(state, initial);
        assert_eq!(buf, sg);
        assert_eq!(fetch_buf, fr);
        if code.is_none() {
            assert!(matches!(
                errors[1],
                MoqFormatError::MalformedObjectProperty {
                    track_alias: Some(TrackAlias(17)),
                    ..
                }
            ));
        }
        for e in errors {
            assert_eq!(e.is_malformed_track(), code.is_none(), "{body:x?} {e}");
            if let Some(code) = code {
                assert_eq!(e.session_error_code(), code, "{body:x?} {e}");
            }
        }
        let mut reader = ByteReader::from_slice(&sg);
        let error = SubgroupObjectRecord::decode_with(&mut reader, (true, Opaque)).unwrap_err();
        let (report, remaining) =
            SubgroupObjectRecord::inspect_prefix_with(Bytes::from(sg.clone()), (true, Opaque));
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&report.parsed.unwrap_err())
        );
        assert_eq!(reader.remaining(), remaining.len());
        assert_eq!(remaining, &sg[n as usize + 2..]);
        assert!(!report.tree.diagnostics.is_empty());
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .all(|d| d.span.end <= BitPos::from_byte(2 + n as usize))
        );
    }
}

#[test]
fn opaque_id_gaps_are_checked_against_absolute_locations_in_both_lists() {
    for body in [
        &[0x3c, 3][..],
        &[0x3e, 3],
        &[11, 2, 0x3c, 3],
        &[11, 2, 0x3e, 3],
    ] {
        let n = body.len() as u8;
        let dg = [&[0x09, 17, 2, 2, n][..], body, b"p"].concat();
        let fr = [&[0x3c, 2, 2, 8, n][..], body, &[0]].concat();
        let mut state = FetchStreamState::new(GroupOrder::Ascending);
        assert!(
            ObjectDatagram::decode_opaque(Bytes::from(dg))
                .unwrap_err()
                .is_malformed_track()
        );
        assert!(
            state
                .try_decode_opaque(&mut BytesMut::from(&fr[..]))
                .unwrap_err()
                .is_malformed_track()
        );
        let sg = [&[0, n][..], body, &[1, b'p']].concat();
        let (record, raw) =
            SubgroupObjectRecord::try_decode_opaque(true, &mut BytesMut::from(&sg[..]))
                .unwrap()
                .unwrap();
        assert!(
            validate_opaque_properties(&raw, location(2, 2))
                .unwrap_err()
                .is_malformed_track()
        );
        let id = record.object_id(Some(ObjectId(2))).unwrap();
        validate_opaque_properties(&raw, location(3, id.0)).unwrap();
    }
}

#[test]
fn opaque_writes_validate_raw_bytes_status_and_typed_kvp_agreement_before_commit() {
    let mut sg = SubgroupObjectRecord {
        object_id_delta: 0,
        properties: Vec::new(),
        status: ObjectStatus::Normal,
        payload: Bytes::new(),
    };
    let mut dg = ObjectDatagram::decode_exact(&[0x0c, 17, 2, b'x'][..]).unwrap();
    let mut state = FetchStreamState::new(GroupOrder::Ascending);
    let record = object(2, Some(1), 0, 1, b"x");
    let initial = state.clone();
    let mut output = BytesMut::from(&b"prefix"[..]);
    for raw in [&[0x79, 1][..], &[0x78], &[11, 1, 8], &[4, 0], &[6, 1, 0, 1]] {
        let raw = Bytes::copy_from_slice(raw);
        let mut w = ByteWriter::new(&mut output);
        assert!(sg.encode_opaque(&mut w, true, &raw).is_err());
        assert!(dg.encode_opaque(&mut w, &raw).is_err());
        assert!(state.encode_opaque(&record, &mut w, &raw).is_err());
        assert_eq!(state, initial);
        assert_eq!(output.as_ref(), b"prefix");
    }
    let raw = Bytes::from_static(&[0x80, 16, 0x80, 6]);
    let mut w = ByteWriter::new(&mut output);
    assert!(sg.encode_opaque(&mut w, false, &raw).is_err());
    sg.status = ObjectStatus::EndOfTrack;
    assert!(matches!(
        sg.encode_opaque(&mut w, true, &raw),
        Err(MoqFormatError::InvalidObjectStatus { .. })
    ));
    dg.properties = vec![LocProperty::Timestamp(7)];
    assert!(dg.encode_opaque(&mut w, &raw).is_err());
    assert!(dg.encode_opaque(&mut w, &Bytes::new()).is_err());
    assert!(
        state
            .encode_opaque(&gap(FetchRangeKind::Gone, 1, 1), &mut w, &raw)
            .is_err()
    );
    assert_eq!(state, initial);
    assert_eq!(output.as_ref(), b"prefix");
    dg.properties = vec![LocProperty::Timestamp(6)];
    dg.encode_opaque(&mut ByteWriter::new(&mut output), &raw)
        .unwrap();
    assert_eq!(&output[6..], &[0x0d, 17, 2, 4, 0x80, 16, 0x80, 6, b'x']);
}

#[test]
fn stream_types_distinguish_reserved_subgroup_modes_from_assigned_flags() {
    use wire_codec::ValueStatus::{Assigned, Reserved};

    let types = UniStreamHeader::F
        .stream_type
        .descriptor()
        .semantics
        .values
        .unwrap();
    for code in 0..=0x7f {
        let expected = if code == 5 {
            Some(("FETCH_HEADER", Assigned))
        } else if code & 0x10 == 0 {
            None
        } else if code & 6 == 6 {
            Some(("Reserved", Reserved))
        } else {
            Some(("SUBGROUP_HEADER", Assigned))
        };
        assert_eq!(
            types.lookup(code).map(|info| (info.label, info.status)),
            expected,
            "{code:#x}"
        );
    }
    assert_eq!(types.lookup(0x132b_3e28).unwrap().label, "PADDING");
    let report = UniStreamHeader::inspect_slice(&[0x16]);
    assert!(report.parsed.is_err());
    let code = report.tree.find_by_path("stream_type").unwrap();
    assert_eq!(code.value, SyntaxValue::UInt(0x16));
    assert_eq!(code.value_info().unwrap().status, Reserved);
    let mode = report
        .tree
        .find_by_path("stream_type.subgroup_mode")
        .unwrap();
    assert_eq!(mode.value_info().unwrap().status, Reserved);
}

#[test]
fn non_minimal_subscription_flags_retain_their_physical_bit_positions() {
    let header = UniStreamHeader::inspect_slice(&[0x80, 0x7d, 1, 2, 3]);
    assert!(header.parsed.is_ok());
    let code = header.tree.find_by_path("stream_type").unwrap();
    assert_eq!(code.value, SyntaxValue::UInt(0x7d));
    assert_eq!(code.value_info().unwrap().label, "SUBGROUP_HEADER");
    assert_eq!(code.span.byte_range(), 0..2);
    let short = UniStreamHeader::inspect_slice(&[0x80]);
    let incomplete = short.tree.find_by_path("stream_type").unwrap();
    assert_eq!(incomplete.status, NodeStatus::Truncated);
    assert!(incomplete.value_info().is_none());
    assert_coverage(&header.tree, 5);
    let datagram = ObjectDatagram::inspect_slice(&[0x80, 0x0e, 1, 2, b'x']);
    assert!(datagram.parsed.is_ok());
    assert_coverage(&datagram.tree, 5);
    for (report, path, offset) in [
        (&header.tree, "stream_type.first_object", 1),
        (&header.tree, "stream_type.end_of_group_on_fin", 4),
        (&header.tree, "stream_type.has_properties", 7),
        (&datagram.tree, "flags.default_priority", 4),
        (&datagram.tree, "flags.zero_object_id", 5),
        (&datagram.tree, "flags.end_of_group", 6),
    ] {
        let field = report.find_by_path(path).unwrap();
        assert_eq!(field.span.start, BitPos::new(1, offset));
        assert_eq!(field.span.wire_bits(), 1);
        assert_eq!(report.node_at_bit(field.span.start), BitHit::Node(field.id));
    }
}

#[test]
fn non_minimal_flag_widths_locate_each_bit_and_preserve_the_next_record() {
    let state = FetchStreamState::new(GroupOrder::Ascending);
    for flags in [
        &[0x1c][..],
        &[0x80, 0x1c],
        &[0xff, 0, 0, 0, 0, 0, 0, 0, 0x1c],
    ] {
        let mut bytes = BytesMut::from(flags);
        bytes.extend_from_slice(&[0x80, 7, 0x80, 4, 3, 0x80, 0, 0, 0]);
        let (report, rest) = FetchObjectRecord::inspect_prefix_with(bytes.clone().freeze(), &state);
        assert_eq!(rest, &[0, 0][..]);
        let value = report.parsed.unwrap();
        assert_eq!(value, object(7, Some(0), 4, 3, b""));
        let tree = report.tree;
        assert_coverage(&tree, flags.len() + 7);
        let code = tree.find_by_path("serialization_flags").unwrap();
        assert_eq!(code.span.byte_range(), 0..flags.len());
        assert_eq!(code.value_info().unwrap().label, "Object");
        let bit = tree
            .find_by_path("serialization_flags.group_delta")
            .unwrap();
        assert_eq!(bit.span.start, BitPos::new(flags.len() as u32 - 1, 4));
        assert_eq!(tree.node_at_bit(bit.span.start), BitHit::Node(bit.id));
        let id = tree.find_by_path("group_id_delta").unwrap();
        assert_eq!(
            id.span,
            BitSpan::from_byte_range(flags.len(), flags.len() + 2)
        );
        assert_eq!(id.value, SyntaxValue::UInt(7));
        assert_eq!(tree.find_by_path("group_id").unwrap().span.wire_bits(), 0);
        let mut rx = state.clone();
        assert_eq!(rx.try_decode(&mut bytes).unwrap(), Some(value));
        assert_eq!(
            rx.try_decode(&mut bytes).unwrap(),
            Some(object(7, Some(0), 5, 3, b""))
        );
        assert!(bytes.is_empty());
    }
}

#[test]
fn subgroup_and_fetch_headers_have_fixed_boundaries_and_reserved_modes_fail_early() {
    let fetch = UniStreamHeader::Fetch(FetchHeader {
        request_id: RequestId(u64::MAX),
    });
    let mut data = vec![5];
    data.extend_from_slice(&[0xff; 9]);
    assert_eq!(fetch.encode_to_bytes().unwrap(), data);
    assert_eq!(UniStreamHeader::decode_exact(&data[..]).unwrap(), fetch);
    assert_eq!(UniStreamHeader::peek_frame_len(&data).unwrap(), Some(10));
    for flags in 0..=0x7f {
        if flags == 5 {
            continue;
        }
        let mode = (flags >> 1) & 3;
        let valid = flags & 0x10 != 0 && mode != 3;
        let mut raw = vec![flags, 1, 2];
        if mode == 2 {
            raw.push(9);
        }
        if flags & 0x20 == 0 {
            raw.push(0xfe);
        }
        let report = UniStreamHeader::inspect_slice(&raw);
        if !valid {
            assert!(matches!(
                report.parsed,
                Err(MoqFormatError::InvalidStreamHeader(_))
            ));
            assert_eq!(
                report.tree.find_by_path("stream_type").unwrap().status,
                NodeStatus::Invalid
            );
            assert!(UniStreamHeader::peek_frame_len(&[flags]).is_err());
            continue;
        }
        let header = report.parsed.unwrap();
        assert_eq!(header.encode_to_bytes().unwrap(), raw);
        assert_coverage(&report.tree, raw.len());
        let UniStreamHeader::Subgroup(sg) = header else {
            panic!()
        };
        let expected = match mode {
            0 => SubgroupIdMode::Zero,
            1 => SubgroupIdMode::FirstObjectId,
            _ => SubgroupIdMode::Explicit(SubgroupId(9)),
        };
        assert_eq!(sg.subgroup_id_mode, expected);
        assert_eq!(sg.has_properties, flags & 1 != 0);
        assert_eq!(sg.end_of_group_on_fin, flags & 8 != 0);
        assert_eq!(sg.first_object, flags & 0x40 != 0);
        assert_eq!(
            sg.publisher_priority,
            (flags & 0x20 == 0).then_some(PublisherPriority(0xfe))
        );
        for cut in 0..raw.len() {
            let mut buf = BytesMut::from(&raw[..cut]);
            assert!(UniStreamHeader::try_decode(&mut buf).unwrap().is_none());
            assert_eq!(buf, &raw[..cut]);
        }
        let len = raw.len();
        raw.extend_from_slice(&[0, 0, 0]);
        assert_eq!(UniStreamHeader::peek_frame_len(&raw).unwrap(), Some(len));
    }
    assert!(UniStreamHeader::peek_frame_len(&[0x80, 0x90]).is_err());
    assert!(
        UniStreamHeader::peek_frame_len(&[0x80, 0x10, 1, 2, 0])
            .unwrap()
            .is_some()
    );
}

#[test]
fn datagram_bits_and_zero_length_rules_are_independent_of_subgroup_properties() {
    for flags in 0..=0x7f {
        let mut raw = vec![flags, 1, 2];
        if flags & 4 == 0 {
            raw.push(9);
        }
        if flags & 8 == 0 {
            raw.push(7);
        }
        if flags & 1 != 0 {
            raw.extend_from_slice(&[2, 16, 6]);
        }
        raw.push(if flags & 0x20 != 0 { 0 } else { b'p' });
        let report = ObjectDatagram::inspect_slice(&raw);
        if flags & !0x2f != 0 || flags & 0x22 == 0x22 {
            assert!(matches!(
                report.parsed,
                Err(MoqFormatError::InvalidStreamHeader(_))
            ));
            assert_eq!(
                report.tree.find_by_path("flags").unwrap().status,
                NodeStatus::Invalid
            );
            continue;
        }
        let d = report.parsed.unwrap();
        assert_eq!(d.status, ObjectStatus::Normal);
        assert_eq!(d.end_of_group, flags & 2 != 0);
        assert_eq!(
            d.object_id,
            Some(ObjectId(if flags & 4 != 0 { 0 } else { 9 }))
        );
        assert_eq!(
            d.publisher_priority,
            (flags & 8 == 0).then_some(PublisherPriority(7))
        );
        assert_eq!(d.payload.is_empty(), flags & 0x20 != 0);
        assert_eq!(d.encode_to_bytes().unwrap(), raw);
        assert_coverage(&report.tree, raw.len());
    }
    let invalid = ObjectDatagram::inspect_slice(&[0x0d, 1, 2, 0, b'x']);
    assert_eq!(
        invalid.parsed.unwrap_err().session_error_code(),
        SessionErrorCode::MalformedObject
    );
    assert_eq!(
        invalid.tree.find_by_path("prop_len").unwrap().status,
        NodeStatus::Invalid
    );
    assert!(ObjectDatagram::decode_exact(&[0x0c, 1, 2][..]).is_err());
    assert!(ObjectDatagram::decode_exact(&[0x80, 0x80, 1, 2][..]).is_err());
    let mut sg = BytesMut::from(&[0, 0, 0, 3][..]);
    let end = SubgroupObjectRecord::try_decode(true, &mut sg)
        .unwrap()
        .unwrap();
    assert_eq!(end.status, ObjectStatus::EndOfGroup);
    assert!(sg.is_empty());
    let mut invalid = BytesMut::from(&[0, 0, 0, 1, 0, 0, 0, 0][..]);
    let saved = invalid.clone();
    assert!(SubgroupObjectRecord::try_decode(true, &mut invalid).is_err());
    assert_eq!(invalid, saved);
}

#[test]
fn pending_location_needs_the_entire_header_and_an_unfinished_payload() {
    let pending = SubgroupObjectRecord::pending_object_id;
    // Non-minimal delta 2, no properties and three payload bytes.
    let bytes = [0x80, 2, 0, 3, b'a', b'b', b'c'];
    for split in 0..=bytes.len() {
        assert_eq!(
            pending(true, &bytes[..split], Some(ObjectId(7))).unwrap(),
            (4..7).contains(&split).then_some(ObjectId(10)),
            "split {split}"
        );
    }
    assert_eq!(pending(false, &[0, 0], None).unwrap(), None);
    assert_eq!(pending(false, &[0, 0, 3], None).unwrap(), None);
    assert!(matches!(
        pending(false, &[0, 1], Some(ObjectId(u64::MAX))),
        Err(MoqFormatError::DeltaEncodingOverflow { .. })
    ));
}
