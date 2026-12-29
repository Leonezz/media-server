mod common;

use analyzer_core::{AnalysisSession, ByteSource, FrameId, FrameKind, SliceKind};
use analyzer_decode::CodecBlocks;
use analyzer_decode::{
    BlockEvidence, BlockRect, ComponentResidual, DecodeState, DecodedVideoFrame, MotionVector,
    Prediction, VideoDecoder,
};
use analyzer_playback::dependencies::{InputKind, ReadRole};
use analyzer_playback::prediction::{
    Decision, MotionMethod, PredictorRule, TemporalScale, Weight, Weighting,
};
use analyzer_playback::reconstruction::{
    Component, FilterSettings, ResidualSource, Scan, TransformKind,
};
use tokio_util::bytes::{BufMut, Bytes, BytesMut};
use yams_diagnostics::{DiagnosticReport, find_source};

// libx264 r3108, medium, I420 at 25 fps, U=V=128. Strip SEI with filter_units=remove_types=6.
// threads=1:scenecut=0:keyint=24:ref=1:weightp=0:weightb=0:8x8dct=0:partitions=none:no-deblock=1:qp=24
// CABAC Main, 62×46 cropped from 64×48, display-order Y=16,96,176.
// cabac=1:bframes=1:b-adapt=0:b-pyramid=none:direct=spatial
const CABAC: &[u8] = include_bytes!("avc_cabac.h264");

// CAVLC Constrained Baseline, 64×64, cabac=0:bframes=0. The first IDR has Y=64
// except in [8,56)² where Y=20+((x/8)*21+(y/8)*39)%190 with integer division.
// The P picture shifts right by 4 and down by 2. Append an independent IDR
// with slices=2 and Y=80 on the first 32 rows, Y=160 on the remaining rows.
const CAVLC: &[u8] = include_bytes!("avc_cavlc.h264");

// Three 64×64 pictures with the same IDR pattern as CAVLC. Use the x264
// settings above with cabac=1:bframes=0:weightp=1:partitions=all.
// Frame i adds 20*i to Y, or translates down by 2*i and alternates
// right/left by 4*i in 8-row bands (pattern evaluated at the source point).
const WEIGHTED: &[u8] = include_bytes!("weighted.h264");
const SPLIT: &[u8] = include_bytes!("split.h264");
// Translation (4*i, 2*i) with the CABAC settings, direct=temporal:weightb=1.
const TEMPORAL: &[u8] = include_bytes!("tmvp.h264");

fn stream(bytes: &'static [u8]) -> (AnalysisSession, [FrameId; 3]) {
    let source = ByteSource::from_bytes("sample.h264", Bytes::from_static(bytes));
    let session =
        analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
            .unwrap();
    let ids = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    (session, ids)
}

fn ready(state: DecodeState) -> DecodedVideoFrame {
    match state {
        DecodeState::Ready(frame) => frame,
        DecodeState::CorruptedBestEffort { reason, .. } => panic!("{reason}"),
        DecodeState::Undecodable { missing_prereq, .. } => panic!("{missing_prereq}"),
    }
}

#[test]
fn loop_filter_windows_span_both_sides_of_avc_edges() {
    // libx264 QP 32, ipratio=1, keyint=1, 8x8dct=0, partitions=none,
    // deblock=1,1. Y/Cb/Cr = 64/96/170 and 72/104/162 on the two sides.
    // CABAC 32×16 (vertical MB edge) and CAVLC 16×16 (horizontal inner edge).
    const VERTICAL: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x4d, 0x40, 0x0a, 0xdc, 0xba, 0x10, 0x00, 0x00, 0x03, 0x00,
        0x10, 0x00, 0x00, 0x03, 0x03, 0x20, 0xf1, 0x22, 0x78, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee,
        0x06, 0x4b, 0x20, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0xd2, 0xfe, 0x5e, 0x1e, 0x04, 0xfe,
        0x34, 0x81, 0x3a, 0x1a, 0x5b, 0x23, 0x50, 0x6f, 0xa0, 0xe1,
    ];
    const HORIZONTAL: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xdd, 0xe8, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0c, 0x83, 0xc4, 0x89, 0xe0, 0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x06,
        0x4b, 0x20, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0xd2, 0x11, 0x83, 0xa0, 0x00, 0x20, 0x57,
        0x82, 0x20, 0x03, 0x42, 0x40, 0x00, 0x40, 0x09, 0x40,
    ];
    let inspect = |data: Bytes, point: (u32, u32)| {
        let source = ByteSource::from_bytes("edge.h264", data);
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let id = session.frames.last().unwrap().id;
        let frame = ready(
            analyzer_decode::playback()
                .video()
                .decode_frame(&session, id),
        );
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, &frame, point, || false)
            .unwrap();
        for (c, plane) in trace.inputs.planes.iter().enumerate() {
            assert_eq!(plane.issue, None, "at {point:?} in component {c}");
            if let Some(edge) = plane
                .groups
                .iter()
                .find(|g| matches!(g.kind, InputKind::Deblock { .. }))
            {
                assert_eq!(edge.reads.len(), if c == 0 { 8 } else { 4 });
                let InputKind::Deblock {
                    vertical,
                    before,
                    strength,
                    ..
                } = edge.kind
                else {
                    unreachable!()
                };
                assert_eq!(vertical, point.0 != 0);
                assert_eq!(strength, if vertical { 4 } else { 3 });
                for (i, read) in edge.reads.iter().enumerate() {
                    let role = if !vertical && c == 0 && matches!(i, 0 | 7) {
                        ReadRole::LoadedOnly
                    } else {
                        ReadRole::Kernel
                    };
                    assert_eq!(read.role, role, "component {c}, read {i}");
                }
                assert_eq!(edge.reads[edge.reads.len() / 2].value, before);
            }
        }
        trace.filters.unwrap()
    };
    // FFmpeg raw I420 with and without -skip_loop_filter all.
    for (data, point, neighbor, before, after) in [
        (
            VERTICAL,
            (16, 0),
            (15, 0),
            [[72, 104, 162], [65, 97, 171]],
            [[69, 102, 164], [68, 99, 169]],
        ),
        (
            HORIZONTAL,
            (0, 8),
            (0, 7),
            [[71, 106, 162], [65, 97, 171]],
            [[69, 103, 165], [67, 100, 168]],
        ),
    ] {
        let filters = inspect(Bytes::from_static(data), point);
        assert_eq!(
            filters.settings,
            FilterSettings::SliceOffsets {
                disable_idc: 0,
                alpha_c0: 2,
                beta: 2
            }
        );
        for (c, region) in filters.planes.iter().enumerate() {
            assert!(region.after_sao.is_none());
            for (k, pos) in [point, neighbor].into_iter().enumerate() {
                let i = region
                    .index_at(
                        analyzer_playback::PlaneLayout::Yuv420
                            .point(Component::ALL[c], pos)
                            .unwrap(),
                    )
                    .unwrap();
                assert_eq!(
                    (region.pre_filter[i], region.output()[i]),
                    (before[k][c], after[k][c])
                );
            }
        }
    }
    // Only change the last header byte, including cabac_alignment_one_bit.
    // idc=2 still permits filtering within the single slice. idc=1 disables it.
    for (header, idc, alpha_c0, beta) in [(0xba, 2, 0, 2), (0xaf, 1, 0, 0)] {
        let mut data = VERTICAL.to_vec();
        assert_eq!(data[39], 0xd2);
        data[39] = header;
        let filters = inspect(data.into(), (16, 0));
        assert_eq!(
            filters.settings,
            FilterSettings::SliceOffsets {
                disable_idc: idc,
                alpha_c0,
                beta
            }
        );
        if idc == 2 {
            assert_eq!(
                filters.planes[0].deblocked[..8],
                [65, 66, 67, 68, 69, 70, 71, 72]
            );
        } else {
            for region in &filters.planes {
                assert_eq!(region.pre_filter, region.deblocked);
            }
        }
    }
}

#[test]
fn cancelling_before_deblocking_discards_the_avc_trace_and_allows_a_retry() {
    let (session, [idr, _, _]) = stream(CABAC);
    let picture = ready(
        analyzer_decode::playback()
            .video()
            .decode_frame(&session, idr),
    );
    let mut replay = analyzer_decode::playback().video();
    // Cancel inside the single IDR before any filter observation is committed.
    let mut polls = 0;
    let cancelled = replay.trace_prediction(&session, idr, &picture, (16, 8), || {
        polls += 1;
        polls >= 3
    });
    assert!(cancelled.unwrap_err().to_string().contains("cancelled"));
    let retry = replay
        .trace_prediction(&session, idr, &picture, (16, 8), || false)
        .unwrap();
    assert!(retry.filters.is_ok());
}

#[test]
fn trace_cabac_records_the_selected_sub_partition_and_predictor_rule() {
    let (session, [_, first, second]) = stream(SPLIT);
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
    for (id, dims, sub, rule, difference) in [
        (
            first,
            (16, 8),
            None,
            PredictorRule::Directional(1),
            [-32, 0],
        ),
        (second, (8, 4), Some(0), PredictorRule::Median, [-64, -8]),
    ] {
        let image = ready(primary.decode_frame(&session, id));
        let trace = replay
            .trace_prediction(&session, id, &image, (32, 32), || false)
            .unwrap();
        let unit = trace.unit;
        assert_eq!((unit.rect.width, unit.rect.height), dims);
        assert_eq!((unit.index, unit.sub_index), (0, sub));
        let Decision::NeighborPrediction {
            kind: MotionMethod::Inter,
            lists: [Some(p), None],
        } = unit.decision
        else {
            panic!("expected an explicit partition")
        };
        // The two paths arrive at the same predictor by different rules.
        assert_eq!(p.rule, rule);
        assert_eq!(p.predictor, [16, -8]);
        assert_eq!(p.difference, Some(difference));
    }
}

#[test]
fn trace_temporal_direct_uses_collocated_motion_and_implicit_bi_weights() {
    let (session, [_, _, id]) = stream(TEMPORAL);
    let image = ready(
        analyzer_decode::playback()
            .video()
            .decode_frame(&session, id),
    );
    let mut replay = analyzer_decode::playback().video();
    let trace = replay
        .trace_prediction(&session, id, &image, (32, 32), || false)
        .unwrap();
    for (c, plane) in trace.inputs.planes.iter().enumerate() {
        assert_eq!(plane.issue, None);
        let mut lists = Vec::new();
        for input in &plane.groups {
            if let InputKind::Inter {
                list,
                frame,
                slot,
                interpolated,
                phase,
                ..
            } = input.kind
            {
                lists.push(list);
                assert_eq!(
                    session.picture_references(id).unwrap().slices[0].lists[list][slot],
                    Some(frame)
                );
                assert_eq!(phase, [0, 0]);
                assert_eq!(i32::from(input.reads[0].value), interpolated);
                assert_eq!(input.reads.len(), if c == 0 { 1 } else { 4 });
                assert!(
                    input.reads[1..]
                        .iter()
                        .all(|r| r.role == ReadRole::LoadedOnly)
                );
            }
        }
        assert_eq!(lists, [0, 1]);
    }
    let unit = trace.unit;
    assert!(matches!(
        unit.decision,
        Decision::NeighborPrediction {
            kind: MotionMethod::TemporalDirect,
            lists: [None, None]
        }
    ));
    let [col] = unit.collocated.as_slice() else {
        panic!("one collocated block")
    };
    assert_eq!(
        col.motion,
        Some((
            0,
            MotionVector {
                field: None,
                dx: -32,
                dy: -16,
                ref_idx: 0
            }
        ))
    );
    assert_eq!(
        col.scaling,
        Some(TemporalScale {
            td: 4,
            tb: 2,
            factor: 128
        })
    );
    assert_eq!(
        unit.motion.map(|m| m.map(|m| [m.dx, m.dy])),
        [Some([-16, -8]), Some([16, 8])]
    );
    assert_eq!(unit.weighting, Weighting::Implicit([32, 32]));
    let explicit = replay
        .trace_prediction(&session, id, &image, (0, 0), || false)
        .unwrap()
        .unit;
    assert!(matches!(
        explicit.decision,
        Decision::NeighborPrediction {
            kind: MotionMethod::Inter,
            lists: [None, Some(_)]
        }
    ));
    assert!(explicit.collocated.is_empty());
    assert_eq!(explicit.weighting, Weighting::Default);
}

#[test]
fn cavlc_pcm_retains_raw_samples_without_inventing_predictions() {
    // One baseline 16×16 IDR. mb_type=25, deblocking disabled, raw I420.
    let mut data = vec![
        0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xdd, 0xe8, 0x40, 0, 0, 3, 0, 0x40, 0, 0, 0x0c, 0x83,
        0xc4, 0x89, 0xe0, 0, 0, 0, 1, 0x68, 0xce, 6, 0x4b, 0x20, 0, 0, 0, 1, 0x65, 0x88, 0x84,
        0xa0, 0xd0,
    ];
    data.extend([74; 256]);
    data.extend([96; 64]);
    data.extend([147; 64]);
    data.push(0x80);
    let session = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("pcm.h264", data.into()),
        analyzer_inputs::formats::AVC_ANNEX_B,
    )
    .unwrap();
    let id = session.frames.last().unwrap().id;
    let frame = ready(
        analyzer_decode::playback()
            .video()
            .decode_frame(&session, id),
    );
    let trace = analyzer_decode::playback()
        .video()
        .trace_prediction(&session, id, &frame, (15, 15), || false)
        .unwrap();
    assert_eq!(trace.unit.decision, Decision::Pcm);
    assert_eq!(trace.block.mode, Prediction::Pcm);
    for (c, v) in [74, 96, 147].into_iter().enumerate() {
        let block = trace.reconstruction.planes[c].as_ref().unwrap();
        assert_eq!(block.source, ResidualSource::Pcm);
        assert_eq!(block.pre_filter, vec![v; if c == 0 { 256 } else { 64 }]);
        assert!(block.predictor.is_empty() && block.residual.is_empty());
        assert_eq!(trace.inputs.planes[c].issue, None);
        assert!(trace.inputs.planes[c].groups.is_empty());
    }
}

#[test]
fn explicit_biprediction_keeps_both_list_weights_and_the_combined_sample() {
    // CABAC with weighted_bipred_idc=1. The B slice has denominator 0,
    // unit weights and luma offsets +4/+12. The coded bins are unchanged.
    let mut data = CABAC.to_vec();
    let pps = data
        .windows(5)
        .position(|n| n == [0x68, 0xee, 0x0b, 0x2c, 0x80])
        .unwrap();
    data[pps + 2] = 0x4b;
    let b = data.len() - 7;
    assert_eq!(&data[b..], &[1, 0x9e, 0x45, 0x12, 0x2f, 0x53, 0x41]);
    data.splice(b..b + 5, [1, 0x9e, 0x45, 0x1d, 8, 0x50, 0x61, 0x22]);
    let session = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("explicit.h264", data.into()),
        analyzer_inputs::formats::AVC_ANNEX_B,
    )
    .unwrap();
    let id = session.frames.last().unwrap().id;
    let frame = ready(
        analyzer_decode::playback()
            .video()
            .decode_frame(&session, id),
    );
    let trace = analyzer_decode::playback()
        .video()
        .trace_prediction(&session, id, &frame, (0, 0), || false)
        .unwrap();
    // FFmpeg raw Y = (16 + 176) / 2 + (4 + 12) / 2.
    assert_eq!(frame.planes.as_u8().unwrap()[0][0], 104);
    let Weighting::Explicit([Some(a), Some(b)]) = trace.unit.weighting else {
        panic!("expected L0 and L1")
    };
    for (list, offset) in [(a, 4), (b, 12)] {
        assert_eq!(
            list[0],
            Weight {
                weight: 1,
                offset,
                log2_denom: 0
            }
        );
        assert_eq!(
            list[1..],
            [Weight {
                weight: 1,
                offset: 0,
                log2_denom: 0
            }; 2]
        );
    }
    assert_eq!(
        trace.reconstruction.planes[0].as_ref().unwrap().predictor[0],
        104
    );
    assert_eq!(trace.inputs.planes[0].issue, None);
    assert_eq!(trace.inputs.planes[0].groups.len(), 2);
}

#[test]
fn trace_explicit_weight_survives_zero_displacement_skip() {
    let (session, [idr, p, _]) = stream(WEIGHTED);
    let mut primary = analyzer_decode::playback().video();
    let reference = ready(primary.decode_frame(&session, idr));
    let image = ready(primary.decode_frame(&session, p));
    let trace = analyzer_decode::playback()
        .video()
        .trace_prediction(&session, p, &image, (32, 32), || false)
        .unwrap();
    let block = trace.reconstruction.planes[0].as_ref().unwrap();
    assert_eq!(block.source, ResidualSource::Skip);
    assert_eq!(
        block.predictor[0],
        u16::from(reference.planes.as_u8().unwrap()[0][32 * 64 + 32]) + 20
    );
    assert_eq!(block.pre_filter, block.predictor);
    assert_eq!(block.residual, [0; 256]);
    let unit = trace.unit;
    assert!(matches!(
        unit.decision,
        Decision::NeighborPrediction {
            kind: MotionMethod::Skip { forced_zero: true },
            ..
        }
    ));
    let Weighting::Explicit([Some([y, cb, cr]), None]) = unit.weighting else {
        panic!("explicit L0")
    };
    assert_eq!(
        y,
        Weight {
            weight: 1,
            offset: 20,
            log2_denom: 0
        }
    );
    assert_eq!((cb.offset, cr.offset), (0, 0));
    let index = 32 * 64 + 32;
    assert_eq!(
        image.planes.as_u8().unwrap()[0][index],
        reference.planes.as_u8().unwrap()[0][index] + 20
    );
}

#[test]
fn trace_keeps_coded_differences_distinct_from_skip_with_identical_motion() {
    let (session, [idr, p, multi]) = stream(CAVLC);
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
    let image = ready(primary.decode_frame(&session, idr));
    let intra = replay
        .trace_prediction(&session, idr, &image, (31, 30), || false)
        .unwrap();
    assert!(matches!(intra.unit.decision, Decision::Intra { .. }));
    let image = ready(primary.decode_frame(&session, p));
    let first = replay
        .trace_prediction(&session, p, &image, (0, 0), || false)
        .unwrap();
    let skip = replay
        .trace_prediction(&session, p, &image, (32, 32), || false)
        .unwrap();
    assert_eq!(first.unit.motion, skip.unit.motion);
    let [y, cb, cr] = first.reconstruction.planes.map(Result::unwrap);
    assert_eq!(y.source, ResidualSource::Uncoded);
    assert_eq!((y.rect.width, cb.rect.width, cr.rect.width), (16, 8, 8));
    assert_eq!(
        skip.reconstruction.planes[0].as_ref().unwrap().source,
        ResidualSource::Skip
    );
    let Decision::NeighborPrediction {
        kind: MotionMethod::Inter,
        lists: [Some(a), None],
    } = first.unit.decision
    else {
        panic!("expected a coded partition")
    };
    assert_eq!(a.difference, Some([-16, -8]));
    assert_eq!(a.predictor, [0, 0]);
    assert_eq!(a.rule, PredictorRule::NoNeighbors);
    assert_eq!(a.neighbors, [None; 3]);
    let Decision::NeighborPrediction {
        kind: MotionMethod::Skip { forced_zero: false },
        lists: [Some(b), None],
    } = skip.unit.decision
    else {
        panic!("expected a skipped partition")
    };
    assert_eq!(b.difference, None);
    assert_eq!(b.predictor, [-16, -8]);
    assert_eq!(b.neighbors[0].unwrap().position, (28, 32));
    let image = ready(primary.decode_frame(&session, multi));
    let trace = replay
        .trace_prediction(&session, multi, &image, (32, 32), || false)
        .unwrap();
    assert_eq!(
        trace.slice,
        session.picture_references(multi).unwrap().slices[1].sub_unit_id
    );
    assert!(matches!(trace.unit.decision, Decision::Intra { .. }));
}

#[test]
fn trace_cabac_b_skip_records_spatial_direct_and_only_observed_collocated_inputs() {
    let (session, [idr, p, b]) = stream(CABAC);
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
    for frame in [idr, p, b] {
        let image = ready(primary.decode_frame(&session, frame));
        let trace = replay
            .trace_prediction(&session, frame, &image, (61, 45), || false)
            .unwrap();
        assert_eq!(trace.unit.rect.width, if frame == b { 8 } else { 16 });
        if frame == b {
            assert_eq!(
                trace.visible_partition(),
                BlockRect {
                    x: 56,
                    y: 40,
                    width: 6,
                    height: 6
                }
            );
            assert_eq!(trace.block.mode, Prediction::Skip);
            assert_eq!(trace.unit.partition, "B Skip · 8×8 inference");
            assert!(trace.unit.motion.iter().all(Option::is_some));
            assert!(matches!(
                trace.unit.decision,
                Decision::NeighborPrediction {
                    kind: MotionMethod::SpatialDirect {
                        zero_fallback: false,
                        ..
                    },
                    ..
                }
            ));
            assert_eq!(trace.unit.collocated.len(), 1);
            let col = trace.unit.collocated[0];
            assert_eq!((col.list, col.index), (1, 0));
            assert_eq!(col.motion, None);
            let top = replay
                .trace_prediction(&session, frame, &image, (0, 0), || false)
                .unwrap();
            assert!(top.unit.collocated.is_empty());
            let Decision::NeighborPrediction { lists, .. } = &top.unit.decision else {
                unreachable!()
            };
            for list in lists {
                let p = list.as_ref().unwrap();
                assert_eq!(p.rule, PredictorRule::DirectZero);
                assert_eq!(p.neighbors, [None; 3]);
            }
            assert!(matches!(
                top.unit.decision,
                Decision::NeighborPrediction {
                    kind: MotionMethod::SpatialDirect {
                        zero_fallback: true,
                        ..
                    },
                    ..
                }
            ));
        } else {
            assert!(matches!(trace.unit.decision, Decision::Intra { .. }));
        }
    }
}

#[test]
fn cabac_intra_samples_preserve_luma_and_chroma_granularity() {
    // Two libx264 IDRs from the same I420 ramp. Y=32+8*x, Cb=72+8*x, Cr=160.
    // 16×16, 25 fps, medium, QP 24, cabac=1:ref=1:bframes=0:keyint=1:no-deblock=1:ipratio=1.
    // Partitions i4x4 / i8x8 with 8x8dct=0 / 1 respectively. SEI removed.
    const I4: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x4d, 0x40, 0x0a, 0xdd, 0xe8, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0c, 0x83, 0xc4, 0x89, 0xe0, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x0b,
        0x2c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0xaf, 0xdf, 0xe8, 0x40, 0xb1, 0x03,
        0x98, 0x11, 0x82, 0x47, 0xd8, 0x3e, 0x75, 0x40, 0x93, 0x98, 0x58, 0x63, 0x4d, 0x6e, 0xcb,
        0xb7, 0x3c, 0x72, 0xb6, 0x41, 0x7a, 0x16, 0x29, 0xa1,
    ];
    const I8: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x10, 0x0a, 0xac, 0xbb, 0xd0, 0x80, 0x00, 0x00, 0x03,
        0x00, 0x80, 0x00, 0x00, 0x19, 0x02, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x0b, 0x2c, 0x8b,
        0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0xaf, 0x82, 0x20, 0x3f, 0xfe, 0xbf, 0xe1, 0xe0,
        0x49, 0x4e, 0x04, 0xc2, 0x11, 0xfa, 0x93, 0x6a, 0x3b, 0xc9, 0x24, 0x7d, 0xac, 0x9f, 0xd1,
        0xdd, 0xfb, 0x7c, 0xc1, 0x9d, 0x4a, 0x81,
    ];
    for (bytes, large) in [(I4, false), (I8, true)] {
        let source = ByteSource::from_bytes("ramp.h264", Bytes::from_static(bytes));
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let id = session.frames.last().unwrap().id;
        let frame = ready(
            analyzer_decode::playback()
                .video()
                .decode_frame(&session, id),
        );
        assert_eq!(frame.block_error, None);
        // FFmpeg reconstruction of the first luma and chroma rows.
        let expected_y = if large {
            [
                34, 40, 50, 55, 66, 71, 81, 87, 98, 104, 114, 119, 130, 135, 145, 151,
            ]
        } else {
            [
                33, 38, 48, 53, 66, 71, 80, 85, 98, 103, 112, 117, 130, 135, 144, 149,
            ]
        };
        assert_eq!(frame.planes.as_u8().unwrap()[0][..16], expected_y);
        assert_eq!(
            frame.planes.as_u8().unwrap()[1][..8],
            [74, 79, 89, 94, 106, 111, 121, 126]
        );
        assert_eq!(frame.planes.as_u8().unwrap()[2], [160; 64]);
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, &frame, (1, 1), || false)
            .unwrap();
        let [y, cb, cr] = trace.reconstruction.planes.map(Result::unwrap);
        let ResidualSource::Coded(t) = y.source else {
            panic!("missing luma")
        };
        assert_eq!(t.kind, TransformKind::Integer("AVC"));
        assert_eq!(t.scan, Scan::Zigzag);
        assert_eq!(t.qp, Some(24));
        assert_eq!(t.levels[..2], if large { [-54, -14] } else { [-34, -3] });
        assert_eq!(
            t.dequantized.unwrap()[..2],
            if large { [-4320, -1064] } else { [-5440, -624] }
        );
        assert_eq!(y.predictor, vec![128; if large { 64 } else { 16 }]);
        assert_eq!(y.pre_filter[..4], expected_y.map(u16::from)[..4]);
        let ResidualSource::Coded(t) = cb.source else {
            panic!("missing chroma")
        };
        assert_eq!(t.qp, Some(22));
        assert_eq!(t.scan_to_raster.len(), 15);
        assert_eq!(t.scan_to_raster[0], 1);
        assert_eq!(t.levels[1], -4);
        let dc = cb.dc.unwrap();
        assert_eq!(dc.levels, [-28, -16, 0, 0]);
        assert_eq!(dc.hadamard, [-44, -12, -44, -12]);
        assert_eq!(dc.dequantized, [-2816, -768, -2816, -768]);
        assert_eq!(t.dequantized.unwrap()[..2], [-2816, -640]);
        assert_eq!(cb.pre_filter[..4], [74, 79, 89, 94]);
        assert_eq!(cr.dc.unwrap().levels, [32, 0, 0, 0]);
        assert_eq!(cr.pre_filter, [160; 16]);
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, &frame, (15, 15), || false)
            .unwrap();
        let [y, cb, cr] = trace.reconstruction.planes.map(Result::unwrap);
        assert_eq!(y.source, ResidualSource::Uncoded);
        assert_eq!(y.rect.width, if large { 8 } else { 4 });
        assert_eq!(cb.dc.unwrap().selected, 3);
        assert_eq!(cr.dc.unwrap().selected, 3);
        assert_eq!(cb.pre_filter[..4], [106, 111, 121, 126]);
        let map = frame.blocks.unwrap();
        for y in (0..16).step_by(4) {
            for x in (0..16).step_by(4) {
                let block = map.at(x, y).unwrap();
                let BlockEvidence {
                    transform_size: Some(size),
                    sample: Some(sample),
                    ..
                } = block.evidence
                else {
                    panic!("{:?}", block.evidence);
                };
                assert_eq!(
                    block.cell,
                    BlockRect {
                        x,
                        y,
                        width: 4,
                        height: 4
                    }
                );
                assert_eq!(size, if large { 8 } else { 4 });
                // x264 reports DC on the first row of prediction blocks,
                // vertical below it. Only the final 8×8 is uncoded in I8.
                let first_row = y < if large { 8 } else { 4 };
                assert_eq!(sample.intra_mode, Some(if first_row { 2 } else { 0 }));
                let luma = if large {
                    ComponentResidual::Coded8x8 {
                        coded: x < 8 || y < 8,
                    }
                } else {
                    ComponentResidual::Nonzero4x4 {
                        nonzero: if first_row { 2 } else { 0 },
                    }
                };
                assert_eq!(sample.luma, Some(luma));
                assert_eq!(sample.chroma.unwrap().intra_mode, Some(0));
                assert_eq!(sample.chroma.unwrap().qp, [22, 22]);
                assert_eq!(
                    sample.chroma.unwrap().residual,
                    [1, 0].map(|ac_nonzero| ComponentResidual::GroupedDc {
                        ac_nonzero,
                        dc_coded: true
                    })
                );
            }
        }
    }
}

#[test]
fn separate_luma_dc_uses_the_raster_position_of_the_selected_block() {
    for bytes in [CABAC, CAVLC] {
        let (session, [id, ..]) = stream(bytes);
        let frame = ready(
            analyzer_decode::playback()
                .video()
                .decode_frame(&session, id),
        );
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, &frame, (8, 0), || false)
            .unwrap();
        let y = trace.reconstruction.planes[0].as_ref().unwrap();
        let dc = y.dc.as_ref().unwrap();
        assert_eq!(dc.selected, 2);
        assert_eq!(dc.levels.len(), 16);
        let ResidualSource::Coded(t) = &y.source else {
            panic!("missing I16 DC")
        };
        assert_eq!(t.dequantized.as_ref().unwrap()[0], dc.dequantized[2]);
        assert!(!t.scan_to_raster.contains(&0));
        if bytes == CABAC {
            assert_eq!(dc.levels[0], -256);
            assert_eq!(dc.hadamard, [-256; 16]);
            assert_eq!(dc.dequantized, [-7168; 16]);
            assert_eq!(y.residual, [-112; 16]);
            assert_eq!(y.pre_filter, [16; 16]);
        }
    }
}

#[test]
fn cavlc_interleaves_four_lists_and_pcm_bypasses_prediction_entirely() {
    // Same ramp as I8, libx264 cabac=0:partitions=i8x8:8x8dct=1.
    const CAVLC_8X8: &[u8] = &[
        0x0, 0x0, 0x0, 0x1, 0x67, 0x64, 0x10, 0xa, 0xac, 0xbb, 0xd0, 0x80, 0x0, 0x0, 0x3, 0x0,
        0x80, 0x0, 0x0, 0x19, 0x2, 0x0, 0x0, 0x0, 0x1, 0x68, 0xce, 0xb, 0x2c, 0x8b, 0x0, 0x0, 0x1,
        0x65, 0x88, 0x84, 0xaf, 0xf, 0x12, 0x0, 0x2, 0x9, 0x69, 0xb, 0x0, 0x3, 0x7a, 0xe2, 0x40,
        0x0, 0x40, 0x69, 0x21, 0x60, 0x0, 0x6e, 0xdd, 0xdf, 0xbe, 0x20, 0x0, 0x1f, 0x0, 0x7, 0x8e,
        0x0, 0x2, 0x3, 0xd1, 0x41, 0x8a, 0xc, 0x50, 0x62, 0x83, 0xf8,
    ];
    let trace = |bytes: Bytes| {
        let source = ByteSource::from_bytes("one.h264", bytes);
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let id = session.frames.last().unwrap().id;
        let frame = ready(
            analyzer_decode::playback()
                .video()
                .decode_frame(&session, id),
        );
        analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, &frame, (0, 0), || false)
            .unwrap()
    };
    let ramp = trace(Bytes::from_static(CAVLC_8X8));
    let block = ramp.reconstruction.planes[0].as_ref().unwrap();
    let ResidualSource::Coded(t) = &block.source else {
        panic!("missing 8×8")
    };
    assert_eq!(t.scan, Scan::Interleaved);
    assert_eq!(t.scan_to_raster[16], 1);
    assert_eq!(t.levels[1], -14);
    assert_eq!(block.pre_filter[..4], [34, 41, 48, 57]);

    // Reuse the SPS, PPS and 28-bit IDR header, followed by ue(25), byte
    // alignment, Y/Cb/Cr PCM samples and rbsp_trailing_bits.
    let mut pcm = BytesMut::from(&CAVLC_8X8[..36]);
    pcm.extend_from_slice(&[0xa0, 0xd0]);
    pcm.put_bytes(37, 256);
    pcm.put_bytes(91, 64);
    pcm.put_bytes(179, 64);
    pcm.put_u8(0x80);
    for (plane, value) in trace(pcm.freeze())
        .reconstruction
        .planes
        .into_iter()
        .zip([37, 91, 179])
    {
        let block = plane.unwrap();
        assert_eq!(block.source, ResidualSource::Pcm);
        assert!(block.pre_filter.iter().all(|&v| v == value));
        assert!(block.predictor.is_empty() && block.residual.is_empty());
    }
}

fn delayed_stream(filler: usize) -> (AnalysisSession, Vec<FrameId>) {
    // libx264 32x32 I420 at 25 fps, threads=1:scenecut=0:keyint=32:ref=3:weightp=0:
    // bframes=3:b-adapt=0:b-pyramid=normal:qp=24, no SEI. FFmpeg decodes Y=16+10*t
    // in display order and neutral U/V. No container timestamps identify these pictures.
    const GOP: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x49, 0x68, 0x40, 0x00, 0x00,
        0x03, 0x00, 0x40, 0x00, 0x00, 0x0c, 0x83, 0xc4, 0x89, 0x65, 0x80, 0x00, 0x00, 0x00, 0x01,
        0x68, 0xeb, 0xa2, 0xcb, 0x22, 0xc0, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0xff, 0xfe,
        0xe5, 0x45, 0xe6, 0x59, 0x1d, 0x68, 0x20, 0x90, 0x0d, 0xd8, 0xf1, 0x00, 0x00, 0x00, 0x01,
        0x41, 0x9a, 0x24, 0x67, 0xff, 0xfe, 0x53, 0x09, 0x54, 0x9f, 0xff, 0xc7, 0x7f, 0xfc, 0xfd,
        0x9e, 0xf1, 0xa7, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9e, 0x42, 0x78, 0xaf, 0x9d, 0x81, 0x00,
        0x00, 0x00, 0x01, 0x01, 0x9e, 0x61, 0x74, 0x49, 0xff, 0xa2, 0x80, 0x00, 0x00, 0x00, 0x01,
        0x01, 0x9e, 0x63, 0x6a, 0x49, 0xff, 0xa2, 0x81, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x68,
        0x34, 0xb4, 0x47, 0xff, 0xfc, 0x7e, 0x67, 0x81, 0xe5, 0xd1, 0x9c, 0xb3, 0x11, 0x97, 0xb1,
        0x00, 0x00, 0x00, 0x01, 0x41, 0x9e, 0x86, 0x45, 0x11, 0x2d, 0x7f, 0x9d, 0x81, 0x00, 0x00,
        0x00, 0x01, 0x01, 0x9e, 0xa5, 0x74, 0x49, 0xff, 0xa2, 0x81, 0x00, 0x00, 0x00, 0x01, 0x01,
        0x9e, 0xa7, 0x6a, 0x49, 0xff, 0xa2, 0x80, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0xac, 0x34,
        0xb6, 0x47, 0xff, 0xfc, 0x7e, 0x67, 0x83, 0xaa, 0xe5, 0x98, 0x8c, 0xbd, 0x80, 0x00, 0x00,
        0x00, 0x01, 0x41, 0x9e, 0xca, 0x45, 0x15, 0x2d, 0x7f, 0x9d, 0x81, 0x00, 0x00, 0x00, 0x01,
        0x01, 0x9e, 0xe9, 0x74, 0x49, 0xff, 0xa2, 0x80, 0x00, 0x00, 0x00, 0x01, 0x01, 0x9e, 0xeb,
        0x6a, 0x49, 0xff, 0xa2, 0x80, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0xf0, 0x34, 0xb6, 0x47,
        0xff, 0xfe, 0xff, 0x68, 0xef, 0xff, 0xff, 0x3d, 0x0d, 0xc3, 0x8d, 0x97, 0xd4, 0xd9, 0x00,
        0x00, 0x00, 0x01, 0x41, 0x9f, 0x0e, 0x45, 0x15, 0x2d, 0x7f, 0x9d, 0x81, 0x00, 0x00, 0x00,
        0x01, 0x01, 0x9f, 0x2d, 0x74, 0x49, 0xff, 0xa2, 0x81, 0x00, 0x00, 0x00, 0x01, 0x01, 0x9f,
        0x2f, 0x6a, 0x49, 0xff, 0xa2, 0x80, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9b, 0x34, 0x34, 0xb6,
        0x47, 0xff, 0xfe, 0xff, 0x68, 0xef, 0xff, 0xff, 0x3e, 0xc3, 0x70, 0xe3, 0x65, 0xf5, 0x36,
        0x00, 0x00, 0x00, 0x01, 0x41, 0x9f, 0x52, 0x45, 0x15, 0x2d, 0x7f, 0x9d, 0x81, 0x00, 0x00,
        0x00, 0x01, 0x01, 0x9f, 0x71, 0x74, 0x49, 0xff, 0xa2, 0x80, 0x00, 0x00, 0x00, 0x01, 0x01,
        0x9f, 0x73, 0x6a, 0x49, 0xff, 0xa2, 0x80,
    ];
    // The final AUD starts the P picture. The preceding AUDs are separate
    // track records that count towards the reference replay limit.
    let data = if filler == 0 {
        Bytes::from_static(GOP)
    } else {
        let p = GOP
            .windows(5)
            .position(|w| w == [0, 0, 0, 1, 0x41])
            .unwrap();
        let mut bytes = GOP[..p].to_vec();
        for _ in 0..=filler {
            bytes.extend_from_slice(&[0, 0, 0, 1, 9, 0xf0]);
        }
        bytes.extend_from_slice(&GOP[p..]);
        bytes.into()
    };
    let session = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("pyramid.h264", data),
        analyzer_inputs::formats::AVC_ANNEX_B,
    )
    .unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    (session, ids)
}

#[test]
fn unreadable_avc_reference_preserves_its_cause_and_the_seek_target() {
    let (mut session, [idr, p, b]) = stream(CABAC);
    let slice = session.picture_references(p).unwrap().slices[0].sub_unit_id;
    let end = session.sub_unit(slice).unwrap().byte_range.end;
    session.sub_units[slice.0 as usize].byte_range.end = session.source.len() + 1;
    let mut decoder = analyzer_decode::playback().video();
    let (state, blocked) = decoder.decode_for_scan(&session, b, || false);
    let DecodeState::Undecodable {
        missing_prereq: error,
        nearest_keyframe,
    } = state
    else {
        panic!("a failed reference read must stop this seek");
    };
    assert_eq!(nearest_keyframe, Some(idr));
    assert_eq!(blocked, Some(p));
    assert_eq!(error.frame_id(), p);
    assert_eq!(error.stage(), "picture.decode");
    assert!(matches!(
        find_source::<analyzer_core::AnalyzerError>(&error),
        Some(analyzer_core::AnalyzerError::InvalidRange(_))
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "analyzer.invalid_range");
    assert_eq!(report.frames()[0].operation(), "decode.video");
    assert!(!format!("{error} {error:?} {report}").contains("out of bounds"));

    session.sub_units[slice.0 as usize].byte_range.end = end;
    assert_eq!(
        ready(decoder.decode_frame(&session, b)),
        ready(
            analyzer_decode::playback()
                .video()
                .decode_frame(&session, b)
        )
    );
}

#[test]
fn cancelled_delayed_tail_discards_the_decoder_and_allows_a_retry() {
    let (session, ids) = delayed_stream(0);
    let mut decoder = analyzer_decode::playback().video();
    let last = *ids.last().unwrap();
    // Interrupt replay of a reordered sequence with pending output identities.
    let mut polls = 0;
    let result = decoder.decode_thumbnail(&session, last, || {
        polls += 1;
        polls > ids.len()
    });
    assert!(
        matches!(result, DecodeState::Undecodable { missing_prereq, .. } if missing_prereq.to_string().contains("cancelled"))
    );
    assert_eq!(
        ready(decoder.decode_thumbnail(&session, last, || false)),
        ready(
            analyzer_decode::playback()
                .video()
                .decode_thumbnail(&session, last, || false)
        )
    );
}

#[test]
fn reference_replay_counts_non_picture_records_and_delayed_output() {
    let (session, ids) = delayed_stream(510);
    let mut decoder = analyzer_decode::playback().video();
    assert_eq!(ids[1].0 - ids[0].0, 511);
    let expected = ready(decoder.decode_frame(&session, ids[1]));
    let mut polls = 0;
    let (bounded, blocked) = decoder.decode_for_scan(&session, ids[1], || {
        polls += 1;
        false
    });
    assert_eq!(ready(bounded), expected);
    // An invalid record after the budget cannot cause a speculative retry.
    let mut damaged = session.clone();
    let tail = damaged.frame(ids[2]).unwrap().sub_units[0];
    damaged.sub_units[tail.0 as usize].byte_range = usize::MAX..usize::MAX;
    let mut retry_polls = 0;
    let (again, _) = analyzer_decode::playback()
        .video()
        .decode_for_scan(&damaged, ids[1], || {
            retry_polls += 1;
            false
        });
    assert_eq!(ready(again), expected);
    assert_eq!(polls, retry_polls);
    assert_eq!(blocked, None);
    let (over, blocked) = decoder.decode_for_scan(&session, ids[2], || false);
    assert!(
        matches!(over, DecodeState::Undecodable { missing_prereq, .. } if missing_prereq.to_string().contains("limit"))
    );
    assert_eq!(blocked, None);
    // Unbudgeted previews and thumbnails may still step farther.
    assert_eq!(
        ready(decoder.decode_frame(&session, ids[2]))
            .planes
            .as_u8()
            .unwrap()[0][0],
        36
    );
}

#[test]
fn delayed_output_keeps_the_input_identity_across_a_long_gop() {
    let (session, ids) = delayed_stream(0);
    let order = [
        0, 4, 2, 1, 3, 8, 6, 5, 7, 12, 10, 9, 11, 16, 14, 13, 15, 20, 18, 17, 19,
    ];
    assert_eq!(ids.len(), order.len());
    for thumbnails in [false, true] {
        let mut decoder = analyzer_decode::playback().video();
        for i in [20, 15, 5].into_iter().chain(0..ids.len()) {
            let image = ready(if thumbnails {
                decoder.decode_thumbnail(&session, ids[i], || false)
            } else {
                decoder.decode_frame(&session, ids[i])
            });
            assert_eq!((image.width(), image.height()), (32, 32));
            assert!(
                image.planes.as_u8().unwrap()[0]
                    .iter()
                    .all(|&y| y == 16 + order[i] * 10),
                "wrong image at {i}, luma {}",
                image.planes.as_u8().unwrap()[0][0]
            );
            assert!(
                image.planes.as_u8().unwrap()[1]
                    .iter()
                    .chain(&image.planes.as_u8().unwrap()[2])
                    .all(|&v| v == 128)
            );
        }
    }
}

#[test]
fn cabac_b_skip_uses_both_references_and_clips_the_last_macroblock() {
    let (session, [idr, p, b]) = stream(CABAC);
    let mut decoder = analyzer_decode::playback().video();
    // Seek directly to B, then replay in decode order. FFmpeg's trace_headers
    // and -debug qp+mb_type agree on the POC, SliceQPY and all twelve MBs.
    for (id, poc, y, qp) in [
        (b, 2, 96, 26),
        (idr, 0, 16, 21),
        (p, 4, 176, 24),
        (b, 2, 96, 26),
    ] {
        let frame = ready(decoder.decode_frame(&session, id));
        assert_eq!((frame.width(), frame.height()), (62, 46));
        assert_eq!(frame.planes.as_u8().unwrap()[0], vec![y; 62 * 46]);
        assert_eq!(frame.block_error, None);
        let blocks = frame.blocks.unwrap();
        let picture = session.picture_references(id).unwrap();
        assert_eq!(picture.poc, poc);
        let corner = blocks.at(61, 45).unwrap();
        assert_eq!(corner.address, 11);
        assert_eq!((corner.grid_size, corner.unit_size), (16, 16));
        assert_eq!(
            corner.grid,
            BlockRect {
                x: 48,
                y: 32,
                width: 14,
                height: 14
            }
        );
        assert_eq!(corner.unit, corner.grid);
        assert_eq!(
            corner.cell,
            BlockRect {
                x: 60,
                y: 44,
                width: 2,
                height: 2
            }
        );
        assert!(blocks.at(62, 0).is_none());
        assert!(blocks.at(0, 46).is_none());

        for row in 0..3 {
            for col in 0..4 {
                let block = blocks.at(col * 16, row * 16).unwrap();
                assert_eq!(block.address, row * 4 + col);
                assert_eq!(block.slice_index, 0);
                assert_eq!((block.qp_y, block.slice_qp_y), (qp, qp));
                assert_eq!(block.evidence.entropy, Some("CABAC"));
                assert_eq!(block.evidence.pattern.map(|p| p.raw), Some(0));
                assert_eq!(block.evidence.transform_size, None);
                let sample = block.evidence.sample;
                if id == b {
                    assert_eq!(sample, None);
                    // FFmpeg +export_mvs reports both a past and a future vector
                    // for each of these MBs, even though neither moves.
                    let still = MotionVector {
                        field: None,
                        dx: 0,
                        dy: 0,
                        ref_idx: 0,
                    };
                    assert_eq!(block.mode, Prediction::Skip);
                    assert_eq!(block.motion, [Some(still); 2]);
                    let slice = &picture.slices[block.slice_index];
                    assert_eq!(slice.slice_type, SliceKind::B);
                    assert_eq!(slice.lists[0][0], Some(idr));
                    assert_eq!(slice.lists[1][0], Some(p));
                } else {
                    // x264 codes the P picture entirely as I16x16.
                    let sample = sample.unwrap();
                    assert_eq!(sample.intra_mode, None);
                    assert_eq!(sample.chroma.unwrap().qp, [qp - 2; 2]);
                    assert_eq!(
                        sample.chroma.unwrap().residual,
                        [ComponentResidual::GroupedDc {
                            ac_nonzero: 0,
                            dc_coded: false
                        }; 2]
                    );
                    assert_eq!(
                        sample.luma,
                        Some(ComponentResidual::GroupedDc {
                            ac_nonzero: 0,
                            dc_coded: row == 0 && col == 0,
                        })
                    );
                    assert_eq!(block.mode, Prediction::Intra);
                    assert_eq!(block.motion, [None; 2]);
                }
            }
        }
    }
}

#[test]
fn cavlc_skip_and_coded_inter_macroblocks_retain_the_same_displacement() {
    let (session, [idr, p, _]) = stream(CAVLC);
    let mut decoder = analyzer_decode::playback().video();
    let first = ready(decoder.decode_frame(&session, idr));
    let frame = ready(decoder.decode_frame(&session, p));
    assert_eq!(frame.block_error, None);
    let blocks = frame.blocks.as_ref().unwrap();
    let picture = session.picture_references(p).unwrap();
    // FFmpeg +export_mvs reports one L0 vector (-16,-8) at scale 4 for
    // every MB. Only the top row and left column explicitly code it.
    for y in (0..64).step_by(4) {
        for x in (0..64).step_by(4) {
            let block = blocks.at(x, y).unwrap();
            assert_eq!((block.qp_y, block.slice_qp_y), (24, 24));
            assert_eq!(block.evidence.entropy, Some("CAVLC"));
            assert_eq!(block.evidence.pattern.map(|p| p.raw), Some(0));
            assert_eq!(block.evidence.transform_size, None);
            let sample = block.evidence.sample;
            if block.mode == Prediction::Skip {
                assert_eq!(sample, None);
            } else {
                let sample = sample.unwrap();
                assert_eq!(sample.intra_mode, None);
                assert_eq!(sample.chroma.unwrap().intra_mode, None);
                assert_eq!(
                    sample.chroma.unwrap().residual,
                    [ComponentResidual::GroupedDc {
                        ac_nonzero: 0,
                        dc_coded: false
                    }; 2]
                );
                assert_eq!(sample.luma, Some(ComponentResidual::Uncoded));
            }
            assert_eq!(
                block.mode,
                if x < 16 || y < 16 {
                    Prediction::Inter
                } else {
                    Prediction::Skip
                }
            );
            let mv = MotionVector {
                field: None,
                dx: -16,
                dy: -8,
                ref_idx: 0,
            };
            assert_eq!(block.motion, [Some(mv), None]);
            assert_eq!(picture.slices[block.slice_index].lists[0][0], Some(idr));
        }
    }
    for y in 2..64 {
        let src = (y - 2) * 64;
        assert_eq!(
            &frame.planes.as_u8().unwrap()[0][y * 64 + 4..(y + 1) * 64],
            &first.planes.as_u8().unwrap()[0][src..src + 60]
        );
    }
}

#[test]
fn multi_slice_idr_preserves_pixels_and_binds_each_point_to_its_slice() {
    let (session, [_, p, multi]) = stream(CAVLC);
    let mut decoder = analyzer_decode::playback().video();
    assert!(ready(decoder.decode_frame(&session, p)).blocks.is_some());
    assert_eq!(session.picture_references(multi).unwrap().slices.len(), 2);
    let frame = ready(decoder.decode_frame(&session, multi));
    assert_eq!((frame.width(), frame.height()), (64, 64));
    assert_eq!(frame.planes.as_u8().unwrap()[0][..32 * 64], [80; 32 * 64]);
    assert_eq!(frame.planes.as_u8().unwrap()[0][32 * 64..], [160; 32 * 64]);
    assert_eq!(frame.planes.as_u8().unwrap()[1], [128; 32 * 32]);
    assert_eq!(frame.planes.as_u8().unwrap()[2], [128; 32 * 32]);
    assert_eq!(frame.block_error, None);
    let map = frame
        .motion_blocks::<analyzer_decode::AvcBlockMap>()
        .unwrap();
    let slices = &session.picture_references(multi).unwrap().slices;
    assert_ne!(slices[0].sub_unit_id, slices[1].sub_unit_id);
    for y in 0..64 {
        for x in 0..64 {
            let block = map.at(x, y).unwrap();
            assert_eq!(block.slice_index, usize::from(y >= 32));
            assert_eq!(block.address, (y / 16) * 4 + x / 16);
            assert_eq!(block.mode, Prediction::Intra);
            assert_eq!(block.motion, [None, None]);
        }
    }
    for point in [(0, 0), (63, 31), (0, 32), (63, 63)] {
        let index = usize::from(point.1 >= 32);
        let trace = decoder
            .trace_prediction(&session, multi, &frame, point, || false)
            .unwrap();
        assert_eq!(trace.slice, slices[index].sub_unit_id);
        assert_eq!(trace.block.slice_index, index);
        let origin = trace.origin.as_ref().unwrap();
        let unit = origin.resolve(&session).unwrap();
        assert_eq!(unit.id, trace.slice);
        let read = analyzer_decode::playback()
            .unit_inspector(&session, unit.id)
            .unwrap();
        let view = read(
            &session,
            unit,
            Some(wire_codec::InspectFocus::Byte(
                (origin.bits.start / 8) as usize,
            )),
            &mut || false,
        )
        .unwrap();
        let node = view
            .tree
            .find_by_path(&format!("body.symbols.macroblock[{}]", trace.block.address))
            .unwrap();
        assert_eq!(
            origin.bits,
            node.span.start.to_wire_bits()..node.span.end.to_wire_bits()
        );
        assert_eq!(
            view.raw_bytes.as_ref(),
            &session.source.as_slice()[unit.byte_range.clone()]
        );
        assert_eq!(
            trace.reconstruction.planes[0].as_ref().unwrap().pre_filter,
            [if index == 0 { 80 } else { 160 }; 16]
        );
        let filters = trace.filters.unwrap();
        for (c, value) in [if index == 0 { 80 } else { 160 }, 128, 128]
            .into_iter()
            .enumerate()
        {
            let region = &filters.planes[c];
            let sample = analyzer_playback::PlaneLayout::Yuv420
                .point(Component::ALL[c], point)
                .unwrap();
            assert_eq!(region.output()[region.index_at(sample).unwrap()], value);
            assert_eq!(trace.inputs.planes[c].issue, None);
        }
    }

    let (scanned, blocked) = decoder.decode_for_scan(&session, multi, || false);
    assert_eq!(blocked, None);
    assert_eq!(ready(scanned), frame);
    assert_eq!(session.next_clean_keyframe(p), Some(multi));
    assert!(ready(decoder.decode_frame(&session, p)).blocks.is_some());
}

#[test]
fn thumbnail_selection_follows_the_active_avc_format() {
    // libx264 High 10, a 32×32 red IDR with no informational SEI.
    // All three sequences reuse parameter set IDs on one track.
    const HIGH_10: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x6e, 0x10, 0x0a, 0xa6, 0xcb, 0x92, 0xd8, 0x08, 0x80, 0x00,
        0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x19, 0x02, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x0f,
        0x2c, 0x8b, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x05, 0xbf, 0xfe, 0xee, 0x54, 0xfe, 0x05,
        0x36, 0xbb, 0x49, 0x5d, 0x31, 0x7b, 0x06, 0x17, 0x12, 0x43, 0xb7, 0x5e, 0x39, 0x34, 0x68,
        0xff, 0xe1,
    ];
    let session = analyzer_inputs::Inputs::from_bytes(
        "switch.h264",
        [CABAC, HIGH_10, CABAC].concat().into(),
        None,
    )
    .unwrap();
    let keys: Vec<_> = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .collect();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|f| f.track_id == keys[0].track_id));
    let playback = analyzer_decode::playback();
    let mut decoder = playback.video();
    let middle = keys[1].id;
    assert!(decoder.supports_thumbnail(&session, middle));
    let full = ready(decoder.decode_frame(&session, middle));
    assert_eq!(full.source_bit_depth(), 10);
    assert_eq!((full.width(), full.height()), (32, 32));
    assert!(full.blocks.is_some());
    let slice = session.picture_references(middle).unwrap().slices[0].sub_unit_id;
    let unit = session.sub_unit(slice).unwrap();
    let inspect = playback.unit_inspector(&session, slice).unwrap();
    let view = inspect(&session, unit, None, &mut || false).unwrap();
    assert!(
        view.tree
            .find_by_path("slice_header.first_mb_in_slice")
            .is_some()
    );
    assert_eq!(
        view.raw_bytes.as_ref(),
        session.source.slice(unit.byte_range.clone()).unwrap()
    );
    for key in [keys[2], keys[0]] {
        assert!(decoder.supports_thumbnail(&session, key.id));
        assert!(matches!(
            decoder.decode_thumbnail(&session, key.id, || false),
            DecodeState::Ready(_)
        ));
    }
    let thumb = ready(decoder.decode_thumbnail(&session, middle, || false));
    assert_eq!(thumb.source_bit_depth(), 10);
    assert_eq!(thumb.planes, full.planes);
    assert!(thumb.blocks.is_none());
}

#[test]
fn high10_analysis_replays_native_values_across_seeks_and_subsampled_edges() {
    for (bytes, components, y) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/high10-cabac.264").as_slice(),
            3,
            296,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/high10-mono.264").as_slice(),
            1,
            270,
        ),
    ] {
        let source = ByteSource::from_bytes("high10.h264", Bytes::from_static(bytes));
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(ids.len(), 6);
        let mut decoder = analyzer_decode::playback().video();
        for i in [2, 0, 5, 1] {
            let id = ids[i];
            let frame = ready(decoder.decode_frame(&session, id));
            assert_eq!(frame.source_bit_depth(), 10);
            assert_eq!((frame.width(), frame.height()), (50, 34));
            let trace = decoder
                .trace_prediction(&session, id, &frame, (0, 0), || false)
                .unwrap();
            let filtered = trace.filters.unwrap();
            assert_eq!(trace.reconstruction.bit_depth, 10);
            for c in 0..components {
                assert_eq!(trace.inputs.planes[c].issue, None);
                let area = &filtered.planes[c];
                let v = area.output()[area.index_at((0, 0)).unwrap()];
                assert_eq!(frame.component_at(Component::ALL[c], 0, 0), Some(v));
                let block = trace.reconstruction.planes[c].as_ref().unwrap();
                if i == 0 {
                    assert_eq!(block.predictor[0], 512);
                    if c == 0 {
                        assert_eq!(v, y);
                    }
                }
            }
            if i == 0 {
                let mb = frame.blocks.as_ref().unwrap().at(0, 0).unwrap();
                assert_eq!((mb.qp_y, mb.slice_qp_y), (-12, -12));
                if components == 3 {
                    assert_eq!(mb.evidence.sample.unwrap().chroma.unwrap().qp, [-12; 2]);
                }
            }
            let edge = decoder
                .trace_prediction(&session, id, &frame, (49, 33), || false)
                .unwrap();
            assert!(edge.filters.is_ok());
        }
    }
}

#[test]
fn high422_chroma_traces_reach_the_last_row_after_seeks() {
    for (bytes, depth, pcm) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/422-cabac.264").as_slice(),
            8,
            false,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/422-cavlc.264").as_slice(),
            10,
            false,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/422-ten.264").as_slice(),
            10,
            false,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/422-lossless.264").as_slice(),
            10,
            true,
        ),
    ] {
        let source = ByteSource::from_bytes("422.h264", Bytes::from_static(bytes));
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(ids.len(), 6);
        let mut decoder = analyzer_decode::playback().video();
        for i in [2, 0, 5, 1, 4, 3] {
            let id = ids[i];
            let frame = ready(decoder.decode_frame(&session, id));
            assert_eq!(frame.layout(), analyzer_playback::PlaneLayout::Yuv422);
            assert_eq!(
                (frame.width(), frame.height(), frame.source_bit_depth()),
                (50, 35, depth)
            );
            for (x, y) in [(9, 13), (49, 34)] {
                let trace = decoder
                    .trace_prediction(&session, id, &frame, (x, y), || false)
                    .unwrap();
                let filtered = trace.filters.unwrap();
                for c in 1..=2 {
                    assert_eq!(trace.inputs.planes[c].issue, None);
                    let area = &filtered.planes[c];
                    let v = area.output()[area.index_at((x >> 1, y)).unwrap()];
                    assert_eq!(frame.component_at(Component::ALL[c], x, y), Some(v));
                    let block = trace.reconstruction.planes[c].as_ref().unwrap();
                    if i == 0 && x == 9 {
                        if pcm {
                            assert_eq!((block.rect.width, block.rect.height), (8, 16));
                            assert!(block.dc.is_none());
                        } else {
                            let dc = block.dc.as_ref().unwrap();
                            assert_eq!((dc.columns, dc.selected), (2, 7));
                            assert_eq!(dc.scan_to_raster, [0, 2, 1, 4, 6, 3, 5, 7]);
                            assert_eq!((dc.hadamard.len(), dc.dequantized.len()), (8, 8));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn high_depth_analysis_preserves_precision_through_prediction_and_filtering() {
    use analyzer_playback::PlaneLayout;
    for (bytes, depth, layout) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/jm-mono10.264").as_slice(),
            10,
            PlaneLayout::Monochrome,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/jm-420-11.264").as_slice(),
            11,
            PlaneLayout::Yuv420,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/jm-422-12.264").as_slice(),
            12,
            PlaneLayout::Yuv422,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/jm-444-13.264").as_slice(),
            13,
            PlaneLayout::Yuv444,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/jm-444-14.264").as_slice(),
            14,
            PlaneLayout::Yuv444,
        ),
    ] {
        let source = ByteSource::from_bytes("jm.h264", Bytes::from_static(bytes));
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(ids.len(), 4);
        let mut decoder = analyzer_decode::playback().video();
        for index in [3, 1, 0, 2] {
            let id = ids[index];
            assert!(decoder.supports_thumbnail(&session, id));
            let frame = ready(decoder.decode_frame(&session, id));
            assert_eq!((frame.source_bit_depth(), frame.layout()), (depth, layout));
            if index == 0 {
                let mut wrong = frame.clone();
                common::flip_low_bit(&mut wrong, Component::Y);
                let code = |picture: &DecodedVideoFrame| picture.probe_pixel(0, 0).unwrap().luma_y;
                assert_eq!(code(&wrong) ^ code(&frame), 1);
                assert_eq!(code(&wrong) >> (depth - 8), code(&frame) >> (depth - 8));
                assert!(
                    decoder
                        .trace_prediction(&session, id, &wrong, (0, 0), || false)
                        .is_err()
                );
            }
            let point = if index == 0 { (0, 0) } else { (31, 31) };
            let trace = decoder
                .trace_prediction(&session, id, &frame, point, || false)
                .unwrap();
            assert_eq!(trace.reconstruction.bit_depth, depth);
            let filters = trace.filters.unwrap();
            for component in Component::ALL {
                let Some((sx, sy)) = layout.sampling(component) else {
                    assert_eq!(frame.component_at(component, point.0, point.1), None);
                    assert!(trace.reconstruction.planes[component as usize].is_err());
                    continue;
                };
                let c = component as usize;
                assert_eq!(trace.inputs.planes[c].issue, None);
                let block = trace.reconstruction.planes[c].as_ref().unwrap();
                let area = &filters.planes[c];
                let value = area.output()[area.index_at((point.0 >> sx, point.1 >> sy)).unwrap()];
                assert_eq!(frame.component_at(component, point.0, point.1), Some(value));
                if index == 0 {
                    assert_eq!(block.predictor[0], 1 << (depth - 1));
                }
            }
        }
    }
}

#[test]
fn high444_replay_uses_all_three_full_resolution_grids() {
    for (bytes, depth) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/444-cabac.264").as_slice(),
            8,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/444-cavlc.264").as_slice(),
            10,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/444-ten.264").as_slice(),
            10,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/444-lossless.264").as_slice(),
            10,
        ),
    ] {
        let source = ByteSource::from_bytes("444.h264", Bytes::from_static(bytes));
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(ids.len(), 6);
        let mut decoder = analyzer_decode::playback().video();
        let mut inter = false;
        for index in [2, 0, 5, 3, 1, 4] {
            let id = ids[index];
            let frame = ready(decoder.decode_frame(&session, id));
            assert_eq!(frame.layout(), analyzer_playback::PlaneLayout::Yuv444);
            assert_eq!(
                (frame.width(), frame.height(), frame.source_bit_depth()),
                (51, 35, depth)
            );
            for point in [(8, 13), (50, 34)] {
                let evidence = frame
                    .blocks
                    .as_ref()
                    .unwrap()
                    .at(point.0, point.1)
                    .unwrap()
                    .evidence;
                if let Some(pattern) = evidence.pattern {
                    assert_eq!(pattern.chroma, None);
                }
                if let Some(sample) = evidence.sample {
                    assert_eq!(sample.chroma.unwrap().intra_mode, None);
                }
                let trace = decoder
                    .trace_prediction(&session, id, &frame, point, || false)
                    .unwrap();
                let filters = trace.filters.unwrap();
                let luma = trace.reconstruction.planes[0].as_ref().unwrap();
                for c in 1..=2 {
                    let inputs = &trace.inputs.planes[c];
                    assert_eq!(inputs.issue, None);
                    for group in &inputs.groups {
                        if let InputKind::Inter { denominator, .. } = group.kind {
                            inter = true;
                            assert_eq!(denominator, 4);
                        }
                    }
                    let block = trace.reconstruction.planes[c].as_ref().unwrap();
                    assert_eq!(block.rect, luma.rect);
                    let area = &filters.planes[c];
                    let v = area.output()[area.index_at(point).unwrap()];
                    assert_eq!(
                        frame.component_at(Component::ALL[c], point.0, point.1),
                        Some(v)
                    );
                }
            }
        }
        assert!(inter);
    }
}

#[test]
fn lossless_rgb_keeps_gbr_plane_order_and_matches_rgb24_after_seeks() {
    // libx264rgb lossless testsrc 35×23. FNV-1a of FFmpeg RGB24 output.
    let source = ByteSource::from_bytes(
        "rgb.h264",
        Bytes::from_static(include_bytes!(
            "../../../codec/h264/tests/fixtures/444-rgb.264"
        )),
    );
    let session =
        analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
            .unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    let expected = [
        0x63fb7f980d9fa5c0,
        0x3a9e55c0d376da90,
        0xecf2c33be831fa80,
        0xa08332efe061de40,
        0x38c7ddfe1bfddd9f,
    ];
    assert_eq!(ids.len(), expected.len());
    let mut decoder = analyzer_decode::playback().video();
    for index in [3, 1, 4, 0, 2] {
        let id = ids[index];
        assert!(decoder.supports_thumbnail(&session, id));
        let frame = ready(decoder.decode_thumbnail(&session, id, || false));
        assert_eq!(frame.matrix(), analyzer_playback::YuvMatrix::Identity);
        assert_eq!(
            Component::ALL.map(|c| frame.component_name(c)),
            ["G", "B", "R"]
        );
        let bytes = frame.to_rgba(analyzer_playback::ChannelView::Rgb);
        let (pixels, tail) = bytes.as_chunks::<4>();
        assert!(tail.is_empty());
        let hash = pixels
            .iter()
            .flat_map(|p| &p[..3])
            .fold(0xcbf29ce484222325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
        assert_eq!(hash, expected[index]);
    }
}

#[test]
fn thumbnail_skips_the_map_without_changing_b_frame_pixels() {
    let (session, [_, p, b]) = stream(CABAC);
    let mut decoder = analyzer_decode::playback().video();
    let thumbnail = ready(decoder.decode_thumbnail(&session, b, || false));
    assert!(thumbnail.blocks.is_none());
    assert_eq!(thumbnail.block_error, None);
    // Switching back to inspection must populate the missing reference state.
    let _ = ready(decoder.decode_thumbnail(&session, p, || false));
    let frame = ready(decoder.decode_frame(&session, b));
    assert!(frame.blocks.is_some(), "{:?}", frame.block_error);
    assert_eq!(thumbnail.planes, frame.planes);
}

fn flv_video(tags: &[Vec<u8>]) -> AnalysisSession {
    let mut flv = BytesMut::from(&b"FLV\x01\x01\0\0\0\x09\0\0\0\0"[..]);
    for (i, tag) in tags.iter().enumerate() {
        flv.put_u8(9);
        flv.put_uint(tag.len() as u64, 3);
        flv.put_uint(i as u64 * 33, 3);
        flv.put_u32(0);
        flv.extend_from_slice(tag);
        flv.put_u32(tag.len() as u32 + 11);
    }
    analyzer_inputs::Inputs::from_bytes("sample.flv", flv.freeze(), None).unwrap()
}

#[test]
fn flv_tag_with_two_pictures_never_attributes_the_second_to_the_first() {
    let config = [
        &[0x17, 0, 0, 0, 0, 1, 0x42, 0xc0, 0x0a, 0xff, 0xe1, 0, 21],
        &CAVLC[4..25],
        &[1, 0, 5],
        &CAVLC[29..34],
    ]
    .concat();
    for (second, valid) in [(&CAVLC[213..225], false), (&CAVLC[281..], true)] {
        let first = if valid {
            &CAVLC[262..278]
        } else {
            &CAVLC[37..209]
        };
        let mut payload = vec![0x17, 1, 0, 0, 0];
        for nal in [first, second] {
            payload.put_u32(nal.len() as u32);
            payload.extend_from_slice(nal);
        }
        let session = flv_video(&[config.clone(), payload]);
        let id = session.frames.last().unwrap().id;
        assert_eq!(session.sub_units_of(id).len(), 2);
        let mut decoder = analyzer_decode::playback().video();
        for result in [
            decoder.decode_frame(&session, id),
            decoder.decode_thumbnail(&session, id, || false),
        ] {
            if valid {
                let picture = ready(result);
                assert_eq!(picture.planes.as_u8().unwrap()[0][..32 * 64], [80; 32 * 64]);
                assert_eq!(
                    picture.planes.as_u8().unwrap()[0][32 * 64..],
                    [160; 32 * 64]
                );
            } else {
                assert!(
                    matches!(result, DecodeState::Undecodable { missing_prereq, .. } if missing_prereq.to_string().contains("multiple AVC pictures"))
                );
            }
        }
    }
}

#[test]
fn seek_and_step_replay_multiple_initial_and_mid_gop_parameter_sets() {
    // Same CAVLC picture pair, with pic_parameter_set_id changed from ue(0)
    // to ue(1) in the second PPS and P slice. The IDR still requires PPS 0.
    let sps = &CAVLC[4..25];
    let pps0 = &CAVLC[29..34];
    let idr = &CAVLC[37..209];
    let pps1 = &[0x68, 0x53, 0x82, 0xcb, 0x20];
    let p1 = &[
        0x41, 0x99, 0x08, 0xac, 0x10, 0x84, 0x7f, 0xff, 0xfe, 0x4f, 0x27, 0x92,
    ];
    let (original, [_, p, _]) = stream(CAVLC);
    let expected = ready(
        analyzer_decode::playback()
            .video()
            .decode_frame(&original, p),
    );
    let check = |session: &AnalysisSession| {
        let last = session.frames.last().unwrap().id;
        let key = session.nearest_keyframe_before(last).unwrap();
        let mut decoder = analyzer_decode::playback().video();
        for id in [last, key, last] {
            let actual = ready(decoder.decode_frame(session, id));
            assert!(
                actual
                    .motion_blocks::<analyzer_decode::AvcBlockMap>()
                    .is_some(),
                "{:?}",
                actual.block_error
            );
            if id == last {
                assert_eq!(actual.planes, expected.planes);
                // The encoded pictures match. The extra parameter sets change
                // the owning unit IDs in these independent recordings.
                assert_eq!(
                    actual.motion_blocks::<analyzer_decode::AvcBlockMap>(),
                    expected.motion_blocks::<analyzer_decode::AvcBlockMap>()
                );
                let slice = session.picture_references(id).unwrap().slices[0].sub_unit_id;
                assert_eq!(
                    actual
                        .blocks
                        .as_ref()
                        .unwrap()
                        .region_at(0, 0)
                        .unwrap()
                        .unit,
                    Some(slice)
                );
            }
        }
    };
    for units in [
        vec![sps, pps0, sps, pps1, idr, p1],
        vec![sps, pps0, idr, pps1, p1],
    ] {
        let mut bytes = Vec::new();
        for nal in units {
            bytes.extend_from_slice(&[0, 0, 0, 1]);
            bytes.extend_from_slice(nal);
        }
        let session = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("switch.h264", bytes.into()),
            analyzer_inputs::formats::AVC_ANNEX_B,
        )
        .unwrap();
        check(&session);
    }

    // A live avcC may be indexed as a single parent with no nested NALs.
    let config = |pps: &[u8]| {
        [
            &[0x17, 0, 0, 0, 0, 1, 0x42, 0xc0, 0x0a, 0xff, 0xe1, 0, 21],
            sps,
            &[1, 0, 5],
            pps,
        ]
        .concat()
    };
    let picture = |kind: u8, nal: &[u8]| {
        [
            &[kind, 1, 0, 0, 0],
            &(nal.len() as u32).to_be_bytes()[..],
            nal,
        ]
        .concat()
    };
    let tags = [
        config(pps0),
        picture(0x17, idr),
        config(pps1),
        picture(0x27, p1),
    ];
    let mut session = flv_video(&tags);
    session.frames[2].sub_units.truncate(1);
    check(&session);
}

#[test]
fn damaged_target_never_advances_the_prediction_cursor() {
    let (mut session, [_, p, b]) = stream(CABAC);
    let good = ready(
        analyzer_decode::playback()
            .video()
            .decode_frame(&session, p),
    );
    session.frames[p.0 as usize].is_corrupted = true;
    let mut decoder = analyzer_decode::playback().video();
    assert!(
        decoder
            .trace_prediction(&session, p, &good, (0, 0), || false)
            .unwrap_err()
            .to_string()
            .contains("damaged")
    );
    assert!(matches!(
        decoder.decode_frame(&session, p),
        DecodeState::CorruptedBestEffort { .. }
    ));
    // A cold seek skips the damaged P. A stale cursor would decode just B.
    let visits = |decoder: &mut analyzer_playback::VideoCursor| {
        let mut polls = 0;
        let _ = decoder.decode_cancellable(&session, b, || {
            polls += 1;
            false
        });
        polls
    };
    assert_eq!(
        visits(&mut decoder),
        visits(&mut analyzer_decode::playback().video())
    );
}

#[test]
fn missing_avc_configuration_reports_the_specific_prerequisite() {
    let (session, [idr, _, _]) = stream(CABAC);
    let offset = session.frame(idr).unwrap().byte_range.start;
    let bare = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("bare.h264", Bytes::from_static(&CABAC[offset..])),
        analyzer_inputs::formats::AVC_ANNEX_B,
    )
    .unwrap();
    let DecodeState::Undecodable { missing_prereq, .. } = analyzer_decode::playback()
        .video()
        .decode_frame(&bare, FrameId(0))
    else {
        panic!("an IDR alone has no parameter sets")
    };
    assert!(
        missing_prereq.to_string().contains("SPS or PPS"),
        "{missing_prereq}"
    );
}

#[test]
fn wire_inspection_uses_the_complete_indexed_nal_and_the_requested_vcl() {
    use wire_codec::{BitCoding, BitHit, InspectFocus, SyntaxValue};
    for data in [CABAC, CAVLC] {
        let (session, [first, _, last]) = stream(data);
        for id in [first, last] {
            let picture = session.picture_references(id).unwrap();
            for (i, slice) in picture.slices.iter().enumerate() {
                let unit = session.sub_unit(slice.sub_unit_id).unwrap();
                let inspect = analyzer_decode::playback()
                    .unit_inspector(&session, unit.id)
                    .expect("the producing slice owns this Wire page");
                let cancelled = inspect(&session, unit, None, &mut || true).unwrap_err();
                assert_eq!(
                    DiagnosticReport::capture(&cancelled).code(),
                    "video.cancelled"
                );
                let view = inspect(&session, unit, None, &mut || false).unwrap();
                assert_eq!(view.error_message, None);
                assert_eq!(
                    &view.raw_bytes[..],
                    session.source.slice(unit.byte_range.clone()).unwrap()
                );
                assert_eq!(view.target, unit.inspect_target);
                let nal = view.raw_bytes.as_ref();
                let body = view.tree.find_by_path("body").unwrap();
                assert_eq!(body.span.byte_range(), 1..nal.len());
                assert_eq!(body.desc, codec_h264::nalu::NalUnit::F.body.descriptor());
                let kind = view.tree.find_by_path("header.bits.nal_unit_type").unwrap();
                assert_eq!(kind.span.start.to_wire_bits(), 3);
                assert_eq!(kind.value, SyntaxValue::UInt(u64::from(nal[0] & 31)));
                let first_mb = view
                    .tree
                    .find_by_path("slice_header.first_mb_in_slice")
                    .unwrap();
                assert_eq!(first_mb.coding, BitCoding::Ue);
                assert_eq!(first_mb.span.start.to_wire_bits(), 8);
                assert_eq!(first_mb.value, SyntaxValue::UInt((i * 8) as u64));
                assert_eq!(
                    view.tree.node_at_bit(first_mb.span.start),
                    BitHit::Node(first_mb.id)
                );
                let group = view
                    .tree
                    .find_by_path(&format!("body.symbols.macroblock[{}]", i * 8))
                    .unwrap();
                let focus = view.tree.arithmetic_group(group.id).unwrap();
                let InspectFocus::Group { index, .. } = focus else {
                    panic!("missing macroblock focus")
                };
                assert_eq!(index as usize, i * 8);
                for focus in [focus, InspectFocus::Byte(nal.len() - 1)] {
                    let page = inspect(&session, unit, Some(focus), &mut || false).unwrap();
                    assert_eq!(page.error_message, None);
                    assert_eq!(page.raw_bytes, view.raw_bytes);
                    assert_eq!(
                        page.tree
                            .find_by_path("slice_header.first_mb_in_slice")
                            .unwrap()
                            .span,
                        first_mb.span
                    );
                }
            }
        }
    }
}

#[test]
fn damaged_preview_cannot_reuse_an_old_map_or_install_a_partial_reference() {
    let (mut session, [idr, p, recovery]) = stream(CAVLC);
    let mut cursor = analyzer_decode::playback().video();
    let clean = ready(cursor.decode_frame(&session, p));
    let expected_recovery = ready(cursor.decode_frame(&session, recovery));
    let unit = session.picture_references(p).unwrap().slices[0].sub_unit_id;
    session.frames[p.0 as usize].is_corrupted = true;
    let backup = session.sub_units[unit.0 as usize].byte_range.clone();
    session.sub_units[unit.0 as usize].byte_range.end = backup.start + 2;
    let DecodeState::Undecodable { missing_prereq, .. } = cursor.decode_frame(&session, p) else {
        panic!("truncated CABAC/CAVLC input cannot produce a preview");
    };
    assert_eq!(missing_prereq.frame_id(), p);
    assert!(find_source::<codec_h264::decode::DecodeError>(&missing_prereq).is_some());
    assert_eq!(
        ready(cursor.decode_frame(&session, recovery)),
        expected_recovery
    );
    session.sub_units[unit.0 as usize].byte_range = backup;
    let DecodeState::CorruptedBestEffort { frame, .. } = cursor.decode_frame(&session, p) else {
        panic!("the marked but decodable picture must remain viewable");
    };
    assert!(frame.blocks.is_none());
    assert_eq!(frame.planes, clean.planes);
    assert!(matches!(
        cursor.decode_for_scan(&session, p, || false).0,
        DecodeState::Undecodable { .. }
    ));
    assert!(matches!(
        cursor.decode_thumbnail(&session, p, || false),
        DecodeState::Undecodable { .. }
    ));
    assert!(matches!(
        cursor.decode_cancellable(&session, p, || true),
        DecodeState::Undecodable { .. }
    ));
    session.frames[p.0 as usize].is_corrupted = false;
    assert_eq!(ready(cursor.decode_frame(&session, p)), clean);
    assert_eq!(
        ready(cursor.decode_frame(&session, recovery)),
        expected_recovery
    );
    assert_eq!(session.nearest_keyframe_before(p), Some(idr));
}

// 16×16 one-frame, QP 0, CABAC, keyint=1 and colormatrix=bt709.
// The uncompressed planes below were compared with independent FFmpeg output.
#[test]
fn monochrome_and_lossless_intra_keep_only_the_actual_samples_and_transform_steps() {
    use analyzer_playback::{PlaneLayout, YuvMatrix};
    const MONO: &[u8] = &[
        0, 0, 0, 1, 103, 244, 16, 10, 250, 239, 77, 144, 0, 0, 3, 0, 16, 0, 0, 3, 3, 32, 64, 0, 0,
        0, 1, 104, 238, 1, 175, 44, 0, 0, 1, 101, 136, 132, 175, 236, 255, 194, 75, 187, 143, 68,
        49, 165, 248, 114, 171, 31, 249, 126, 146, 95, 0, 243, 3, 168, 244, 20, 53, 223, 56, 187,
        214, 191, 255, 193,
    ];
    const COLOUR: &[u8] = &[
        0, 0, 0, 1, 103, 244, 16, 10, 174, 187, 211, 112, 32, 32, 20, 0, 0, 3, 0, 4, 0, 0, 3, 0,
        200, 16, 0, 0, 0, 1, 104, 238, 1, 175, 44, 0, 0, 1, 101, 136, 132, 175, 216, 95, 106, 80,
        167, 234, 100, 141, 112, 24, 155, 63, 41, 106, 80, 227, 143, 124, 102, 51, 205, 20, 50, 69,
        163, 22, 127, 31, 3, 134, 27, 96, 171, 79, 5, 176, 212, 72, 248, 195, 248, 162, 174, 28,
        229, 94, 134, 107, 179, 202, 40, 0, 5, 101, 132, 128, 4, 135, 151, 180, 205, 182, 64, 59,
        43, 238, 212, 141, 79, 78, 12, 163, 15, 94, 66, 210, 32, 70, 221, 14, 225, 163, 115, 140,
        126, 114, 156, 11, 151, 218, 121, 181, 233, 194, 50, 28, 151, 207, 77, 192, 148, 89, 110,
        123, 162, 242, 85, 116, 234, 24, 49, 215, 78, 20, 74, 18, 136, 122, 51, 182, 161, 52, 187,
        150, 2, 173, 137, 195, 77, 80, 33, 232, 110, 223, 172, 44, 173, 195, 46, 204, 6, 8, 45,
        233, 185, 82, 2, 124, 245, 249, 23, 65, 54, 229, 171, 45, 90, 180, 250, 121, 104, 246, 135,
        25, 13, 240, 52, 199, 203, 210, 18, 39, 49, 117, 195, 114, 202, 81, 71, 188, 252, 156, 164,
        250, 178, 212, 222, 156, 145, 213, 5, 18, 222, 214, 227, 106, 45, 88, 209, 32, 54, 153, 71,
        150, 3, 168, 63, 148, 99, 165, 231, 163, 231, 187, 243, 55, 116, 240, 133, 165, 90, 166,
        174, 204, 198, 74, 249, 95, 29, 10, 98, 227, 186, 73, 188, 242, 127, 112, 8, 17, 5, 135,
        194, 227, 214, 86, 151, 190, 27, 241, 8, 135, 66, 227, 210, 106, 77, 58, 153, 81,
    ];
    for data in [MONO, COLOUR] {
        let session = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("lossless.h264", Bytes::from_static(data)),
            analyzer_inputs::formats::AVC_ANNEX_B,
        )
        .unwrap();
        let id = session.frames.last().unwrap().id;
        let mut cursor = analyzer_decode::playback().video();
        let picture = ready(cursor.decode_frame(&session, id));
        assert_eq!((picture.width(), picture.height()), (16, 16));
        let count = if data == MONO {
            assert_eq!(picture.layout(), PlaneLayout::Monochrome);
            assert_eq!(picture.planes.as_u8().unwrap()[0], [83; 256]);
            assert!(
                picture.planes.samples(Component::Cb).len() == 0
                    && picture.planes.samples(Component::Cr).len() == 0
            );
            assert_eq!(picture.component_at(Component::Cb, 0, 0), None);
            1
        } else {
            assert_eq!(picture.layout(), PlaneLayout::Yuv420);
            assert_eq!(picture.matrix(), YuvMatrix::Bt709Full);
            assert!(
                picture.planes.as_u8().unwrap()[0]
                    .iter()
                    .enumerate()
                    .all(|(i, &v)| v == 32 + 2 * (i % 16) as u8)
            );
            assert!(
                picture.planes.as_u8().unwrap()[1]
                    .iter()
                    .enumerate()
                    .all(|(i, &v)| v == 72 + 2 * (i % 8) as u8)
            );
            assert_eq!(picture.planes.as_u8().unwrap()[2], [160; 64]);
            3
        };
        for point in [(0, 0), (7, 8), (15, 15)] {
            let trace = cursor
                .trace_prediction(&session, id, &picture, point, || false)
                .unwrap();
            let filters = trace.filters.unwrap();
            for c in 0..count {
                assert_eq!(trace.inputs.planes[c].issue, None);
                let block = trace.reconstruction.planes[c].as_ref().unwrap();
                if let ResidualSource::Coded(t) = &block.source {
                    assert_eq!(t.kind, TransformKind::TransquantBypass);
                    assert_eq!(t.qp, None);
                    assert_eq!(t.dequantized, None);
                }
                let area = &filters.planes[c];
                assert_eq!(area.output().len(), 64);
                let selected = analyzer_playback::PlaneLayout::Yuv420
                    .point(Component::ALL[c], point)
                    .unwrap();
                let v = picture
                    .component_at(Component::ALL[c], point.0, point.1)
                    .unwrap();
                assert_eq!(area.output()[area.index_at(selected).unwrap()], v);
            }
            for c in count..3 {
                assert!(trace.reconstruction.planes[c].is_err());
                assert!(filters.planes[c].output().is_empty());
                assert!(trace.inputs.planes[c].groups.is_empty());
            }
        }
    }
}

#[test]
fn avc_frame_pictures_keep_their_bottom_rows_in_thumbnail_and_analysis() {
    for (data, depth) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/paff-frame-cabac.264").as_slice(),
            8,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/paff-frame-cavlc.264").as_slice(),
            10,
        ),
    ] {
        let session =
            analyzer_inputs::Inputs::from_bytes("frame.h264", Bytes::from_static(data), None)
                .unwrap();
        let mut cursor = analyzer_decode::playback().video();
        let mut count = 0;
        for frame in session
            .frames
            .iter()
            .rev()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        {
            let id = frame.id;
            assert!(cursor.supports_thumbnail(&session, id));
            let decoded = ready(cursor.decode_frame(&session, id));
            let thumbnail = ready(cursor.decode_thumbnail(&session, id, || false));
            assert_eq!(decoded.source_bit_depth(), depth);
            assert_eq!((decoded.width(), decoded.height()), (50, 36));
            assert_eq!(decoded.planes, thumbnail.planes);
            assert!(decoded.blocks.as_ref().unwrap().at(49, 35).is_some());
            let trace = cursor
                .trace_prediction(&session, id, &decoded, (49, 35), || false)
                .unwrap();
            let filtered = trace.filters.unwrap();
            let plane = &filtered.planes[0];
            assert_eq!(
                decoded.component_at(Component::Y, 49, 35),
                Some(plane.output()[plane.index_at((49, 35)).unwrap()])
            );
            count += 1;
        }
        assert_eq!(count, 6);
    }
}

#[test]
fn avc_field_picture_header_cannot_select_the_native_thumbnail_decoder() {
    // JM 19.0 PicInterlace=1, SPS/PPS and the first top field's slice header.
    const TOP: &[u8] = &[
        0, 0, 0, 1, 0x67, 0xf4, 0x00, 0x28, 0xac, 0xec, 0x44, 0x48, 0, 0, 0, 1, 0x68, 0xd9, 0x08,
        0x32, 0x08, 0xb0, 0, 0, 1, 0x65, 0x88, 0x85, 0x00, 0xbf, 0x6e, 0x0e, 0x02,
    ];
    let session =
        analyzer_inputs::Inputs::from_bytes("top.h264", Bytes::from_static(TOP), None).unwrap();
    let key = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    let mut cursor = analyzer_decode::playback().video();
    assert!(!cursor.supports_thumbnail(&session, key.id));
}

#[test]
fn mbaff_point_uses_coded_pair_address_in_its_own_slice() {
    for data in [
        include_bytes!("../../../codec/h264/tests/fixtures/mbaff-skip-cavlc.264").as_slice(),
        include_bytes!("../../../codec/h264/tests/fixtures/mbaff-skip-cabac.264").as_slice(),
    ] {
        let session =
            analyzer_inputs::Inputs::from_bytes("paired.h264", Bytes::from_static(data), None)
                .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let playback = analyzer_decode::playback();
        let mut cursor = playback.video();
        let frame = ready(cursor.decode_frame(&session, id));
        let slices = &session.picture_references(id).unwrap().slices;
        assert_eq!(slices.len(), 2);
        for (point, address) in [((0, 16), 1), ((17, 0), 2), ((32, 32), 10), ((17, 48), 9)] {
            let trace = cursor
                .trace_prediction(&session, id, &frame, point, || false)
                .unwrap();
            assert_eq!(trace.slice, slices[address as usize / 6].sub_unit_id);
            assert_eq!(trace.block.address, address);
            let origin = trace.origin.unwrap();
            let unit = origin.resolve(&session).unwrap();
            let read = playback.unit_inspector(&session, unit.id).unwrap();
            let view = read(&session, unit, None, &mut || false).unwrap();
            let node = view
                .tree
                .find_by_path(&format!("body.symbols.macroblock[{address}]"))
                .unwrap();
            assert_eq!(
                node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
                origin.bits
            );
        }
    }
}

#[test]
fn mbaff_field_probes_follow_alternating_display_lines() {
    let data = include_bytes!("../../../codec/h264/tests/fixtures/mbaff-direct-temporal.264");
    let session =
        analyzer_inputs::Inputs::from_bytes("fields.h264", Bytes::from_static(data), None).unwrap();
    let id = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    let playback = analyzer_decode::playback();
    let mut cursor = playback.video();
    let frame = ready(cursor.decode_frame(&session, id));
    let map = frame.blocks.as_ref().unwrap();
    for (y, address) in [(0, 4), (1, 5), (6, 4), (7, 5), (30, 4), (31, 5)] {
        let point = (34, y);
        let block = map.at(point.0, point.1).unwrap();
        assert_eq!(block.address, address, "display line {y}");
        assert_eq!(
            block.grid,
            BlockRect {
                x: 32,
                y: y % 2,
                width: 16,
                height: 31
            }
        );
        let trace = cursor
            .trace_prediction(&session, id, &frame, point, || false)
            .unwrap();
        assert_eq!(trace.block, block);
        assert_eq!(trace.visible, point);
        assert_eq!(trace.coded, (34, y / 2));
        assert_eq!(trace.block.cell.y, (y / 8) * 8 + y % 2);
        let partition = trace.visible_partition();
        assert_eq!(partition.y % 2, y % 2);
        assert!((partition.y..partition.y + partition.height).contains(&y));
        assert!(trace.inputs.planes.iter().all(|p| p.issue.is_none()));
        let filters = trace.filters.unwrap();
        for &component in frame.layout().components() {
            let sample = frame.layout().point(component, trace.coded).unwrap();
            let region = &filters.planes[component as usize];
            let i = region.index_at(sample).unwrap();
            assert_eq!(
                frame.component_at(component, point.0, y),
                Some(region.deblocked[i])
            );
        }
    }
}

// FFmpeg 9.1 -r 50 -i input.264 -vcodec copy stores one field per
// physical MP4 sample. For the B field, use -avoid_negative_ts make_zero
// -video_track_timescale 12800 so the six field times begin at zero.
#[test]
fn paff_marking_preserves_a_single_display_per_pair_of_samples() {
    for (bytes, luma, reference) in [
        (
            include_bytes!("paff-forget-top.mp4").as_slice(),
            [[40, 180], [40, 180], [180, 180]],
            0,
        ),
        (
            include_bytes!("paff-mix-weight.mp4").as_slice(),
            [[40, 180], [40, 110], [180, 180]],
            0,
        ),
        (
            include_bytes!("paff-reset-tff.mp4").as_slice(),
            [[40, 180], [40, 40], [40, 40]],
            2,
        ),
    ] {
        let session =
            analyzer_inputs::Inputs::from_bytes("fields.mp4", Bytes::from_static(bytes), None)
                .unwrap();
        let video: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(video.len(), 6);
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), 3);
        let playback = analyzer_decode::playback();
        let mut cursor = playback.video();
        for (pair, ids) in video.as_chunks::<2>().0.iter().enumerate().rev() {
            let event = graph.displays_for_record(ids[0]).next().unwrap();
            assert_eq!(event.id.0 as usize, pair);
            assert_eq!(graph.has_display(ids[1]), Some(false));
            assert_eq!(session.action_spans(event.trigger).count(), 2);
            let frame = ready(cursor.decode_frame(&session, ids[0]));
            assert_eq!(frame.component_at(Component::Y, 5, 0), Some(luma[pair][0]));
            assert_eq!(frame.component_at(Component::Y, 5, 1), Some(luma[pair][1]));
            if pair == 2 {
                let refs = session.picture_references(ids[0]).unwrap();
                assert!(
                    refs.slices
                        .iter()
                        .all(|s| s.lists[0][0] == Some(video[reference]))
                );
            }
        }
    }
}

#[test]
fn paff_long_term_prediction_uses_the_marking_at_each_field_boundary() {
    use SampleRows::{BottomField, Frame, TopField};
    use analyzer_core::{DpbAction, DpbSlot, model::SampleRows};
    for (data, previous_is_long, row, sources) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/paff-mix-weight-tff.264").as_slice(),
            true,
            1,
            [BottomField, TopField],
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/paff-staged-bff.264").as_slice(),
            false,
            0,
            [TopField, BottomField],
        ),
    ] {
        let (session, [a, b, c]) = stream(data);
        let middle = session.picture_references(b).unwrap();
        let (owner, rows) = if previous_is_long {
            (a, BottomField)
        } else {
            (b, Frame)
        };
        let slot = DpbSlot::NumberedLong(1, rows);
        assert!(
            middle
                .dpb
                .after
                .iter()
                .any(|r| r.frame == owner && r.slot == slot)
        );
        if owner == a {
            assert!(
                middle
                    .dpb
                    .changes()
                    .any(|change| change.entry.frame == a
                        && change.kind == DpbAction::Remarked(slot))
            );
        }
        assert!(
            session
                .reference_dependents(owner)
                .iter()
                .any(|&id| id == c)
        );
        let last = session.picture_references(c).unwrap();
        assert_eq!(last.dpb.before, middle.dpb.after);
        assert!(last.slices.iter().all(|s| s.lists[0][0] == Some(owner)));

        let playback = analyzer_decode::playback();
        let mut cursor = playback.video();
        for id in [c, a, b, c, b] {
            let frame = ready(cursor.decode_frame(&session, id));
            assert_eq!(
                ready(cursor.decode_thumbnail(&session, id, || false)).planes,
                frame.planes
            );
            if id != b {
                continue;
            }
            let point = (7, row);
            assert_eq!(
                frame.component_at(Component::Y, point.0, point.1),
                Some(110)
            );
            let trace = cursor
                .trace_prediction(&session, id, &frame, point, || false)
                .unwrap();
            assert_eq!(trace.unit.weighting, Weighting::Implicit([32, 32]));
            let slice = &middle.slices[1];
            assert_eq!(trace.slice, slice.sub_unit_id);
            for (list, target) in [a, b].into_iter().enumerate() {
                let mv = trace.unit.motion[list].unwrap();
                assert_eq!(slice.lists[list][mv.slot()], Some(target));
                assert_eq!(mv.field.unwrap().target, sources[list]);
                assert_eq!(
                    slice.field.as_ref().unwrap().targets[list][mv.slot()],
                    Some(sources[list])
                );
            }
        }
    }
}

#[test]
fn paff_reset_keeps_the_first_fields_coded_number_and_prediction_poc() {
    use analyzer_core::{DpbSlot, PictureDetails, model::SampleRows};
    for data in [
        include_bytes!("../../../codec/h264/tests/fixtures/paff-reset-tff.264"),
        include_bytes!("../../../codec/h264/tests/fixtures/paff-reset-bff.264"),
    ] {
        let (session, [a, b, c]) = stream(data);
        let middle = session.picture_references(b).unwrap();
        assert_eq!(
            middle.details,
            PictureDetails::FrameNumber {
                frame_num: 1,
                prediction_poc: 2
            }
        );
        assert_eq!(middle.poc, 0);
        assert!(middle.dpb.marking.resets_poc());
        assert!(!middle.dpb.marking.is_random_access_reset());
        assert_eq!(session.nearest_restart_before(c), Some(a));
        assert_eq!(middle.dpb.after.len(), 1);
        assert_eq!(middle.dpb.after[0].frame, b);
        assert_eq!(
            middle.dpb.after[0].slot,
            DpbSlot::NumberedShort(0, SampleRows::Frame)
        );
        for (slice, reference, before) in [(&middle.slices[0], a, 2), (&middle.slices[1], b, 1)] {
            assert_eq!(slice.lists[0][0], Some(reference));
            assert_eq!(slice.field.as_ref().unwrap().poc, before);
        }
        let next = session.picture_references(c).unwrap();
        assert_eq!(next.poc, 2);
        assert!(next.slices.iter().all(|slice| slice.lists[0][0] == Some(b)));
    }
}

#[test]
fn paff_released_fields_stay_excluded_after_seeks_and_sample_probes() {
    use SampleRows::{BottomField, Frame, TopField};
    use analyzer_core::{DpbAction, DpbMarking, DpbSlot, Mmco, RefMarking, model::SampleRows};
    for (data, first_rows, first_value) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/paff-forget-top-tff.264"),
            TopField,
            180,
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/paff-forget-top-bff.264"),
            BottomField,
            40,
        ),
    ] {
        let (session, [a, b, c]) = stream(data);
        let key = session.picture_references(a).unwrap();
        assert!(key.dpb.marking.is_random_access_reset());
        assert_eq!(key.dpb.after[0].slot, DpbSlot::NumberedShort(0, Frame));
        let middle = session.picture_references(b).unwrap();
        let marks = match &middle.dpb.marking {
            DpbMarking::TopFirst(marks) if first_rows == TopField => marks,
            DpbMarking::BottomFirst(marks) if first_rows == BottomField => marks,
            other => panic!("wrong order {other:?}"),
        };
        let diff = if first_rows == TopField { 2 } else { 3 };
        assert_eq!(
            marks,
            &[
                RefMarking::Adaptive(vec![Mmco::ForgetShort(diff)]),
                RefMarking::Sliding
            ]
        );
        assert!(middle.dpb.changes().any(|change| change.entry.frame == a
            && change.kind == DpbAction::Remarked(DpbSlot::NumberedShort(0, BottomField))));
        assert!(middle.dpb.to_string().contains("ST 0 bottom"));
        let last = session.picture_references(c).unwrap();
        assert_eq!(last.dpb.before, middle.dpb.after);
        assert!(session.reference_dependents(a).iter().any(|&id| id == c));
        let playback = analyzer_decode::playback();
        let mut cursor = playback.video();
        for id in [c, a, b, c] {
            let frame = ready(cursor.decode_frame(&session, id));
            assert_eq!(
                ready(cursor.decode_thumbnail(&session, id, || false)).planes,
                frame.planes
            );
            if id != c {
                continue;
            }
            for (y, rows) in [(0, TopField), (1, BottomField)] {
                let point = (7, y);
                let trace = cursor
                    .trace_prediction(&session, id, &frame, point, || false)
                    .unwrap();
                let slice = last
                    .slices
                    .iter()
                    .find(|s| s.sub_unit_id == trace.slice)
                    .unwrap();
                let mv = trace.unit.motion[0].unwrap();
                assert_eq!(slice.lists[0][mv.slot()], Some(a));
                let field = mv.field.unwrap();
                assert_eq!((field.source, field.target), (rows, BottomField));
                assert_eq!(
                    slice.field.as_ref().unwrap().targets[0][mv.slot()],
                    Some(BottomField)
                );
                assert_eq!(
                    frame.component_at(Component::Y, point.0, point.1),
                    Some(first_value)
                );
            }
        }
    }
}

#[test]
fn independent_fields_keep_parity_and_slice_identity_across_seeks_and_probes() {
    use analyzer_core::model::SampleRows;
    use analyzer_playback::dependencies::{Observation, Stage};
    let data = include_bytes!("../../../codec/h264/tests/fixtures/paff-fields-cabac.264");
    let session =
        analyzer_inputs::Inputs::from_bytes("pair.h264", Bytes::from_static(data), None).unwrap();
    let playback = analyzer_decode::playback();
    let mut cursor = playback.video();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 7);
    let mut same_frame = false;
    let mut used = false;
    for &id in ids.iter().rev() {
        assert!(cursor.supports_thumbnail(&session, id));
        let frame = ready(cursor.decode_frame(&session, id));
        let thumb = ready(cursor.decode_thumbnail(&session, id, || false));
        assert_eq!(frame.planes, thumb.planes);
        let picture = session.picture_references(id).unwrap();
        assert!(picture.field_pair());
        assert_eq!(picture.slices.len(), 2);
        assert!(
            !session
                .reference_dependents(id)
                .iter()
                .any(|&target| target == id)
        );
        for (parity, rows) in [SampleRows::TopField, SampleRows::BottomField]
            .into_iter()
            .enumerate()
        {
            let slice = &picture.slices[parity];
            let field = slice.field.as_ref().unwrap();
            assert_eq!(field.rows, rows);
            let point = (21, 38 + parity as u32);
            let trace = cursor
                .trace_prediction(&session, id, &frame, point, || false)
                .unwrap();
            assert_eq!(trace.slice, slice.sub_unit_id);
            assert_eq!(trace.block.address, 5);
            assert_eq!(trace.block.evidence.rows, rows);
            assert_eq!(trace.coded, (21, 19));
            let unit = session.sub_unit(trace.slice).unwrap();
            let inspect = playback.unit_inspector(&session, unit.id).unwrap();
            let view = inspect(&session, unit, None, &mut || false).unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(
                view.tree
                    .find_by_path("slice_header.bottom_field_flag")
                    .unwrap()
                    .value,
                wire_codec::SyntaxValue::Bool(parity == 1)
            );
            for &component in frame.layout().components() {
                let obs =
                    Observation::from_trace(&session, &trace, component, Stage::Output, 0).unwrap();
                assert_eq!(obs.issue, None);
                assert_eq!(obs.poc, field.poc);
                assert_eq!(
                    obs.value,
                    frame.component_at(component, point.0, point.1).unwrap()
                );
            }
            for list in 0..2 {
                assert_eq!(slice.lists[list].len(), field.targets[list].len());
                for (idx, &target) in slice.lists[list].iter().enumerate() {
                    if target == Some(id) {
                        same_frame = true;
                        assert_eq!(parity, 1);
                        assert_eq!(field.targets[list][idx], Some(SampleRows::TopField));
                    }
                }
                if let Some(mv) = trace.unit.motion[list] {
                    used = true;
                    let slot = mv.slot();
                    assert_eq!(slot, usize::from(mv.ref_idx));
                    assert_eq!(field.targets[list][slot], Some(mv.field.unwrap().target));
                }
            }
        }
    }
    assert!(used && same_frame);
}

#[test]
fn fmo_dispersed_blocks_resolve_to_the_original_slice_and_bit_range() {
    let data = include_bytes!("../../../codec/h264/tests/fixtures/fmo-1.264");
    let session =
        analyzer_inputs::Inputs::from_bytes("groups.h264", Bytes::from_static(data), None).unwrap();
    let playback = analyzer_decode::playback();
    let mut cursor = playback.video();
    let id = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    assert!(cursor.supports_thumbnail(&session, id));
    let frame = ready(cursor.decode_frame(&session, id));
    let thumb = ready(cursor.decode_thumbnail(&session, id, || false));
    assert_eq!(frame.planes, thumb.planes);
    let slices = &session.picture_references(id).unwrap().slices;
    assert_eq!(slices.len(), 3);
    for (address, group) in [0, 1, 2, 0, 1, 2, 0, 1, 0, 1, 2, 0, 1, 2, 0, 1]
        .into_iter()
        .enumerate()
    {
        let point = (address as u32 % 4 * 16 + 3, address as u32 / 4 * 16 + 5);
        let trace = cursor
            .trace_prediction(&session, id, &frame, point, || false)
            .unwrap();
        assert_eq!(trace.block.address, address as u32);
        assert_eq!(trace.block.evidence.slice_group, Some(group));
        assert_eq!(trace.slice, slices[group as usize].sub_unit_id);
        let origin = trace.origin.unwrap();
        let unit = origin.resolve(&session).unwrap();
        let read = playback.unit_inspector(&session, unit.id).unwrap();
        let focus =
            wire_codec::InspectFocus::Byte(((origin.bits.start + origin.bits.end) / 16) as usize);
        let view = read(&session, unit, Some(focus), &mut || false).unwrap();
        let node = view
            .tree
            .find_by_path(&format!("body.symbols.macroblock[{address}]"))
            .unwrap();
        assert_eq!(
            node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
            origin.bits
        );
    }
}

#[test]
fn separate_colour_plane_probes_follow_their_own_slices_and_sample_rows() {
    use analyzer_playback::prediction::TracePoint;
    for (data, points) in [
        (
            include_bytes!("../../../codec/h264/tests/fixtures/separate-rows.264").as_slice(),
            [(24, 37), (45, 15)],
        ),
        (
            include_bytes!("../../../codec/h264/tests/fixtures/separate-mbaff.264").as_slice(),
            [(0, 1), (17, 30)],
        ),
    ] {
        let session =
            analyzer_inputs::Inputs::from_bytes("three.h264", Bytes::from_static(data), None)
                .unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter_map(|f| session.picture_references(f.id).map(|_| f.id))
            .collect();
        assert_eq!(ids.len(), 4);
        let playback = analyzer_decode::playback();
        let mut cursor = playback.video();
        let mut changed_rows = false;
        for id in ids.into_iter().rev() {
            assert!(cursor.supports_thumbnail(&session, id));
            let frame = ready(cursor.decode_frame(&session, id));
            let maps = frame.blocks.as_ref().unwrap();
            assert!(maps.independent_planes().is_some());
            let slices = &session.picture_references(id).unwrap().slices;
            for visible in points {
                let mut units = Vec::new();
                let y = maps.at(visible.0, visible.1).unwrap();
                for component in Component::ALL {
                    let map = maps.for_component(component);
                    let b = map.at(visible.0, visible.1).unwrap();
                    assert_eq!(b.evidence.colour_plane, Some(component));
                    changed_rows |= y.evidence.rows != b.evidence.rows;
                    let trace = cursor
                        .trace_prediction(
                            &session,
                            id,
                            &frame,
                            TracePoint { visible, component },
                            || false,
                        )
                        .unwrap();
                    assert_eq!(trace.block, b);
                    assert_eq!(trace.slice, slices[b.slice_index].sub_unit_id);
                    assert_eq!(
                        map.region_at(visible.0, visible.1).unwrap().unit,
                        Some(trace.slice)
                    );
                    assert!(!units.contains(&trace.slice));
                    units.push(trace.slice);
                    let at = trace.component_sample(component).unwrap();
                    assert_eq!(at, visible);
                    let c = component as usize;
                    assert!(
                        trace
                            .component_sample(Component::ALL[(c + 1) % 3])
                            .is_none()
                    );
                    assert_eq!(trace.inputs.planes[c].issue, None);
                    assert!(trace.reconstruction.planes[c].is_ok());
                    let filter = trace.filters.unwrap();
                    let region = &filter.planes[c];
                    let ix = (trace.coded.1 - region.rect.y) * region.rect.width + trace.coded.0
                        - region.rect.x;
                    assert_eq!(
                        Some(region.output()[ix as usize]),
                        frame.component_sample(component, at)
                    );
                }
            }
        }
        if data == include_bytes!("../../../codec/h264/tests/fixtures/separate-mbaff.264") {
            assert!(changed_rows);
        }
    }
}

// MP4 uses the existing JM 19 CABAC field pairs. Matroska uses the mixed
// 10-bit 4:2:2 CAVLC stream (three frames followed by a field pair).
// ffmpeg -r 50 -f h264 -i INPUT -c:v copy -video_track_timescale 1000 -use_editlist 0 OUTPUT.mp4
// ffmpeg -i MIXED.mp4 -c copy paff-samples.mkv
fn split_fields(name: &str, data: &'static [u8], annex_b: &'static [u8], positions: &[usize]) {
    use analyzer_core::{model::SampleRows, presentation::ActionKind};
    use analyzer_inputs::Inputs;
    use analyzer_playback::dependencies::{Observation, Stage};

    let raw = Inputs::from_bytes("fields.h264", Bytes::from_static(annex_b), None).unwrap();
    let s = Inputs::from_bytes(name, Bytes::from_static(data), None).unwrap();
    let video = |session: &AnalysisSession| {
        session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect::<Vec<_>>()
    };
    let ids = video(&s);
    let expected = video(&raw);
    assert_eq!(expected.len(), positions.len());
    let triggers: Vec<_> = positions.iter().map(|&pos| ids[pos]).collect();
    assert_eq!(ids.len(), positions.last().unwrap() + 2);
    let graph = s.presentation();
    let playback = analyzer_decode::playback();
    let mut reference = playback.video();
    let mut cursor = playback.video();
    assert_eq!(graph.pictures().len(), expected.len());
    assert_eq!(graph.displays().len(), expected.len());
    for (i, &pos) in positions.iter().enumerate().rev() {
        let first = ids[pos];
        let a = s.frame(first).unwrap();
        let next = positions.get(i + 1).copied().unwrap_or(ids.len());
        let pair = &ids[pos..next];
        let picture = s.picture_references(first).unwrap();
        assert_eq!(picture.field_pair(), pair.len() == 2);
        assert_eq!(a.pts_ms, pos as i64 * 20);
        assert!(cursor.supports_thumbnail(&s, first), "{name}, {first:?}");
        assert_eq!(graph.has_display(first), Some(true));
        let display = graph.displays_for_record(first).next().unwrap();
        assert_eq!(display.id.0 as usize, i);
        let action = graph.action(display.trigger).unwrap();
        assert_eq!(action.record, first);
        assert_eq!(
            action.kind,
            ActionKind::Reconstruct(display.target.unwrap())
        );
        assert_eq!(s.action_spans(action.id).count(), pair.len());
        let decoded = ready(cursor.decode_frame(&s, first));
        let oracle = ready(reference.decode_frame(&raw, expected[i]));
        assert_eq!(decoded.planes, oracle.planes);
        assert_eq!(
            ready(cursor.decode_thumbnail(&s, first, || false)).planes,
            oracle.planes
        );
        let Some(&second) = pair.get(1) else {
            continue;
        };
        let b = s.frame(second).unwrap();
        assert_ne!(
            graph.sample_for_record(first).unwrap().id,
            graph.sample_for_record(second).unwrap().id
        );
        assert!(a.payload_range.end <= b.payload_range.start);
        assert_eq!(b.pts_ms, a.pts_ms + 20);
        assert!(!cursor.supports_thumbnail(&s, second));
        assert_eq!(graph.has_display(second), Some(false));
        assert_eq!(
            s.presentation_at_or_before(a.track_id, b.pts_ms),
            Some(first)
        );
        assert_eq!(
            s.presentation_at_or_after(a.track_id, b.pts_ms),
            triggers.get(i + 1).copied()
        );
        assert_eq!(s.nearest_restart_before(second), Some(ids[0]));
        assert!(s.picture_references(second).is_none());
        assert!(!matches!(
            cursor.decode_frame(&s, second),
            DecodeState::Ready(_)
        ));
        for (n, rows) in [SampleRows::TopField, SampleRows::BottomField]
            .into_iter()
            .enumerate()
        {
            let point = (21, 38 + n as u32);
            let trace = cursor
                .trace_prediction(&s, first, &decoded, point, || false)
                .unwrap();
            assert_eq!(trace.slice, picture.slices[n].sub_unit_id);
            let unit = s.sub_unit(trace.slice).unwrap();
            assert_eq!(unit.frame_id, pair[n]);
            assert_eq!(graph.action_for_unit(unit.id), Some(action));
            assert_eq!(trace.block.evidence.rows, rows);
            let inspect = playback.unit_inspector(&s, unit.id).unwrap();
            let view = inspect(&s, unit, None, &mut || false).unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(
                view.tree
                    .find_by_path("slice_header.bottom_field_flag")
                    .unwrap()
                    .value,
                wire_codec::SyntaxValue::Bool(n == 1)
            );
            for &component in decoded.layout().components() {
                let obs = Observation::from_trace(&s, &trace, component, Stage::Output, 0).unwrap();
                assert_eq!(obs.issue, None);
                assert_eq!(
                    obs.value,
                    oracle.component_at(component, point.0, point.1).unwrap()
                );
            }
        }
    }
    for &id in &triggers {
        assert!(matches!(cursor.decode_frame(&s, id), DecodeState::Ready(_)));
    }
}

#[test]
fn split_fields_preserve_mp4_samples() {
    split_fields(
        "fields.mp4",
        include_bytes!("paff-samples.mp4"),
        include_bytes!("../../../codec/h264/tests/fixtures/paff-fields-cabac.264"),
        &[0, 2, 4, 6, 8, 10, 12],
    );
}

#[test]
fn split_fields_preserve_matroska_blocks() {
    split_fields(
        "fields.mkv",
        include_bytes!("paff-samples.mkv"),
        include_bytes!("../../../codec/h264/tests/fixtures/paff-mixed-cavlc.264"),
        &[0, 1, 2, 3],
    );
}

#[test]
fn a_damaged_second_field_reports_the_physical_slice_and_macroblock() {
    use analyzer_inputs::Inputs;
    use codec_h264::decode::DecodeError;
    use yams_diagnostics::Diagnostic;

    for p in [13, 21] {
        let mut bytes = include_bytes!("paff-pps.mp4").to_vec();
        // Damage CABAC data inside the second field's VCL NAL. Preserve
        // the sample table, PPS and both slice headers.
        bytes[882 + p] ^= 0xff;
        let session = Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap();
        let DecodeState::Undecodable {
            missing_prereq: error,
            ..
        } = analyzer_decode::playback()
            .video()
            .decode_frame(&session, FrameId(1))
        else {
            panic!("the second field must fail")
        };
        let source = find_source::<DecodeError>(&error).unwrap();
        assert_eq!(source.slice_index(), Some(1));
        assert_eq!(error.frame_id(), FrameId(3));
        assert_eq!(error.stage(), "picture.decode");
        let reason = error.diagnostic().unwrap();
        assert_eq!(reason.code(), "avc.syntax");
        let has = |key: &str, value: u64| {
            reason
                .fields()
                .iter()
                .any(|f| f.key == key && f.value == value.into())
        };
        assert!(has("slice", 1));
        if p == 21 {
            assert!(matches!(source, DecodeError::Macroblock { address: 2, .. }));
            assert!(has("address", 2));
        } else {
            assert!(matches!(source, DecodeError::ComplementaryField { .. }));
        }
    }
}

#[test]
fn split_fields_keep_the_pps_update_on_its_physical_sample() {
    use analyzer_core::presentation::{ActionKind, ConfigurationCause};
    use analyzer_inputs::Inputs;

    // First four samples of paff-fields-cabac.264, muxed as avc3. Repeat
    // PPS 0 before the second field with weighted_bipred_idc set to 2
    // (unused by this P slice), then restore it before the third field.
    let changed = Inputs::from_bytes(
        "pps.mp4",
        Bytes::from_static(include_bytes!("paff-pps.mp4")),
        None,
    )
    .unwrap();
    let original = Inputs::from_bytes(
        "fields.mp4",
        Bytes::from_static(include_bytes!("paff-samples.mp4")),
        None,
    )
    .unwrap();
    let graph = changed.presentation();
    assert_eq!(graph.pictures().len(), 2);
    assert_eq!(graph.displays().len(), 2);
    let second = changed.frame(FrameId(3)).unwrap();
    assert_eq!(graph.continuation_of(second), Some(FrameId(1)));
    let first = graph.actions_for_record(FrameId(1)).next().unwrap();
    let update = graph.actions_for_record(second.id).next().unwrap();
    let ActionKind::Configure(id) = update.kind else {
        panic!("expected an in-band PPS");
    };
    let config = graph.configuration(id).unwrap();
    assert_eq!(config.cause, ConfigurationCause::InBand);
    assert_eq!(config.previous, first.configuration);
    assert_eq!(config.units.as_slice(), &second.sub_units[..1]);
    assert_eq!(graph.action_for_unit(second.sub_units[0]), Some(update));
    assert_eq!(graph.action_for_unit(second.sub_units[1]), Some(first));

    let playback = analyzer_decode::playback();
    let mut reference = playback.video();
    let mut cursor = playback.video();
    for (a, b) in [(3, 5), (1, 1)] {
        let expected = ready(reference.decode_frame(&original, FrameId(a)));
        assert_eq!(
            ready(cursor.decode_frame(&changed, FrameId(b))).planes,
            expected.planes
        );
        assert_eq!(
            ready(cursor.decode_thumbnail(&changed, FrameId(b), || false)).planes,
            expected.planes
        );
    }
}
