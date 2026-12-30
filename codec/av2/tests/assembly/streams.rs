//! Real, independently bounded AV2 sample payloads. No decoder feature is needed.

use super::*;
use wire_codec::SyntaxTree;

#[test]
fn simultaneous_renumbering_and_closed_keys_replace_every_live_stream() {
    // AVM 1.0.0 --num-streams=2. Stream 0/1 use X 0/1, then X 1/2.
    // Both restart in TU 2. The old X=0 must not be counted as absent.
    let data = include_bytes!("../data/avm-x-closed.obu");
    let units = assemble_records(data, &[(0, data.len())]);
    assert_eq!(units.len(), 5);
    for (i, unit) in units.iter().enumerate() {
        assert_eq!(unit.is_closed_random_access(), matches!(i, 0 | 2));
        assert!(!unit.ends_previous_multistream());
        assert_eq!(unit.frames().len(), 2);
        for (j, frame) in unit.frames().iter().enumerate() {
            assert_eq!(frame.stream_id(), j as u8);
            assert_eq!(frame.header().xlayer_id(), j as u8 + u8::from(i >= 2));
        }
    }
}

#[test]
fn unbound_context_cannot_reuse_another_extended_layers_parameters_or_history() {
    let units = assemble_fixture();
    let key = &units[0].frames()[0];
    let mut state = Av2ReferenceState::default();
    state.observe(key, true);
    let other = in_extended_layer(regular(), 1);
    let seq = seq();
    let other_seq = in_extended_layer(seq.clone(), 1);
    for sequence in [&seq, &other_seq] {
        let ctx = Av2FrameContext {
            header: other.header(),
            sequence,
            multi_frame: None,
            references: Some(&state),
            first_picture_in_tu: true,
        };
        let report = Av2FrameInfo::inspect_bytes_with(other.payload().clone(), ctx);
        assert!(report.parsed.is_err());
        assert!(!report.tree.diagnostics.is_empty());
    }
}

fn assert_partition(tree: &SyntaxTree, len: usize) {
    // The syntax reader bounds each entropy payload without decoding its symbols.
    let coverage = tree.coverage_map();
    let tile_data = codec_av2::frame::Av2Tile::F.data.descriptor().key;
    assert_eq!(coverage.summary.omitted_ranges, 0);
    assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.end, BitPos::from_byte(len));
    let mut ends = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok);
        assert_eq!(
            coverage.is_opaque(node.id),
            node.desc.key == tile_data,
            "{}",
            node.desc.key
        );
        if node.desc.key == tile_data {
            let SyntaxValue::BytesRange { start, len } = node.value else {
                panic!("expected a physical tile range");
            };
            assert!(len > 0);
            assert_eq!(node.span.start, BitPos::from_byte(start as usize));
            assert_eq!(node.span.end, BitPos::from_byte((start + len) as usize));
        }
        if let Some(id) = node.parent
            && node.span.effective_bits != 0
        {
            let parent = &tree.nodes[id.index()];
            let start = ends[id.index()].unwrap_or(parent.span.start);
            assert_eq!(start, node.span.start, "{}.{}", parent.name(), node.name());
            ends[id.index()] = Some(node.span.end);
        }
    }
    for (node, end) in tree.nodes.iter().zip(ends) {
        if let Some(end) = end {
            assert_eq!(end, node.span.end, "{}", node.name());
        }
    }
}

#[test]
fn contextual_obu_preserves_nonminimal_lengths_and_physical_failure_positions() {
    use codec_av2::frame::Av2FrameObu;
    type Header = Av2FrameObu<Av2FrameInfo>;
    let sequence = seq();
    let ctx = Av2FrameContext {
        header: clk().header(),
        sequence: &sequence,
        multi_frame: None,
        references: None,
        first_picture_in_tu: true,
    };
    assert_eq!(&IVF[68..70], &[0xd8, 0x01]);
    let raw = Bytes::from([&[0xd8, 0x81, 0x00][..], &IVF[70..286]].concat());
    let trace = Header::inspect_bytes_with(raw.clone(), ctx);
    let decoded = trace.parsed.unwrap();
    assert_eq!(decoded.obu.encode_to_vec().unwrap(), &raw[..]);
    assert_eq!(decoded.obu, Av2Obu::decode_exact(raw.clone()).unwrap());
    assert_eq!(decoded.obu.length_field_len(), 3);
    assert_eq!(&decoded.syntax, assemble_fixture()[0].frames()[0].info());
    assert_partition(&trace.tree, raw.len());
    let q = trace
        .tree
        .find_by_path("frame_header_info.quantization.base_q_idx")
        .unwrap();
    assert_eq!(q.span.start, BitPos::from_total_bits(0, 50));
    assert_eq!(trace.tree.node_at_bit(q.span.start), BitHit::Node(q.id));
    let all = Bytes::from([&raw[..], &IVF[44..46]].concat());
    for n in 0..=all.len() {
        let input = all.slice(..n);
        let mut plain = ByteReader::new(input.clone());
        let parsed = Header::decode_wire_with(&mut plain, ctx);
        let (traced, rest) = Header::inspect_prefix_with(input, ctx);
        assert_eq!(plain.remaining(), rest.len());
        assert_eq!(
            parsed.map_err(|e| e.to_string()),
            traced.parsed.map_err(|e| e.to_string())
        );
        if n < raw.len() {
            assert!(!traced.tree.diagnostics.is_empty());
        } else {
            assert_eq!(rest, all.slice(raw.len()..n));
        }
    }
    assert!(Header::inspect_bytes_with(all, ctx).parsed.is_err());
    let mismatch = Av2FrameContext {
        header: regular().header(),
        ..ctx
    };
    let rejected = Header::inspect_bytes_with(raw, mismatch);
    assert!(rejected.parsed.is_err());
    assert!(rejected.tree.find_by_path("base_q_idx").is_none());
    assert_eq!(
        rejected.tree.find_by_path("obu_header").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn contextual_stream_resolves_complete_records_without_crossing_their_bounds() {
    use codec_av2::frame::{Av2ObuContext, Av2ObuContexts};
    use std::ops::Range;
    struct Contexts<'a> {
        frame: Av2FrameContext<'a>,
        next: Av2ContinuationContext<'a>,
        seen: Vec<(usize, Range<usize>)>,
    }
    impl Av2ObuContexts for Contexts<'_> {
        fn context(&mut self, i: usize, range: Range<usize>) -> Option<Av2ObuContext<'_>> {
            self.seen.push((i, range));
            match i {
                2 => Some(Av2ObuContext::Frame(self.frame)),
                4 => Some(Av2ObuContext::Continuation(self.next)),
                _ => None,
            }
        }
    }
    let records = vec![
        td(),
        new_layout(0xb1),
        tiled_key(2, 0, 0, None),
        Av2Obu::try_new(Av2ObuHeader::new(Kind::Padding), Bytes::new()).unwrap(),
        tiled_key(2, 1, 1, Some(0)),
    ];
    let assembled = assemble(&mut Av2TemporalAssembler::default(), records.clone()).unwrap();
    let stream = Av2ObuStream { obus: records };
    let raw = Bytes::from(stream.encode_to_vec().unwrap());
    let ctx = || Contexts {
        frame: Av2FrameContext {
            header: stream.obus[2].header(),
            sequence: &stream.obus[1],
            multi_frame: None,
            references: None,
            first_picture_in_tu: true,
        },
        next: Av2ContinuationContext {
            first: &stream.obus[2],
            info: assembled.frames()[0].info(),
            group_index: 1,
            offset: 35,
        },
        seen: Vec::new(),
    };
    let mut provider = ctx();
    let report = Av2ObuStream::inspect_bytes_with(raw.clone(), &mut provider);
    assert_eq!(report.parsed.unwrap(), stream);
    assert_eq!(provider.seen, [(2, 24..33), (4, 35..44)]);
    assert_partition(&report.tree, raw.len());
    let data = report
        .tree
        .find_by_path("obu[4].open_bitstream_unit.tiles[1].data")
        .unwrap();
    assert_eq!(data.span.byte_range(), 43..44);
    let copy = report.tree.find_by_path("frame_header_copy").unwrap();
    assert_eq!(copy.span.start, BitPos::from_total_bits(37, 2));
    let mut broken = raw.to_vec();
    broken[37] ^= 0x20;
    let mut plain = ByteReader::new(Bytes::from(broken.clone()));
    let err = Av2ObuStream::decode_wire_with(&mut plain, &mut ctx()).unwrap_err();
    let (trace, rest) = Av2ObuStream::inspect_prefix_with(broken.into(), &mut ctx());
    assert_eq!(plain.remaining(), rest.len());
    assert_eq!(err.to_string(), trace.parsed.unwrap_err().to_string());
    let bad = trace
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "header_bit" && n.status == NodeStatus::Invalid)
        .unwrap();
    assert_eq!(bad.span.start, BitPos::from_total_bits(37, 2));
    assert_eq!(bad.span.end, BitPos::from_total_bits(37, 3));
}

#[test]
fn svt_inter_headers_replay_the_reference_map_and_partition_every_bit() {
    let units = assemble_fixture();
    let mut state = Av2ReferenceState::default();
    let expectations = [
        (42, 66, 255, &[][..], None, 6..215),
        (68, 120, 2, &[0][..], None, 9..227),
        (75, 120, 16, &[0, 1][..], Some(1), 10..17),
    ];
    for (i, (unit, (bits, q, refresh, refs, primary, data))) in
        units.iter().zip(expectations).enumerate()
    {
        let frame = &unit.frames()[0];
        let payload = unit.obus()[frame.obu_range().start].obu.payload();
        let ctx = Av2FrameContext {
            header: frame.header(),
            sequence: frame.config().sequence(),
            multi_frame: None,
            references: Some(&state),
            first_picture_in_tu: true,
        };
        let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
        let info = report.parsed.unwrap();
        assert_eq!(&info, frame.info());
        assert_eq!(info.header_bits(), Some(bits));
        assert_eq!(info.base_q_idx(), Some(q));
        assert_eq!(info.reference_slots(), Some(refs));
        assert_eq!(info.refresh_mask(), Some(refresh));
        assert_eq!(info.primary_reference(), primary);
        assert!(!info.missing_reference_history());
        assert!(info.has_all_tiles());
        assert_eq!(info.tile_groups[0].tiles[0].data, data);
        let tree = &report.tree;
        assert_partition(tree, payload.len());
        let check = |path: &str, lo, hi, value| {
            let node = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
            assert_eq!(node.span.start, BitPos::from_total_bits(0, lo));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, hi));
            assert_eq!(node.value, value);
            for bit in lo..hi {
                assert_eq!(
                    tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                    BitHit::Node(node.id)
                );
            }
        };
        if i == 1 {
            check(
                "frame_header_info.parameters.frame_to_refresh",
                17,
                20,
                SyntaxValue::UInt(1),
            );
            check(
                "frame_header_info.prediction.use_ref_frame_mvs",
                21,
                22,
                SyntaxValue::Bool(true),
            );
            check(
                "frame_header_info.quantization.base_q_idx",
                28,
                36,
                SyntaxValue::UInt(120),
            );
            check(
                "frame_header_info.tools.allow_warpmv_mode",
                66,
                67,
                SyntaxValue::Bool(true),
            );
        } else if i == 2 {
            let prediction = info.prediction.unwrap();
            assert_eq!(prediction.tip_reference_pair, Some([0, 1]));
            assert_eq!(prediction.tip_global_wtd_index, None);
            check(
                "frame_header_info.derived_reference[1].derived_ref_frame_idx",
                20,
                20,
                SyntaxValue::UInt(1),
            );
            check(
                "frame_header_info.prediction.tip_frame_mode",
                21,
                22,
                SyntaxValue::Bool(true),
            );
            check(
                "frame_header_info.prediction.allow_tip_hole_fill",
                22,
                23,
                SyntaxValue::Bool(true),
            );
            check(
                "frame_header_info.quantization.base_q_idx",
                29,
                37,
                SyntaxValue::UInt(120),
            );
            check(
                "frame_header_info.tools.skip_mode_present",
                72,
                73,
                SyntaxValue::Bool(true),
            );
        }
        for n in 0..=payload.len() {
            let bytes = payload.slice(..n);
            let mut plain = ByteReader::new(bytes.clone());
            let result = Av2FrameInfo::decode_wire_with(&mut plain, ctx);
            let (traced, rest) = Av2FrameInfo::inspect_prefix_with(bytes, ctx);
            assert_eq!(plain.remaining(), rest.len());
            assert_eq!(
                result.map_err(|e| e.to_string()),
                traced.parsed.map_err(|e| e.to_string())
            );
            if n <= data.start {
                assert!(!traced.tree.diagnostics.is_empty());
            }
        }
        state.observe(frame, true);
    }
}

// AVM v1.0.0, six 128x16 frames, zero lookahead. Four consecutive TIP
// outputs reuse earlier TIP outputs. The monochrome stream has an implicit
// map, the 4:2:0 stream a differently ranked explicit map.
#[test]
fn tip_outputs_select_the_last_two_past_pictures_and_keep_the_weight_bits() {
    for (bytes, qs, weights, starts) in [
        (
            &include_bytes!("../data/avm-tip-past-mono.obu")[..],
            [88, 114, 101, 108],
            [0, 0, 0, 0],
            [18, 18, 18, 18],
        ),
        (
            &include_bytes!("../data/avm-tip-past.obu")[..],
            [111, 126, 119, 123],
            [1, 0, 0, 0],
            [28, 31, 34, 37],
        ),
    ] {
        let units = assemble_records(bytes, &[(0, bytes.len())]);
        assert_eq!(units.len(), 6);
        let mut state = Av2ReferenceState::default();
        for (i, unit) in units.iter().enumerate() {
            let frame = &unit.frames()[0];
            let record = &unit.obus()[frame.obu_range().start];
            assert_eq!(record.obu.encode_to_vec().unwrap(), &bytes[record.range()]);
            let info = frame.info();
            if i >= 2 {
                assert_eq!(frame.header().obu_type, Kind::RegularTip);
                let prediction = info.prediction.unwrap();
                let pair = prediction.tip_reference_pair.unwrap();
                let slots = info.reference_slots().unwrap();
                assert_eq!(
                    pair.map(|p| slots[usize::from(p)]),
                    [i as u8 - 1, i as u8 - 2]
                );
                let q = qs[i - 2];
                let weight = weights[i - 2];
                assert_eq!(prediction.tip_global_wtd_index, Some(weight));
                assert_eq!(info.base_q_idx(), Some(q));
                assert!(info.quantization.is_none() && info.tile_groups.is_empty());
                let ctx = Av2FrameContext {
                    header: frame.header(),
                    sequence: frame.config().sequence(),
                    multi_frame: None,
                    references: Some(&state),
                    first_picture_in_tu: true,
                };
                let payload = record.obu.payload();
                let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
                assert_eq!(&report.parsed.unwrap(), info);
                let tree = &report.tree;
                assert_partition(tree, payload.len());
                let field = tree
                    .find_by_path("frame_header_info.prediction.tip_global_wtd_index")
                    .unwrap();
                let start = starts[i - 2];
                assert_eq!(field.value, SyntaxValue::UInt(weight.into()));
                assert_eq!(
                    field.value_info().unwrap().label,
                    ["8", "12"][usize::from(weight)]
                );
                assert_eq!(field.span.start, BitPos::from_total_bits(0, start));
                assert_eq!(field.span.end, BitPos::from_total_bits(0, start + 3));
                for bit in start..start + 3 {
                    assert_eq!(
                        tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                        BitHit::Node(field.id)
                    );
                }
                for (path, value) in [
                    ("prediction.closest_past", u64::from(pair[0])),
                    ("prediction.closest_future", u64::from(pair[1])),
                    ("inherited_tip_base_q_idx", u64::from(q)),
                ] {
                    let node = tree
                        .find_by_path(&format!("frame_header_info.{path}"))
                        .unwrap();
                    assert_eq!(node.span.effective_bits, 0);
                    assert_eq!(node.value, SyntaxValue::UInt(value));
                }
            }
            state.observe(frame, true);
        }
    }
}

#[test]
fn explicit_tip_quantization_preserves_each_chroma_delta_and_the_following_flags() {
    // Repacked AVM 1.0.0 10-bit 4:2:0 ramp. Four explicit TIP outputs
    // alternate separate and shared chroma and coded and inferred zeros.
    let bytes = include_bytes!("../data/avm-tip-explicit-q.obu");
    let units = assemble_records(bytes, &[(0, bytes.len())]);
    let mut state = Av2ReferenceState::default();
    for (i, unit) in units.iter().enumerate() {
        let frame = &unit.frames()[0];
        if i >= 2 {
            let record = &unit.obus()[frame.obu_range().start];
            let payload = record.obu.payload();
            let ctx = Av2FrameContext {
                header: frame.header(),
                sequence: frame.config().sequence(),
                multi_frame: None,
                references: Some(&state),
                first_picture_in_tu: true,
            };
            let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
            let info = report.parsed.unwrap();
            assert_eq!(&info, frame.info());
            assert_partition(&report.tree, payload.len());
            let field = |path: &str| {
                report
                    .tree
                    .find_by_path(&format!("frame_header_info.{path}"))
            };
            assert!(field("inherited_tip_base_q_idx").is_none());
            let j = i - 2;
            let q = info.quantization.unwrap();
            assert_eq!(q.base_q_idx, [159, 174, 167, 171][j]);
            assert_eq!(q.diff_uv_delta, j % 2 == 0);
            assert_eq!(
                q.delta_q_u_ac.unwrap().delta_q,
                [Some(0), None, None, Some(0)][j]
            );
            assert_eq!(
                q.delta_q_v_ac.map(|v| v.delta_q),
                [Some(Some(0)), None, Some(None), None][j]
            );
            let base = field("quantization.base_q_idx").unwrap();
            let start = 34 + 3 * j;
            assert_eq!(base.value, SyntaxValue::UInt(q.base_q_idx.into()));
            assert_eq!(base.span.start, BitPos::from_total_bits(0, start));
            assert_eq!(base.span.end, BitPos::from_total_bits(0, start + 9));
            assert_eq!(
                report.tree.node_at_bit(base.span.start),
                BitHit::Node(base.id)
            );
            let filter = field("tip_filter.allow_df_sub_pu").unwrap();
            assert_eq!(
                filter.span.start,
                BitPos::from_total_bits(0, [60, 48, 52, 61][j])
            );
            assert_eq!(filter.value, SyntaxValue::Bool(j != 2));
            assert_eq!(
                report.tree.node_at_bit(filter.span.start),
                BitHit::Node(filter.id)
            );
            assert_eq!(
                info.tip_filter.unwrap().apply_deblocking_filter_tip,
                matches!(j, 0 | 3)
            );
        }
        state.observe(frame, true);
    }
}

#[test]
fn non_reference_tip_preserves_the_original_filter_and_grain_boundaries() {
    let bytes = include_bytes!("../data/avm-tip-local-row.obu");
    let units = assemble_records(bytes, &[(0, bytes.len())]);
    let mut state = Av2ReferenceState::default();
    for unit in &units[..2] {
        state.observe(&unit.frames()[0], true);
    }
    let frame = &units[2].frames()[0];
    let payload = units[2].obus()[frame.obu_range().start].obu.payload();
    let ctx = Av2FrameContext {
        header: frame.header(),
        sequence: frame.config().sequence(),
        multi_frame: None,
        references: Some(&state),
        first_picture_in_tu: true,
    };
    let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
    let info = report.parsed.unwrap();
    assert_eq!(&info, frame.info());
    assert_eq!(info.refresh_mask(), Some(0));
    assert_eq!(info.delta_q_uv_ac(), Some([63, -63]));
    assert_partition(&report.tree, payload.len());
    for (path, start, width, value) in [
        (
            "parameters.has_refresh_frame_flags",
            12,
            1,
            SyntaxValue::Bool(false),
        ),
        ("quantization.base_q_idx", 31, 8, SyntaxValue::UInt(111)),
        (
            "tip_filter.apply_deblocking_filter_tip",
            57,
            1,
            SyntaxValue::Bool(true),
        ),
        ("tile_info.reuse_tile_info", 58, 1, SyntaxValue::Bool(false)),
        ("apply_grain", 61, 1, SyntaxValue::Bool(true)),
        ("grain_seed", 65, 16, SyntaxValue::UInt(0x1234)),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("frame_header_info.{path}"))
            .unwrap();
        assert_eq!(node.value, value);
        assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(node.span.end, BitPos::from_total_bits(0, start + width));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn equal_quantizers_keep_only_signalled_ac_fields_and_refresh_raw_deltas() {
    // 10-bit AVM 1.0.0 ramp. The sequence contributes +4 to both
    // components, but §7.23 stores the original per-frame deltas.
    let bytes = include_bytes!("../data/avm-q-distinct.obu");
    let units = assemble_records(bytes, &[(0, bytes.len())]);
    let seq = units[0].frames()[0].config().sequence();
    let raw = &bytes[2..26];
    let report = Av2Obu::inspect_slice(raw);
    assert_eq!(&report.parsed.unwrap(), seq);
    assert_partition(&report.tree, raw.len());
    let prefix = "open_bitstream_unit.sequence_header_obu.sequence_transform_quant_entropy_config";
    for (field, bit, bits, value) in [
        ("equal_ac_dc_q", 166, 1, SyntaxValue::Bool(true)),
        ("base_uv_ac_delta_q", 167, 5, SyntaxValue::UInt(27)),
        ("uv_ac_delta_q_enabled", 172, 1, SyntaxValue::Bool(true)),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("{prefix}.{field}"))
            .unwrap();
        assert_eq!(node.span.start, BitPos::from_total_bits(0, bit));
        assert_eq!(node.span.end, BitPos::from_total_bits(0, bit + bits));
        assert_eq!(node.value, value);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    assert!(
        report
            .tree
            .find_by_path(&format!("{prefix}.base_uv_dc_delta_q"))
            .is_none()
    );
    let expected = [[7, -9], [11, 3], [9, -3], [10, 0], [10, -1], [10, 0]];
    assert_eq!(units.len(), expected.len());
    let mut state = Av2ReferenceState::default();
    for (i, unit) in units.iter().enumerate() {
        let frame = &unit.frames()[0];
        let info = frame.info();
        assert_eq!(info.delta_q_uv_ac(), Some(expected[i]));
        let payload = unit.obus()[frame.obu_range().start].obu.payload();
        let ctx = Av2FrameContext {
            header: frame.header(),
            sequence: seq,
            multi_frame: None,
            references: Some(&state),
            first_picture_in_tu: true,
        };
        let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
        assert_eq!(&report.parsed.unwrap(), info);
        assert_partition(&report.tree, payload.len());
        if i < 2 {
            let q = info.quantization.unwrap();
            assert!(q.diff_uv_delta && q.delta_q_u_dc.is_none() && q.delta_q_v_dc.is_none());
            for (j, plane) in ["u", "v"].into_iter().enumerate() {
                let name = format!("frame_header_info.quantization.delta_q_{plane}");
                assert!(report.tree.find_by_path(&format!("{name}_dc")).is_none());
                let ac = report
                    .tree
                    .find_by_path(&format!("{name}_ac.delta_q"))
                    .unwrap();
                let start = [30, 47][i] + 8 * j;
                assert_eq!(ac.span.start, BitPos::from_total_bits(0, start));
                assert_eq!(ac.span.end, BitPos::from_total_bits(0, start + 7));
                assert_eq!(ac.value, SyntaxValue::Int(expected[i][j].into()));
                assert_eq!(report.tree.node_at_bit(ac.span.start), BitHit::Node(ac.id));
            }
        }
        state.observe(frame, true);
    }
}

#[test]
fn tip_chroma_deltas_use_the_signed_mean_and_survive_reference_refreshes() {
    use codec_av2::frame::Av2ReferenceSources;

    let bytes = include_bytes!("../data/avm-tip-chroma-deltas.obu");
    let units = assemble_records(bytes, &[(0, bytes.len())]);
    let mut refs = Av2ReferenceSources::default();
    let expected = [
        [0, 0],
        [63, -63],
        [32, -31],
        [48, -47],
        [40, -39],
        [44, -43],
    ];
    assert_eq!(units.len(), expected.len());
    for (i, unit) in units.iter().enumerate() {
        let frame = &unit.frames()[0];
        assert_eq!(frame.info().delta_q_uv_ac(), Some(expected[i]));
        let snapshot = refs.snapshot();
        refs.observe(frame, true, i);
        let payload = unit.obus()[frame.obu_range().start].obu.payload();
        let ctx = Av2FrameContext {
            header: frame.header(),
            sequence: frame.config().sequence(),
            multi_frame: None,
            references: Some(&snapshot.restore()),
            first_picture_in_tu: true,
        };
        let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
        assert_eq!(&report.parsed.unwrap(), frame.info());
        assert_partition(&report.tree, payload.len());
        if i >= 2 {
            for (plane, delta) in ["u", "v"].into_iter().zip(expected[i]) {
                let field = report
                    .tree
                    .find_by_path(&format!(
                        "frame_header_info.inherited_tip_delta_q_{plane}_ac"
                    ))
                    .unwrap();
                assert_eq!(field.value, SyntaxValue::Int(delta.into()));
                assert_eq!(field.span.effective_bits, 0);
                assert_eq!(
                    field.span.start,
                    BitPos::from_total_bits(0, 34 + 3 * (i - 2))
                );
            }
        }
    }
}

#[test]
fn invalid_tip_pairs_are_rejected_at_the_enabling_bit() {
    fn reject(units: &[Av2TemporalUnit], payload: &[u8], field: &str, bit: usize) {
        let mut state = Av2ReferenceState::default();
        for u in &units[..2] {
            state.observe(&u.frames()[0], true);
        }
        let frame = &units[2].frames()[0];
        let ctx = Av2FrameContext {
            header: frame.header(),
            sequence: frame.config().sequence(),
            multi_frame: None,
            references: Some(&state),
            first_picture_in_tu: true,
        };
        let raw = Bytes::copy_from_slice(payload);
        let mut plain = ByteReader::new(raw.clone());
        let err = Av2FrameInfo::decode_wire_with(&mut plain, ctx).unwrap_err();
        let (report, rest) = Av2FrameInfo::inspect_prefix_with(raw, ctx);
        assert_eq!(plain.remaining(), rest.len());
        assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
        assert!(matches!(
            err,
            Av2CodecError::InvalidField {
                field: "tip_reference_pair",
                ..
            }
        ));
        let field = report
            .tree
            .find_by_path(&format!("frame_header_info.prediction.{field}"))
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.start, BitPos::from_total_bits(0, bit));
        assert_eq!(field.span.end, BitPos::from_total_bits(0, bit + 1));
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == field.id && d.span == field.span)
        );
    }
    const SOURCE: &[u8] = include_bytes!("../data/avm-tip-past.obu");
    let units = assemble_records(SOURCE, &[(0, SOURCE.len())]);
    for (payload, bit) in [
        (&[0xe0, 0x0a, 0xa0, 0x73, 0x50][..], 26), // current and future
        (&[0xe0, 0x2a, 0xa0, 0x73, 0x50], 26),     // past and current
        (&[0xe0, 0x4a, 0xa0, 0x33, 0x50], 26),     // key slot 0 twice
        (&[0xf0, 0x4a, 0xa0, 0x47, 0xff, 0x9a, 0x80], 39), // 64x16 vs 128x16
    ] {
        reject(&units, payload, "use_ref_frame_mvs", bit);
    }
    // A coded inter frame can select TIP as a reference. Moving the
    // original SVT output from hint 1 to 0 leaves no past reference.
    let mut inter = IVF[534..551].to_vec();
    inter[1] &= !0x08;
    reject(&assemble_fixture(), &inter, "tip_frame_mode", 21);
}

#[test]
fn avm_two_column_tile_lengths_and_original_sample_offsets() {
    const SOURCE: &[u8] = include_bytes!("../data/avm-tiles.ivf");
    let units = assemble_records(SOURCE, &[(44, 2419), (2431, 2957), (2969, 3168)]);
    let expected = [
        (37, 79..81, 81..1250, 1250..2419),
        (100, 2449..2451, 2451..2713, 2713..2957),
        (60, 2982..2983, 2983..3091, 3091..3168),
    ];
    assert_eq!(units.len(), expected.len());
    let mut state = Av2ReferenceState::default();
    for (unit, (bits, size, left, right)) in units.iter().zip(expected) {
        let [frame] = unit.frames() else {
            panic!("one coded picture per TU");
        };
        let record = &unit.obus()[frame.obu_range().start];
        let payload = record.obu.payload();
        let origin = record.range().end - payload.len();
        let ctx = Av2FrameContext {
            header: frame.header(),
            sequence: frame.config().sequence(),
            multi_frame: frame.config().multi_frame(),
            references: Some(&state),
            first_picture_in_tu: true,
        };
        let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
        let info = report.parsed.unwrap();
        assert_eq!(&info, frame.info());
        assert_partition(&report.tree, payload.len());
        assert_eq!(info.header_bits(), Some(bits));
        assert_eq!(info.tile_info.as_ref().unwrap().grid().columns(), 2);
        assert!(info.has_all_tiles());
        let field = report
            .tree
            .find_by_path("tiles[0].tile_size_minus_1")
            .unwrap();
        assert_eq!(field.span.start, BitPos::from_byte(size.start - origin));
        assert_eq!(field.span.end, BitPos::from_byte(size.end - origin));
        assert_eq!(field.value, SyntaxValue::UInt((left.len() - 1) as u64));
        let mut wire_size = [0; 4];
        wire_size[..size.len()].copy_from_slice(&SOURCE[size]);
        assert_eq!(u32::from_le_bytes(wire_size) as usize + 1, left.len());
        assert_eq!(info.tile_groups[0].tiles.len(), 2);
        for (index, range) in [left, right].into_iter().enumerate() {
            let tile = &info.tile_groups[0].tiles[index];
            assert_eq!(tile.data, range.start - origin..range.end - origin);
            assert_eq!(&payload[tile.data.clone()], &SOURCE[range]);
            let field = report
                .tree
                .find_by_path(&format!("tiles[{index}].data"))
                .unwrap();
            assert_eq!(field.span.start, BitPos::from_byte(tile.data.start));
            assert_eq!(field.span.end, BitPos::from_byte(tile.data.end));
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
        }
        state.observe(frame, true);
    }
}

#[test]
fn reordered_svt_frames_preserve_qindex_width_display_hints_and_all_seven_slots() {
    let eight = assemble_records(
        include_bytes!("../data/reordered.ivf"),
        &[
            (44, 452),
            (464, 3315),
            (3327, 4345),
            (4357, 6268),
            (6280, 7206),
            (7218, 9292),
            (9304, 10434),
        ],
    );
    let ten = assemble_records(
        include_bytes!("../data/reordered-ten-bit.ivf"),
        &[(44, 969), (981, 4780), (4792, 6118)],
    );
    assert_eq!(
        output::displayed_offsets(&eight),
        [
            68, 2295, 1420, 3329, 480, 5439, 4359, 6282, 466, 8207, 7220, 9306
        ]
    );
    assert_eq!(output::displayed_offsets(&ten), [68, 3435, 2165, 4794, 983]);
    for (units, hints, q_width, last_slots) in [
        (
            &eight,
            &[0, 8, 4, 2, 1, 3, 6, 5, 7, 10, 9, 11][..],
            8,
            &[2, 0, 3, 1, 6, 5, 4][..],
        ),
        (&ten, &[0, 4, 2, 1, 3][..], 9, &[1, 4, 5, 0][..]),
    ] {
        assert_eq!(units.len(), hints.len());
        let mut state = Av2ReferenceState::default();
        for (unit, hint) in units.iter().zip(hints) {
            let [frame] = unit.frames() else {
                panic!("one coded picture per TU")
            };
            let payload = unit.obus()[frame.obu_range().start].obu.payload();
            let ctx = Av2FrameContext {
                header: frame.header(),
                sequence: frame.config().sequence(),
                multi_frame: frame.config().multi_frame(),
                references: Some(&state),
                first_picture_in_tu: true,
            };
            let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
            assert_partition(&report.tree, payload.len());
            let info = report.parsed.unwrap();
            assert_eq!(&info, frame.info());
            assert_eq!(info.display_order_hint(), Some(*hint));
            assert!(info.has_all_tiles());
            let q = report
                .tree
                .find_by_path("frame_header_info.quantization.base_q_idx")
                .unwrap();
            assert_eq!(q.span.effective_bits, q_width);
            assert_eq!(
                q.value,
                SyntaxValue::UInt(u64::from(info.base_q_idx().unwrap()))
            );
            state.observe(frame, true);
        }
        let last = units.last().unwrap().frames()[0].info();
        assert_eq!(last.reference_slots(), Some(last_slots));
        assert_eq!(last.primary_reference(), Some(0));
    }
}
