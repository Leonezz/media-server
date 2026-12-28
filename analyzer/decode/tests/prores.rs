//! A hand-coded 16×16 grey frame. Exercise both physical record shapes
//! and two interleaved fields through the public input and playback APIs.
use analyzer_core::{AnalysisSession, FrameId, FrameKind, VideoColor};
use analyzer_inputs::{Inputs, indexed_video_color};
use analyzer_playback::{
    ChannelView, PlaneLayout, VideoDecoder,
    reconstruction::{Component, ResidualSource},
    regions::{EvidenceError, SampleRows},
};
use tokio_util::bytes::Bytes;

const FLAT: &[u8] = &[
    0, 0, 0, 50, b'i', b'c', b'p', b'f', 0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16, 0x80,
    0x13, 1, 1, 1, 0, 0, 0, 0x40, 0, 0, 0, 22, 0, 1, 0x30, 0, 12, 0x30, 5, 0, 2, 0, 2, 0x82, 0x30,
    0x82, 0, 0x82, 0,
];

fn open(samples: &[&[u8]]) -> AnalysisSession {
    let mut file = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff\
        \x16\x54\xae\x6b\x9d\xae\x9b\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\
        \x86\x88V_PRORES\x63\xa2\x84apch\x1f\x43\xb6\x75\xff\xe7\x80"
        .to_vec();
    for (i, raw) in samples.iter().enumerate() {
        assert!(raw.len() < 123);
        file.extend([0xa3, 0x84 + raw.len() as u8, 0x81, 0, 40 * i as u8, 0x80]);
        file.extend_from_slice(raw);
    }
    Inputs::from_bytes("prores.mkv", Bytes::from(file), None).unwrap()
}

#[test]
fn independent_records_keep_exact_native_samples_and_signal() {
    let mut broken = FLAT.to_vec();
    broken[44..46].fill(0);
    let mut unknown = FLAT.to_vec();
    unknown[22..25].copy_from_slice(&[0, 2, 0]);
    let session = open(&[&FLAT[8..], &broken, FLAT, &unknown]);
    let mut cursor = analyzer_decode::playback().video();
    assert_eq!(session.frames[0].kind, FrameKind::VideoKey);
    for index in [2, 0] {
        let id = FrameId(index);
        assert!(cursor.supports_thumbnail(&session, id));
        let result = cursor.decode_frame(&session, id);
        let p = result.frame().unwrap();
        assert_eq!(
            (p.width(), p.height(), p.layout()),
            (16, 16, PlaneLayout::Yuv422)
        );
        assert_eq!(p.source_bit_depth(), 10);
        assert_eq!(p.pts_ms, i64::from(index) * 40);
        assert_eq!(p.yuv_at(15, 15), Some([512; 3]));
        let blocks = p.blocks.as_ref().unwrap();
        let region = blocks.regions().unwrap();
        assert!(!region.interleaved_fields());
        assert!(region.alpha_replay().is_none());
        let origin = region.origin((15, 15).into()).unwrap();
        let start = if index == 0 { 30 } else { 38 };
        assert_eq!(origin.bits, start * 8..(start + 12) * 8);
        assert_eq!(origin.resolve(&session).unwrap().frame_id, id);
        assert!(blocks.region_at(16, 0).is_none());
        assert_eq!(
            region.sample((0, 0), Component::Y),
            Err(EvidenceError::NotCaptured)
        );
        let replay = region.sample_replay().unwrap();
        for component in Component::ALL {
            let trace = replay(&session, id, p, (15, 15), component, &mut || false).unwrap();
            assert_eq!(trace.rows, SampleRows::Frame);
            assert_eq!(
                trace.block.rect.x,
                if component == Component::Y { 8 } else { 0 }
            );
            assert_eq!(trace.selected, 63);
            assert_eq!(trace.block.pre_filter, [512; 64]);
            let ResidualSource::Coded(tx) = trace.block.source else {
                panic!()
            };
            assert_eq!(tx.scan_to_raster.len(), 64);
            assert_eq!(tx.levels, [0; 64]);
        }
        assert!(replay(&session, id, p, (0, 0), Component::Y, &mut || true).is_err());
        assert!(
            replay(
                &session,
                FrameId(2 - index),
                p,
                (0, 0),
                Component::Y,
                &mut || false
            )
            .is_err()
        );
        assert!(replay(&open(&[FLAT]), id, p, (0, 0), Component::Y, &mut || false).is_err());
        assert_eq!(
            p.color.coded(),
            VideoColor {
                primaries: Some(1),
                transfer: Some(1),
                matrix: Some(1),
                full_range: None
            }
        );
        assert_eq!(indexed_video_color(&session, id), Some(p.color.coded()));
        assert!(
            cursor
                .decode_thumbnail(&session, id, || true)
                .frame()
                .is_none()
        );
        let thumb = cursor.decode_thumbnail(&session, id, || false);
        assert!(thumb.frame().unwrap().blocks.is_none());
        assert_eq!(
            thumb.frame().unwrap().to_rgba(ChannelView::Rgb),
            p.to_rgba(ChannelView::Rgb)
        );
        let error = cursor.decode_frame(&session, FrameId(1));
        assert!(error.frame().is_none());
    }
    let state = cursor.decode_frame(&session, FrameId(3));
    let last = state.frame().unwrap();
    assert_eq!(last.color.coded(), VideoColor::default());
    assert_ne!(last.matrix(), analyzer_playback::YuvMatrix::Identity);
}

#[test]
fn field_pairs_produce_one_picture_and_preserve_odd_bottom_edge() {
    for (mode, top, bottom) in [(0x84, 520, 504), (0x88, 504, 520)] {
        let mut raw = FLAT.to_vec();
        raw.extend_from_slice(&FLAT[28..]);
        raw[3] = 72;
        raw[19] = 17;
        raw[20] = mode;
        for (offset, dc) in [(0, 0xa2), (22, 0x9e)] {
            raw[39 + offset] = 16;
            raw[44 + offset] = dc;
        }
        let s = open(&[&raw]);
        let mut cursor = analyzer_decode::playback().video();
        let id = FrameId(0);
        assert_eq!(s.presentation().displays_for_record(id).count(), 1);
        let state = cursor.decode_frame(&s, id);
        let f = state.frame().unwrap();
        let blocks = f.blocks.as_ref().unwrap();
        let probe = blocks.regions().unwrap();
        assert!(probe.interleaved_fields());
        for y in 0..17 {
            let at = (15, y);
            let r = blocks.region_at(at.0, at.1).unwrap();
            assert_eq!((r.rect.y, r.rect.height), (y, 1));
            assert_eq!(r.index, u32::from((mode == 0x84) != (y % 2 == 0)));
            assert_eq!(probe.layout(at).unwrap().transform.height, 1);
            let trace =
                probe.sample_replay().unwrap()(&s, id, f, at, Component::Y, &mut || false).unwrap();
            assert_eq!(
                trace
                    .rows
                    .display_row(trace.block.rect.y + trace.selected as u32 / 8),
                Some(y)
            );
            assert_eq!(
                trace.block.pre_filter[trace.selected],
                f.component_at(Component::Y, 15, y).unwrap()
            );
            assert_eq!(
                f.probe_pixel(15, y).unwrap().luma_y,
                if y % 2 == 0 { top } else { bottom }
            );
        }
    }
}

#[test]
fn focused_entropy_partitions_are_attached_to_the_original_frame_offsets() {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    use wire_codec::{BitHit, BitPos, InspectFocus, SyntaxValue};
    let mut broken = FLAT.to_vec();
    broken[44..46].fill(0);
    let s = open(&[FLAT, &FLAT[8..], &broken]);
    for (i, prefix) in [(0, 8), (1, 0), (2, 8)] {
        let id = s.frames[i].sub_units[0];
        let unit = s.sub_unit(id).unwrap();
        let read = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(id));
        let initial = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        let region = initial.region_for_unit(&s, id).unwrap();
        assert!(read(&s, unit, None, &mut || true).is_err());
        assert!(
            read(
                &s,
                unit,
                Some(InspectFocus::Byte(unit.byte_range.len())),
                &mut || false
            )
            .is_err()
        );
        for start in [prefix + 36, prefix + 38, prefix + 40] {
            let page = read(&s, unit, Some(InspectFocus::Byte(start)), &mut || false).unwrap();
            let view = initial.with_unit_page(&s, region, page).unwrap();
            assert_eq!(view.raw_bytes, initial.raw_bytes);
            assert!(!initial.unit_loaded(id));
            assert!(view.unit_loaded(id));
            if i == 2 && start == prefix + 36 {
                assert!(view.unit_error(id).is_some());
                assert!(!view.tree.diagnostics.is_empty());
                continue;
            }
            assert!(view.unit_error(id).is_none(), "{:?}", view.unit_error(id));
            let bit = BitPos::from_total_bits(0, start * 8 + 1);
            let BitHit::Node(owner) = view.tree.node_at_bit(bit) else {
                panic!()
            };
            let node = view.tree.get(owner).unwrap();
            assert_eq!(node.name(), "suffix");
            assert_eq!(node.span.start, bit);
            assert_eq!(node.value, SyntaxValue::UInt(0));
            assert_eq!(
                view.tree
                    .nodes
                    .iter()
                    .filter(|n| n.name() == "first_dc_coeff")
                    .count(),
                1
            );
        }
    }
}

// Two hand-coded samples share a tiny Matroska file with the CLI and both
// workbenches. The complete 16×16 frame has runs of 15 and 241 samples.
// The body-only 15×17 record stores the bottom field first, padded to 16×16.
#[test]
fn alpha_replay_targets_numeric_leaves_in_both_record_shapes() {
    use analyzer_playback::{PredictionError, regions::AlphaDelta};
    use wire_codec::{BitHit, BitPos, InspectFocus};
    let open = || {
        Inputs::from_bytes(
            "alpha.mkv",
            Bytes::from_static(include_bytes!("prores-alpha.mkv")),
            None,
        )
        .unwrap()
    };
    let session = open();
    let mut decoder = analyzer_decode::playback().video();
    for (record, point, rows, sample, selected, diff_name, length_name) in [
        (
            0,
            (14, 0),
            SampleRows::Frame,
            32800,
            14,
            "delta",
            "short_run",
        ),
        (
            0,
            (0, 1),
            SampleRows::Frame,
            32797,
            16,
            "abs_minus_one",
            "long_run",
        ),
        (
            1,
            (14, 15),
            SampleRows::BottomField,
            63,
            126,
            "delta",
            "long_run",
        ),
        (
            1,
            (14, 16),
            SampleRows::TopField,
            127,
            142,
            "delta",
            "long_run",
        ),
    ] {
        let id = FrameId(record);
        let state = decoder.decode_frame(&session, id);
        let frame = state.frame().unwrap();
        let replay = frame
            .blocks
            .as_ref()
            .unwrap()
            .regions()
            .unwrap()
            .alpha_replay()
            .unwrap();
        let run = replay(&session, id, frame, point, &mut || false).unwrap();
        assert_eq!(
            run.sample,
            frame.probe_pixel(point.0, point.1).unwrap().alpha.unwrap()
        );
        assert_eq!(
            (run.rows, run.sample.value, run.selected),
            (rows, sample, selected)
        );
        assert_eq!(rows.display_row(run.field_point.1), Some(point.1));
        assert_eq!(run.field_point.0, point.0);
        assert_eq!(run.slice, usize::from(rows == SampleRows::TopField));
        if run.entry == 1 {
            assert_eq!(run.previous, Some(32800));
            assert_eq!(run.difference, AlphaDelta::Signed(-3));
            assert_eq!(run.run, 15..256);
        } else {
            assert_eq!(run.previous, None);
            assert_eq!(run.difference, AlphaDelta::Modulo(sample + 1));
        }
        for (origin, name) in [
            (&run.difference_origin, diff_name),
            (&run.run_origin, length_name),
        ] {
            let unit = origin.resolve(&session).unwrap();
            assert_eq!(unit.frame_id, id);
            assert!(
                origin.bits.start >= run.origin.bits.start
                    && origin.bits.end <= run.origin.bits.end
            );
            let read = analyzer_decode::playback()
                .unit_inspector(&session, unit.id)
                .unwrap();
            let start = BitPos::from_total_bits(0, origin.bits.start as usize);
            let view = read(
                &session,
                unit,
                Some(InspectFocus::Byte(start.byte as usize)),
                &mut || false,
            )
            .unwrap();
            let BitHit::Node(node) = view.tree.node_at_bit(start) else {
                panic!()
            };
            let leaf = view.tree.get(node).unwrap();
            assert_eq!(leaf.name(), name);
            assert_eq!(leaf.span.start, start);
            assert_eq!(
                leaf.span.end,
                BitPos::from_total_bits(0, origin.bits.end as usize)
            );
        }
        let mut calls = 0;
        assert!(matches!(
            replay(&session, id, frame, point, &mut || {
                calls += 1;
                calls == 2
            }),
            Err(PredictionError::Cancelled)
        ));
        assert!(replay(&open(), id, frame, point, &mut || false).is_err());
        assert!(replay(&session, FrameId(1 - record), frame, point, &mut || false).is_err());
        assert!(replay(&session, id, frame, (frame.width(), 0), &mut || false).is_err());
        let mut stale = frame.clone();
        stale.planes = stale
            .planes
            .with_alpha(
                run.sample.bit_depth,
                vec![0; (frame.width() * frame.height()) as usize],
                || false,
            )
            .unwrap();
        assert!(matches!(
            replay(&session, id, &stale, point, &mut || false),
            Err(PredictionError::Evidence(EvidenceError::Unverified))
        ));
    }
}

#[test]
fn partition_read_errors_keep_the_requested_stage_and_source() {
    use analyzer_playback::PredictionError;

    let bytes = Bytes::from_static(include_bytes!("prores-alpha.mkv"));
    let mut session = Inputs::from_bytes("alpha.mkv", bytes, None).unwrap();
    let id = FrameId(0);
    let state = analyzer_decode::playback()
        .video()
        .decode_frame(&session, id);
    let frame = state.frame().unwrap();
    let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
    // Preserve the index and snapshot but make the backing bytes unavailable.
    session.source = analyzer_core::ByteSource::from_bytes("alpha.mkv", Bytes::new());
    let alpha = probe.alpha_replay().unwrap()(&session, id, frame, (0, 1), &mut || false);
    let colour =
        probe.sample_replay().unwrap()(&session, id, frame, (0, 1), Component::Y, &mut || false);
    for (error, stage) in [
        (alpha.unwrap_err(), "prores.alpha"),
        (colour.unwrap_err(), "prores.replay"),
    ] {
        let PredictionError::Replay(error) = error else {
            panic!("expected a source read error, got {error}");
        };
        assert_eq!(error.stage(), stage);
        assert!(std::error::Error::source(&error).is_some());
    }
}

#[test]
fn alpha_focus_uses_the_stored_depth_and_exposes_lossless_runs() {
    use wire_codec::{InspectFocus, SyntaxValue};
    let mut bytes = FLAT[..38].to_vec();
    bytes[11] = 1;
    bytes[20] = 0xc0;
    bytes[25] = 2;
    bytes.extend_from_slice(&[
        0x40, 5, 0, 2, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0x30, 0x82, 0x30,
    ]);
    let alpha = bytes.len();
    // One 16-bit delta followed by a run covering all 256 pixels.
    bytes.extend_from_slice(&[0xa0, 0, 0, 0x7f, 0x80]);
    bytes[3] = bytes.len() as u8;
    bytes[32] = (bytes.len() - 28) as u8;
    bytes[37] = (bytes.len() - 38) as u8;
    let s = open(&[&bytes]);
    let id = s.frames[0].sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    let read = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    let view = read(&s, unit, Some(InspectFocus::Byte(alpha)), &mut || false).unwrap();
    assert!(view.error_message.is_none(), "{:?}", view.error_message);
    let run = view
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "long_run")
        .unwrap();
    assert_eq!(run.value, SyntaxValue::UInt(255));
    assert_eq!(run.span.byte_range(), alpha + 2..alpha + 5);
    let result = analyzer_decode::playback()
        .video()
        .decode_frame(&s, FrameId(0));
    let (bits, values) = result.frame().unwrap().planes.alpha().unwrap();
    assert_eq!(bits, 16);
    assert_eq!(values, &[0x3fff; 256]);
}
