//! Admission and physical syntax are identical without the pixel backend.
#[path = "decode/mfh.rs"]
mod mfh;

use codec_av2::{
    assembly::{Av2AssemblyError, Av2TemporalAssembler, Av2TemporalUnit},
    decode::check_unit,
    errors::Av2CodecError,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceSources, Av2SegmentSource},
    obu::{Av2Obu, Av2ObuStream},
    seq::Av2TileLayout,
};
use wire_codec::{
    BitHit, BitPos, NodeStatus, SyntaxValue, WireDecode, WireEncode, WireInspect, WireInspectWith,
};

fn sample(name: &str) -> Vec<u8> {
    mfh::cases()
        .into_iter()
        .find(|case| case.0 == name)
        .unwrap()
        .1
}

fn assemble(bytes: &[u8]) -> Vec<Av2TemporalUnit> {
    let mut assembler = Av2TemporalAssembler::default();
    let mut output = Vec::new();
    let mut start = 0;
    for obu in Av2ObuStream::decode_exact(bytes).unwrap().obus {
        let len = obu.encoded_len();
        output.extend(assembler.push(start, obu).unwrap());
        start += len;
    }
    output.extend(assembler.finish().unwrap());
    assert_eq!(start, bytes.len());
    output
}

#[test]
fn admission_preserves_the_original_widths_masks_and_reference_decisions() {
    for (name, bytes, _) in mfh::cases() {
        let units = assemble(&bytes);
        let mut references = Av2ReferenceSources::default();
        for (i, unit) in units.iter().enumerate() {
            check_unit(unit).unwrap_or_else(|err| panic!("{name} frame {i}: {err}"));
            let [frame] = unit.frames() else {
                panic!("{name}")
            };
            let record = &unit.obus()[frame.obu_range().start];
            let state = references.snapshot().restore();
            let report = Av2FrameInfo::inspect_bytes_with(
                record.obu.payload().clone(),
                Av2FrameContext {
                    header: frame.header(),
                    sequence: frame.config().sequence(),
                    multi_frame: frame.config().multi_frame(),
                    references: Some(&state),
                    first_picture_in_tu: true,
                },
            );
            assert_eq!(&report.parsed.unwrap(), frame.info(), "{name} frame {i}");
            assert!(!report.tree.output_budget_exhausted);
            assert!(report.tree.diagnostics.is_empty());
            if name == "ineligible" {
                let seq = frame.config().syntax();
                assert!(
                    seq.sequence_tile_config
                        .as_ref()
                        .unwrap()
                        .allow_tile_info_change
                );
                assert!(
                    report
                        .tree
                        .find_by_path("frame_header_info.tile_info.reuse_tile_info")
                        .is_none()
                );
                let uniform = report
                    .tree
                    .find_by_path("frame_header_info.tile_info.uniform_tile_spacing_flag")
                    .unwrap();
                assert_eq!(uniform.span.start, BitPos::from_total_bits(0, 9));
                assert_eq!(uniform.span.end, BitPos::from_total_bits(0, 10));
                assert_eq!(uniform.value, SyntaxValue::Bool(true));
            }
            if name.starts_with("video-") {
                let selected = report
                    .tree
                    .find_by_path("frame_header_info.tile_info.reuse_tile_info");
                if matches!(name, "video-local" | "video-reuse") {
                    let node = selected.unwrap();
                    let start = if i == 0 { 19 } else { 26 };
                    assert_eq!(node.value, SyntaxValue::Bool(name == "video-reuse"));
                    assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
                    assert_eq!(node.span.end, BitPos::from_total_bits(0, start + 1));
                    assert_eq!(
                        report.tree.node_at_bit(node.span.start),
                        BitHit::Node(node.id)
                    );
                } else {
                    assert!(selected.is_none());
                }
                let tiles = frame.info().tile_info.as_ref().unwrap();
                assert_eq!(tiles.grid().columns(), 2);
                assert_eq!(tiles.layout.is_some(), name == "video-local");
                assert_eq!(
                    frame.info().frame_size_override_flag,
                    Some(name == "video-native")
                );
                assert_eq!(frame.display_size(), Some((512, 128)));
                assert_eq!(frame.config().syntax().prefix.max_frame_width(), 768);
            }
            if name == "interleaved" && i == 1 {
                let tree = &report.tree;
                for (path, start, end, value) in [
                    (
                        "frame_header_info.prefix.cur_mfh_id",
                        1,
                        10,
                        SyntaxValue::UInt(15),
                    ),
                    (
                        "frame_header_info.frame_size_override_flag",
                        12,
                        13,
                        SyntaxValue::Bool(false),
                    ),
                    (
                        "frame_header_info.tools.segments.segmentation.reuse_seg_info",
                        43,
                        44,
                        SyntaxValue::Bool(true),
                    ),
                    (
                        "frame_header_info.tools.deblocking.allow_df_sub_pu",
                        46,
                        47,
                        SyntaxValue::Bool(false),
                    ),
                ] {
                    let node = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
                    assert_eq!(node.value, value);
                    assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
                    assert_eq!(node.span.end, BitPos::from_total_bits(0, end));
                    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
                }
                assert!(tree.nodes.iter().all(|n| !matches!(
                    n.name(),
                    "frame_width_minus_1"
                        | "frame_height_minus_1"
                        | "apply_deblocking_filter"
                        | "feature_value"
                )));
            }
            references.observe(frame, true, i).unwrap();
        }
    }
}

#[test]
fn explicit_and_reference_sizes_take_precedence_over_multi_frame_dimensions() {
    let units = assemble(&sample("frame-size-wins"));
    assert_eq!(units.len(), 4);
    for (i, unit) in units.iter().enumerate() {
        let frame = &unit.frames()[0];
        let size = frame
            .config()
            .multi_frame()
            .unwrap()
            .multi_frame_header()
            .unwrap()
            .frame_size
            .unwrap();
        assert_eq!(
            (size.mfh_frame_width_minus_1, size.mfh_frame_height_minus_1),
            (55, 47)
        );
        assert_eq!(frame.display_size(), Some((64, 64)));
        assert_eq!(frame.info().frame_size_override_flag, Some(true));
        let params = frame.info().parameters.as_ref().unwrap();
        if i == 0 {
            assert_eq!(params.frame_width_minus_1, Some(63));
            assert_eq!(params.frame_height_minus_1, Some(63));
        } else {
            assert_eq!(params.found_ref.last(), Some(&true));
            assert_eq!(params.frame_width_minus_1, None);
            assert_eq!(params.frame_height_minus_1, None);
        }
    }
}

#[test]
fn maximum_id_is_fifteen_and_minus_one_cannot_be_fifteen() {
    let bytes = sample("interleaved");
    let data = &bytes[127..141];
    let report = Av2Obu::inspect_slice(data);
    let obu = report.parsed.unwrap();
    let header = obu.multi_frame_header().unwrap();
    assert_eq!(header.mfh_id_minus_1, 14);
    assert_eq!(header.segments[0].feature_value, -32);
    assert_eq!(obu.encode_to_vec().unwrap(), data);
    let id = "open_bitstream_unit.multi_frame_header_obu.mfh_id_minus_1";
    let node = report.tree.find_by_path(id).unwrap();
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 17));
    assert_eq!(node.span.end, BitPos::from_total_bits(0, 24));
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
    let raw = report
        .tree
        .find_by_path(
            "open_bitstream_unit.multi_frame_header_obu.seg_info[0].feature[0].feature_value",
        )
        .unwrap();
    assert_eq!(raw.value, SyntaxValue::Int(-32));
    assert_eq!(raw.span.start, BitPos::from_total_bits(0, 56));
    assert_eq!(raw.span.end, BitPos::from_total_bits(0, 66));
    let invalid = [6, 0x0c, 0x84, 0x2c, 0xcf, 0xdf, 0x88];
    let report = Av2Obu::inspect_slice(&invalid);
    for result in [report.parsed, Av2Obu::decode_exact(&invalid[..])] {
        assert!(matches!(
            result,
            Err(Av2CodecError::InvalidField {
                field: "mfh_id_minus_1",
                value: 15
            })
        ));
    }
    let bad = report.tree.find_by_path(id).unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(bad.span.start, node.span.start);
    assert_eq!(bad.span.end, BitPos::from_total_bits(0, 26));
}

#[test]
fn active_table_and_mask_follow_the_selected_definition_only() {
    let stream = assemble(&sample("interleaved"));
    for (unit, offset) in stream.iter().zip([31, 127, 31, 127]) {
        let frame = &unit.frames()[0];
        assert_eq!(frame.config().multi_frame_offset(), Some(offset));
        assert_eq!(frame.display_size(), Some((64, 64)));
        assert_eq!(frame.info().frame_size_override_flag, Some(false));
        assert_eq!(frame.config().syntax().prefix.max_frame_width(), 96);
        assert!(
            !frame
                .config()
                .syntax()
                .sequence_segment_config
                .seq_allow_seg_info_change
        );
    }
    assert!(
        stream[0]
            .config()
            .unwrap()
            .same_decoder_config(stream[2].config().unwrap())
    );
    assert!(
        !stream[0]
            .config()
            .unwrap()
            .same_decoder_config(stream[1].config().unwrap())
    );
    for (name, sources) in [
        ("interleaved", ["mfh", "sequence", "mfh"]),
        ("adaptive", ["mfh", "frame", "mfh"]),
        ("extended", ["mfh", "frame", "mfh"]),
        ("table-mismatch", ["frame"; 3]),
        ("no-sequence-table", ["mfh"; 3]),
    ] {
        let stream = assemble(&sample(name));
        for (i, (unit, source)) in stream[1..].iter().zip(sources).enumerate() {
            let frame = &unit.frames()[0];
            let tools = frame.info().tools.as_ref().unwrap();
            let seg = tools.segments.segmentation.as_ref().unwrap();
            let expected_rows = if name == "extended" { 16 } else { 8 };
            let mfh = frame
                .config()
                .multi_frame()
                .unwrap()
                .multi_frame_header()
                .unwrap();
            let (actual, rows) = match &seg.source {
                Av2SegmentSource::Frame(rows) => ("frame", rows),
                Av2SegmentSource::MultiFrame => ("mfh", &mfh.segments),
                Av2SegmentSource::Sequence => (
                    "sequence",
                    &frame.config().syntax().sequence_segment_config.segments,
                ),
            };
            assert_eq!(actual, source, "{name}");
            assert_eq!(rows.len(), expected_rows);
            if name == "interleaved" {
                assert_eq!(rows[0].feature_value, if i == 1 { 8 } else { -32 });
            }
            if name == "adaptive" && i == 1 {
                assert_eq!(
                    mfh.mfh_apply_deblocking_filter,
                    Some([false, false, true, true])
                );
                assert_eq!(
                    tools.deblocking.as_ref().unwrap().apply_deblocking_filter,
                    [false; 4]
                );
            }
        }
    }
}

#[test]
fn failed_in_band_replacement_preserves_the_external_snapshot_and_breaks_continuity() {
    let bytes = sample("interleaved");
    let read = |data: &[u8]| Av2Obu::decode_exact(data).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    let seq = read(&bytes[2..31]);
    let key = read(&bytes[37..125]);
    let inter = read(&bytes[141..158]);
    let ext = read(&bytes[127..141]);
    assembler
        .install_external_parameters(600, &[seq, read(&bytes[31..37]), ext.clone()])
        .unwrap();
    let first = assembler
        .assemble_external_unit(800, vec![key.clone()])
        .unwrap();
    // A replacement of MFH 15 specifies width 97 with sequence maximum 96.
    let oversized = read(&[
        0x0c, 0x0c, 0x8f, 0xb3, 0x60, 0x7f, 0xfa, 0x3e, 0xd1, 0xf4, 0, 0, 8,
    ]);
    let err = assembler
        .assemble_external_unit(900, vec![oversized, inter.clone()])
        .unwrap_err();
    assert!(matches!(
        err,
        Av2CodecError::Assembly {
            offset: 900,
            problem: Av2AssemblyError::MultiFrameSize,
        }
    ));
    let restart = assembler.assemble_external_unit(1000, vec![key]).unwrap();
    assert!(!restart.follows(&first.position()));
    let second = assembler.assemble_external_unit(1100, vec![inter]).unwrap();
    let config = second.config().unwrap();
    assert!(config.multi_frame_is_external());
    assert_eq!(config.multi_frame_offset(), Some(635));
    assert_eq!(config.multi_frame(), Some(&ext));
    assert_eq!(second.obus().len(), 1);
    check_unit(&second).unwrap();
    #[cfg(feature = "decode")]
    {
        use codec_av2::decode::{DecodeError, Decoder, OutputMode};
        let mut decoder = Decoder::new(OutputMode::Reconstruction);
        decoder.decode_frame(&first, 0).unwrap().unwrap();
        assert!(matches!(
            decoder.decode_frame(&second, 0),
            Err(DecodeError::MissingReference)
        ));
        decoder.decode_frame(&restart, 0).unwrap().unwrap();
        let picture = decoder.decode_frame(&second, 0).unwrap().unwrap();
        let mut original = Decoder::default();
        let units = assemble(&bytes);
        original.decode_frame(&units[0], 0).unwrap().unwrap();
        let expected = original.decode_frame(&units[1], 0).unwrap().unwrap();
        for plane in 0..3 {
            assert!(picture.rows_u8(plane).eq(expected.rows_u8(plane)));
        }
    }
}

#[test]
fn explicit_intra_tile_widths_remain_distinct_at_the_same_tile_count() {
    for (name, widths) in [("explicit", [1, 1]), ("unequal", [0, 2])] {
        let units = assemble(&sample(name));
        check_unit(&units[0]).unwrap();
        let frame = &units[0].frames()[0];
        let seq = frame.config().syntax();
        let Av2TileLayout::Explicit(layout) = &seq.sequence_tile_config.as_ref().unwrap().layout
        else {
            panic!("{name}");
        };
        assert_eq!(layout.width_in_sbs_minus_1, widths);
        assert_eq!(frame.tile_grid().unwrap().columns(), 2);
        assert_eq!(frame.display_size(), Some((512, 128)));
        assert!(frame.info().tile_info.as_ref().unwrap().layout.is_none());
    }
}
