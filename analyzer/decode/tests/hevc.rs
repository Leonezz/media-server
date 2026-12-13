use analyzer_core::prediction::{CandidateOrigin, Decision, TemporalScale, Weight, Weighting};
use analyzer_core::{AnalysisSession, ByteSource, FrameId, FrameKind, InputFormat};
use analyzer_decode::{
    BlockRect, DecodeState, HevcDeblock, HevcFilters, HevcSao, HybridVideoDecoder, MotionVector,
    Prediction, VideoDecoder,
};
use tokio_util::bytes::Bytes;

// libx265, 10 YUV420 pictures, 94x62 cropped from 96x64, two slices per picture.
// pools=1:frame-threads=1:info=0:keyint=8:min-keyint=8:scenecut=0:bframes=3:
// b-adapt=0:open-gop=1:repeat-headers=1:slices=2:ctu=32:qp=24:no-sao=1:no-deblock=1
// FFprobe pkt_pos maps the FFmpeg rawvideo output to these decoding-order POCs.
const OPEN_GOP: &[u8] = include_bytes!("open_gop.h265");
const POCS: [u8; 10] = [0, 4, 2, 1, 3, 8, 6, 5, 7, 9];

// libx265 4.1, three 64×64 YUV420 frames, 25 fps, medium, CRF 24.
// pools=none:frame-threads=1:info=0:keyint=16:min-keyint=16:scenecut=0:bframes=0:
// ctu=32:ref=2:aq-mode=2:aq-strength=1.8:qg-size=16:cutree=1:no-sao=1:no-deblock=1:weightp=0
// U=V=128. Y=64 except in [8,56)² where Y=20+((x/8)*21+(y/8)*39)%190
// with integer division. Only the middle frame shifts right by 4 and down by 2.
const TRANSLATION: &[u8] = include_bytes!("translation.h265");

// Same base pattern, three pictures, QP 24, pools=none:frame-threads=1:
// info=0:keyint=16:scenecut=0:bframes=0:ctu=32:ref=2:no-sao=1:no-deblock=1.
// i adds 20*i to luma with weightp=1. SPLIT moves down 2*i while alternating
// right/left by 4*i in 4-row bands, weightp=0:rect=1:amp=1:rd=5:early-skip=0.
const WEIGHTED: &[u8] = include_bytes!("weighted.h265");
const SPLIT: &[u8] = include_bytes!("split.h265");
// Translation (4*i, 2*i) with bframes=1:b-adapt=0:b-pyramid=0:weightb=1:weightp=0.
const TEMPORAL: &[u8] = include_bytes!("tmvp.h265");

fn stream(bytes: &'static [u8]) -> (AnalysisSession, Vec<FrameId>) {
    let source = ByteSource::from_bytes("sample.h265", Bytes::from_static(bytes));
    let session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
    let pictures = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    (session, pictures)
}

fn check_picture(
    decoder: &mut HybridVideoDecoder,
    session: &AnalysisSession,
    id: FrameId,
    poc: u8,
) {
    let picture = session.picture_references(id).unwrap();
    assert_eq!(picture.poc, i64::from(poc));
    assert_eq!(picture.slices.len(), 2);
    let frame = match decoder.decode_frame(session, id) {
        DecodeState::Ready(frame) => frame,
        DecodeState::CorruptedBestEffort { reason, .. } => panic!("POC {poc}: {reason}"),
        DecodeState::Undecodable { missing_prereq, .. } => panic!("POC {poc}: {missing_prereq}"),
    };
    assert_eq!(frame.pts_ms, session.frame(id).unwrap().pts_ms);
    assert_eq!((frame.width, frame.height), (94, 62));
    assert_eq!(frame.source_bit_depth, 8);

    // trace_headers gives the same SliceQpY on both segments. These PPSs
    // disable CU deltas, so every CU must carry that value, even after seeks.
    const QP_BY_POC: [i8; 10] = [21, 26, 25, 26, 24, 26, 25, 26, 21, 24];
    let blocks = frame.hevc_blocks().unwrap();
    assert_eq!((blocks.width(), blocks.height()), (94, 62));
    for y in [0, 31, 32, 61] {
        for x in [0, 31, 32, 63, 64, 93] {
            let block = blocks.at(x, y).unwrap();
            assert_eq!((block.ctu_size, block.tile_id), (32, 0));
            assert_eq!(block.ctu_address, y / 32 * 3 + x / 32);
            assert_eq!(block.slice_index, (y / 32) as usize);
            assert_eq!(block.slice_qp_y, QP_BY_POC[usize::from(poc)]);
            assert_eq!(block.qp_y, block.slice_qp_y);
            // The PPS disables deblocking and the SPS disables SAO.
            assert_eq!(block.filters, HevcFilters::default());
            // x265 analysis-save reports every B CU as a 32×32 bi-predicted
            // skip. Zero displacement still selects both lists, even on RASLs.
            if matches!(poc, 1..=3 | 5..=7) {
                let still = MotionVector {
                    dx: 0,
                    dy: 0,
                    ref_idx: 0,
                };
                assert_eq!((block.cu_size, block.mode), (32, Prediction::Skip));
                assert_eq!((block.intra_mode, block.luma_cbf), (None, Some(false)));
                assert_eq!(block.motion, [Some(still); 2]);
            }
        }
    }
    assert_eq!(
        blocks.at(93, 61).unwrap().cell,
        BlockRect {
            x: 92,
            y: 60,
            width: 2,
            height: 2
        }
    );
    assert_eq!(
        blocks.at(93, 61).unwrap().ctu,
        BlockRect {
            x: 64,
            y: 32,
            width: 30,
            height: 30
        }
    );
    assert!(blocks.at(94, 61).is_none());
    assert!(blocks.at(93, 62).is_none());

    // FFmpeg reconstructs the source quadrants exactly, including both sides
    // of the slice boundary at y=32. Check every sample without a raw fixture.
    assert_eq!(frame.y_plane.len(), 94 * 62);
    for (i, &y) in frame.y_plane.iter().enumerate() {
        let expected = 20 + 15 * poc + 32 * u8::from(i % 94 >= 48) + 15 * u8::from(i / 94 >= 32);
        assert_eq!(y, expected, "POC {poc}, luma sample {i}");
    }
    for (channel, plane, value) in [
        ("U", &frame.u_plane, 70 + 6 * poc),
        ("V", &frame.v_plane, 180 - 9 * poc),
    ] {
        assert_eq!(plane.len(), 47 * 31);
        assert!(
            plane.iter().all(|&sample| sample == value),
            "POC {poc}, {channel}"
        );
    }
}

#[test]
fn deblocking_strengths_and_sao_follow_the_coded_ctus() {
    // libx265, one 64×64 YUV420 IDR. Y=100+2*(x%16), Cb=Cr=128.
    // pools=none:frame-threads=1:info=0:ctu=32:qp=28:sao=1:deblock=1,-2
    const FILTERED: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x98, 0x09, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x20, 0x81, 0x05, 0x96, 0x56, 0x6b, 0x93, 0x2b, 0x9a,
        0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10, 0x00, 0x00, 0x00,
        0x01, 0x44, 0x01, 0xc1, 0x71, 0xa1, 0x85, 0x44, 0x80, 0x00, 0x00, 0x01, 0x28, 0x01, 0xaf,
        0x78, 0x18, 0x52, 0x60, 0x1b, 0xee, 0x84, 0xc6, 0xbc, 0x04, 0x2d, 0x4c, 0xb6, 0x9c, 0x9f,
        0xd2, 0xf3, 0x95, 0x76, 0xab, 0xd5, 0x7a, 0x08, 0x18, 0x86, 0xba, 0x9f, 0xac, 0x5d, 0x1f,
        0x43, 0x92, 0x6e, 0xdd, 0x91, 0x10,
    ];
    let (session, ids) = stream(FILTERED);
    let DecodeState::Ready(frame) = HybridVideoDecoder::new().decode_frame(&session, ids[0]) else {
        panic!("missing IDR picture")
    };
    let map = frame.hevc_blocks().unwrap();
    // FFmpeg trace_headers reports PPS beta/2 = -2 and tc/2 = 1. Each
    // internal CTU edge has an intra neighbour, the picture edges have none.
    for (x, y, left_bs, top_bs) in [(0, 0, 0, 0), (32, 0, 2, 0), (0, 32, 0, 2), (32, 32, 2, 2)] {
        let filters = map.at(x, y).unwrap().filters;
        let probe = frame.blocks.as_ref().unwrap().at(x, y).unwrap();
        assert_eq!(probe.cell, map.at(x, y).unwrap().cell);
        assert!(matches!(
            probe.details, analyzer_decode::BlockDetails::Hevc { filters: actual, .. } if actual == filters
        ));
        assert!(!filters.bypass);
        assert_eq!(
            filters.deblock,
            Some(HevcDeblock {
                left_bs,
                top_bs,
                beta_offset_div2: -2,
                tc_offset_div2: 1,
            })
        );
        let luma = if (x, y) == (32, 32) {
            HevcSao::Band {
                start: 10,
                offsets: [0, 0, -1, 1],
            }
        } else {
            HevcSao::Band {
                start: 12,
                offsets: [0, 1, 0, 1],
            }
        };
        assert_eq!(filters.sao, [luma, HevcSao::Off, HevcSao::Off]);
    }
    // FFmpeg's reconstructed luma on the two sides of the SAO change.
    assert_eq!(frame.y_plane[32], 103);
    assert_eq!(frame.y_plane[32 * 64 + 32], 102);
}

#[test]
fn multislice_b_pictures_match_the_selected_access_unit_after_seeks() {
    let (session, ids) = stream(OPEN_GOP);
    assert_eq!(ids.len(), POCS.len());
    let mut decoder = HybridVideoDecoder::new();
    // Start cold on RASL after the CRA, then seek across and within GOPs.
    for i in [6, 8, 2, 5, 7, 9].into_iter().chain(0..ids.len()) {
        check_picture(&mut decoder, &session, ids[i], POCS[i]);
    }
}

#[test]
fn starting_at_cra_skips_rasl_but_keeps_trailing_pictures_decodable() {
    // The second VPS/SPS/PPS starts at byte 260, immediately before the CRA.
    let (session, ids) = stream(&OPEN_GOP[260..]);
    assert_eq!(ids.len(), 5);
    let mut decoder = HybridVideoDecoder::new();
    check_picture(&mut decoder, &session, ids[0], 8);
    for &id in &ids[1..4] {
        assert!(session.picture_references(id).unwrap().skipped_rasl());
        assert!(matches!(
            decoder.decode_frame(&session, id),
            DecodeState::Undecodable { .. }
        ));
    }
    check_picture(&mut decoder, &session, ids[4], 9);
}

#[test]
fn interrupted_replay_can_restart_without_carrying_partial_picture_state() {
    let (session, ids) = stream(OPEN_GOP);
    let mut decoder = HybridVideoDecoder::new();
    check_picture(&mut decoder, &session, ids[0], 0);
    let mut steps = 0;
    let result = decoder.decode_cancellable(&session, ids[4], || {
        steps += 1;
        steps >= 3
    });
    assert!(matches!(result, DecodeState::Undecodable { .. }));
    check_picture(&mut decoder, &session, ids[4], POCS[4]);
}

#[test]
fn enhanced_flv_seeks_use_the_active_config_and_normalize_high_depth_planes() {
    // Two FFmpeg/libx265 IDRs with hvcC records reusing the same parameter IDs.
    // Two-byte NAL lengths. FFmpeg rawvideo Y/Cb/Cr values are constant across
    // each plane: 403/257/733 at 10 bits, then 161/80/163 at 8 bits.
    let session = AnalysisSession::from_bytes(
        "config-change.flv",
        Bytes::from_static(include_bytes!("config-change.flv")),
        None,
    )
    .unwrap();
    let mut decoder = HybridVideoDecoder::new();
    for (index, width, depth, y, u, v) in [
        (3, 80, 8, 161, 80, 163),
        (1, 64, 10, 100, 64, 183),
        (3, 80, 8, 161, 80, 163),
    ] {
        let decoded = decoder.decode_frame(&session, FrameId(index));
        let DecodeState::Ready(frame) = decoded else {
            panic!("frame #{index}: {decoded:?}")
        };
        assert_eq!(
            (frame.width, frame.height, frame.source_bit_depth),
            (width, 64, depth)
        );
        assert_eq!(frame.y_plane, vec![y; width as usize * 64]);
        assert_eq!(frame.u_plane, vec![u; width as usize * 16]);
        assert_eq!(frame.v_plane, vec![v; width as usize * 16]);
        let sample = frame.probe_pixel(width - 1, 63).unwrap();
        assert_eq!((sample.luma_y, sample.chroma_u, sample.chroma_v), (y, u, v));
        let trace = HybridVideoDecoder::new()
            .trace_prediction(&session, FrameId(index), &frame, (width - 1, 63), || false)
            .unwrap();
        assert!(matches!(trace.unit.decision, Decision::Intra { .. }));
        let area = trace.visible_partition();
        assert_eq!((area.x + area.width, area.y + area.height), (width, 64));
    }
}

#[test]
fn absent_references_and_truncated_slices_never_reuse_an_earlier_picture() {
    let (session, ids) = stream(OPEN_GOP);
    let mut decoder = HybridVideoDecoder::new();
    let mut gap = OPEN_GOP.to_vec();
    gap.drain(session.frame(ids[1]).unwrap().byte_range.clone());
    let incomplete = AnalysisSession::from_source(
        ByteSource::from_bytes("gap.h265", gap.into()),
        InputFormat::AnnexBHevc,
    )
    .unwrap();
    let b = incomplete
        .frames
        .iter()
        .find(|f| {
            incomplete
                .picture_references(f.id)
                .is_some_and(|p| p.missing_slot_count() > 0)
        })
        .unwrap();
    let DecodeState::Undecodable { missing_prereq, .. } = decoder.decode_frame(&incomplete, b.id)
    else {
        panic!("a missing prediction reference must prevent decoding");
    };
    // A previously decoded picture cannot supply a missing slot on replay.
    let good = decoder.decode_frame(&session, ids[2]);
    let error = decoder
        .trace_prediction(&incomplete, b.id, good.frame().unwrap(), (1, 2), || false)
        .unwrap_err();
    assert_eq!(error, missing_prereq);

    let first_slice = session.picture_references(ids[1]).unwrap().slices[0].sub_unit_id;
    let end = session.sub_unit(first_slice).unwrap().byte_range.start + 3;
    let (truncated, partial_ids) = stream(&OPEN_GOP[..end]);
    check_picture(&mut decoder, &truncated, partial_ids[0], 0);
    assert!(matches!(
        decoder.decode_frame(&truncated, partial_ids[1]),
        DecodeState::Undecodable { .. }
    ));
    check_picture(&mut decoder, &session, ids[1], 4);
}

#[test]
fn complete_first_slice_is_not_a_complete_picture() {
    let (full, ids) = stream(OPEN_GOP);
    let slice = full.picture_references(ids[0]).unwrap().slices[0].sub_unit_id;
    let end = full.sub_unit(slice).unwrap().byte_range.end;
    let (partial, ids) = stream(&OPEN_GOP[..end]);
    // No malformed NAL or missing reference warns the header parser here.
    assert_eq!(partial.picture_references(ids[0]).unwrap().slices.len(), 1);
    let DecodeState::Undecodable { missing_prereq, .. } =
        HybridVideoDecoder::new().decode_frame(&partial, ids[0])
    else {
        panic!("a lost second slice must not produce a padded preview");
    };
    assert!(
        missing_prereq.contains("Missing CTU at raster address 3"),
        "{missing_prereq}"
    );
}

#[test]
fn trace_asymmetric_prediction_distinguishes_the_two_units_in_one_cu() {
    let (session, ids) = stream(SPLIT);
    let state = HybridVideoDecoder::new().decode_frame(&session, ids[1]);
    let frame = state.frame().unwrap();
    let mut replay = HybridVideoDecoder::new();
    let first = replay
        .trace_prediction(&session, ids[1], frame, (10, 11), || false)
        .unwrap();
    let second = replay
        .trace_prediction(&session, ids[1], frame, (10, 12), || false)
        .unwrap();
    assert_eq!(first.block.unit, second.block.unit);
    assert_eq!(first.unit.partition, "2N×nD");
    assert_eq!((first.unit.index, second.unit.index), (0, 1));
    assert_eq!((first.unit.rect.height, second.unit.rect.height), (12, 4));
    assert_eq!(second.unit.rect.y, 12);
    let Decision::Amvp([Some(p), None]) = second.unit.decision else {
        panic!("AMVP")
    };
    assert_eq!(
        p.candidates,
        [
            (CandidateOrigin::Spatial("B1"), [-16, -8]),
            (CandidateOrigin::Zero, [0, 0])
        ]
    );
    assert_eq!(p.selected, 1);
    assert_eq!(p.difference, [16, 0]);
}

#[test]
fn trace_temporal_merge_records_selected_and_unused_scaled_candidates() {
    let (session, ids) = stream(TEMPORAL);
    let state = HybridVideoDecoder::new().decode_frame(&session, ids[2]);
    let frame = state.frame().unwrap();
    let mut replay = HybridVideoDecoder::new();
    for point in [(0, 0), (32, 32)] {
        let unit = replay
            .trace_prediction(&session, ids[2], frame, point, || false)
            .unwrap()
            .unit;
        let Decision::Merge {
            candidates,
            selected,
            ..
        } = unit.decision
        else {
            panic!("merge")
        };
        let temporal = candidates
            .iter()
            .position(|c| c.origin == CandidateOrigin::Temporal)
            .unwrap();
        assert_eq!(temporal == selected, point == (0, 0));
        assert_eq!(unit.collocated.len(), 2);
        for (list, sign) in [(0, 1), (1, -1)] {
            let c = unit.collocated[list];
            assert_eq!((c.list, c.index), (1, 0));
            assert_eq!(
                c.motion,
                Some((
                    0,
                    MotionVector {
                        dx: -32,
                        dy: -16,
                        ref_idx: 0
                    }
                ))
            );
            assert_eq!(
                c.scaling,
                Some(TemporalScale {
                    td: 2,
                    tb: sign,
                    factor: 128 * sign
                })
            );
            let mv = candidates[temporal].motion[list].unwrap();
            assert_eq!(c.predictor, Some((list, [mv.dx, mv.dy])));
        }
        assert_eq!(unit.motion[1].is_some(), point == (0, 0));
    }
}

#[test]
fn trace_explicit_weight_matches_the_luma_change_in_a_skipped_unit() {
    let (session, ids) = stream(WEIGHTED);
    let mut primary = HybridVideoDecoder::new();
    let reference = primary.decode_frame(&session, ids[0]);
    let state = primary.decode_frame(&session, ids[1]);
    let frame = state.frame().unwrap();
    let trace = HybridVideoDecoder::new()
        .trace_prediction(&session, ids[1], frame, (32, 32), || false)
        .unwrap();
    assert_eq!(trace.block.mode, Prediction::Skip);
    let Weighting::Explicit([Some([y, cb, cr]), None]) = trace.unit.weighting else {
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
        frame.y_plane[index],
        reference.frame().unwrap().y_plane[index] + 20
    );
}

#[test]
fn trace_translation_preserves_amvp_merge_slots_and_intra_mode_after_seeks() {
    let (session, ids) = stream(TRANSLATION);
    let mut primary = HybridVideoDecoder::new();
    let mut replay = HybridVideoDecoder::new();
    for (i, point) in [
        (0, (0, 0)),
        (1, (0, 0)),
        (1, (32, 32)),
        (2, (32, 32)),
        (0, (23, 19)),
    ] {
        let state = primary.decode_frame(&session, ids[i]);
        let frame = state.frame().unwrap();
        let trace = replay
            .trace_prediction(&session, ids[i], frame, point, || false)
            .unwrap();
        assert_eq!(trace.visible, point);
        assert_eq!(trace.unit.motion, trace.block.motion);
        match (i, point, trace.unit.decision) {
            (
                0,
                _,
                Decision::Intra {
                    mode,
                    most_probable,
                    ..
                },
            ) => {
                assert_eq!(most_probable.len(), 3);
                assert_eq!(
                    Some(mode),
                    frame
                        .hevc_blocks()
                        .unwrap()
                        .at(point.0, point.1)
                        .unwrap()
                        .intra_mode
                );
            }
            (1, (0, 0), Decision::Amvp([Some(mvp), None])) => {
                assert_eq!(mvp.candidates[mvp.selected].1, [0, 0]);
                assert_eq!(mvp.difference, [-16, -8]);
            }
            (
                1 | 2,
                (32, 32),
                Decision::Merge {
                    selected,
                    candidates,
                    ..
                },
            ) => {
                assert_eq!(trace.block.mode, Prediction::Skip);
                assert_eq!(candidates[selected].motion, trace.unit.motion);
                assert_eq!(trace.unit.motion[0].unwrap().ref_idx as usize, i - 1);
                assert!((1..=5).contains(&candidates.len()));
            }
            other => panic!("unexpected prediction {other:?}"),
        }
    }
}

#[test]
fn trace_open_gop_follows_the_selected_segment_and_rejects_inconsistent_replay() {
    let (session, ids) = stream(OPEN_GOP);
    let mut primary = HybridVideoDecoder::new();
    let mut replay = HybridVideoDecoder::new();
    for &id in &ids {
        let state = primary.decode_frame(&session, id);
        let frame = state.frame().unwrap();
        for (index, point) in [(0, (1, 2)), (1, (93, 61))] {
            let trace = replay
                .trace_prediction(&session, id, frame, point, || false)
                .unwrap();
            assert_eq!(
                trace.slice,
                session.picture_references(id).unwrap().slices[index].sub_unit_id
            );
            assert_eq!(trace.unit.motion, trace.block.motion);
        }
    }
    let mut image = primary
        .decode_frame(&session, ids[6])
        .frame()
        .unwrap()
        .clone();
    assert!(
        replay
            .trace_prediction(&session, ids[6], &image, (0, 0), || true)
            .is_err()
    );
    assert!(
        replay
            .trace_prediction(&session, ids[6], &image, (94, 61), || false)
            .is_err()
    );
    image.y_plane[0] ^= 1;
    assert!(
        replay
            .trace_prediction(&session, ids[6], &image, (0, 0), || false)
            .unwrap_err()
            .contains("disagrees")
    );
    image.y_plane[0] ^= 1;
    let recovered = replay
        .trace_prediction(&session, ids[6], &image, (0, 0), || false)
        .unwrap();
    assert!(recovered.unit.motion.iter().all(Option::is_some));
}

#[test]
fn decoded_cu_quantizers_and_motion_match_x265_analysis() {
    // x265 analysis-save level 10 reports sixteen 16×16 CUs on POC 1,
    // all using the same L0 vector, including skips.
    let (session, ids) = stream(TRANSLATION);
    let mut decoder = HybridVideoDecoder::new();
    let DecodeState::Ready(predicted) = decoder.decode_frame(&session, ids[1]) else {
        panic!("missing P picture")
    };
    let DecodeState::Ready(intra) = decoder.decode_frame(&session, ids[0]) else {
        panic!("missing IDR picture")
    };
    let first = intra.hevc_blocks().unwrap();
    let origin = first.at(0, 0).unwrap();
    assert_eq!((origin.mode, origin.cu_size), (Prediction::Intra, 8));
    assert_eq!(origin.motion, [None; 2]);
    assert_eq!(origin.slice_qp_y, 29);
    assert_eq!((origin.qp_y, first.at(16, 16).unwrap().qp_y), (21, 26));

    let second = predicted.hevc_blocks().unwrap();
    let references = session.picture_references(ids[1]).unwrap();
    for y in (0..64).step_by(16) {
        for x in (0..64).step_by(16) {
            let block = second.at(x, y).unwrap();
            assert_eq!(
                block.cu,
                BlockRect {
                    x,
                    y,
                    width: 16,
                    height: 16
                }
            );
            assert_eq!(
                block.mode,
                if (x, y) == (0, 0) {
                    Prediction::Inter
                } else {
                    Prediction::Skip
                }
            );
            assert_eq!(block.intra_mode, None);
            let [Some(mv), None] = block.motion else {
                panic!("expected only L0 at ({x}, {y})")
            };
            assert_eq!(
                mv,
                MotionVector {
                    dx: -16,
                    dy: -8,
                    ref_idx: 0
                }
            );
            let slice = &references.slices[block.slice_index];
            assert_eq!(slice.lists[0][usize::from(mv.ref_idx)], Some(ids[0]));
        }
    }

    let DecodeState::Ready(thumbnail) = decoder.decode_thumbnail(&session, ids[1], || false) else {
        panic!("missing thumbnail")
    };
    assert!(thumbnail.blocks.is_none());
    assert_eq!(thumbnail.y_plane, predicted.y_plane);
    assert_eq!(thumbnail.u_plane, predicted.u_plane);
    assert_eq!(thumbnail.v_plane, predicted.v_plane);

    // FFmpeg reconstructs an exact translation throughout the overlap.
    for y in 2..64 {
        let src = (y - 2) * 64;
        assert_eq!(
            &predicted.y_plane[y * 64 + 4..(y + 1) * 64],
            &intra.y_plane[src..src + 60]
        );
    }
}

#[test]
fn luma_modes_match_x265_analysis_and_coded_flags_follow_prediction() {
    let (session, ids) = stream(TRANSLATION);
    let DecodeState::Ready(frame) = HybridVideoDecoder::new().decode_frame(&session, ids[0]) else {
        panic!("missing IDR picture")
    };
    let map = frame.hevc_blocks().unwrap();
    // x265 analysis-save level 10, intraData.modes in CTU Z-scan order.
    // The encoder produced byte-identical VCL NALs for all three pictures.
    for (x, y, mode) in [(0, 0, 0), (16, 0, 1), (16, 8, 7), (32, 8, 10), (8, 16, 26)] {
        let block = map.at(x, y).unwrap();
        assert_eq!(block.intra_mode, Some(mode), "at ({x}, {y})");
        assert_eq!((block.cell.x, block.cell.y), (x, y));
        assert_eq!((block.cell.width, block.cell.height), (4, 4));
        assert_eq!(map.at(x + 3, y + 3).unwrap(), block);
    }
    // The first planar block starts with unavailable neighbours (128) and
    // reconstructs to 64. Its right neighbour predicts the same 64 exactly.
    assert_eq!(map.at(0, 0).unwrap().luma_cbf, Some(true));
    assert_eq!(map.at(8, 0).unwrap().luma_cbf, Some(false));
}

#[test]
fn skipped_cus_can_select_the_second_reference() {
    let (session, ids) = stream(TRANSLATION);
    let DecodeState::Ready(frame) = HybridVideoDecoder::new().decode_frame(&session, ids[2]) else {
        panic!("missing second P picture")
    };
    let blocks = frame.hevc_blocks().unwrap();
    let references = session.picture_references(ids[2]).unwrap();
    // x265 reuses the original texture with L0[1] on all four CUs.
    for (x, y) in [(0, 0), (32, 0), (0, 32), (32, 32)] {
        let block = blocks.at(x, y).unwrap();
        assert_eq!((block.mode, block.cu_size), (Prediction::Skip, 32));
        assert_eq!((block.intra_mode, block.luma_cbf), (None, Some(false)));
        let [Some(mv), None] = block.motion else {
            panic!("expected only L0 at ({x}, {y})")
        };
        assert_eq!((mv.ref_idx, mv.dx, mv.dy), (1, 0, 0));
        let slice = &references.slices[block.slice_index];
        assert_eq!(slice.lists[0][usize::from(mv.ref_idx)], Some(ids[0]));
    }
}

#[test]
fn sequential_cra_rasl_and_trailing_pictures_reuse_the_previous_gop() {
    let (session, ids) = stream(OPEN_GOP);
    let mut decoder = HybridVideoDecoder::new();
    check_picture(&mut decoder, &session, ids[4], POCS[4]);
    check_picture(&mut decoder, &session, ids[5], POCS[5]);
    // Count cancellation checkpoints to distinguish a single access unit
    // from a replay of the prefix without relying on wall-clock timing.
    for &id in &ids[6..] {
        let mut visits = 0;
        let stepped = decoder.decode_cancellable(&session, id, || {
            visits += 1;
            false
        });
        let mut cold_visits = 0;
        let fresh = HybridVideoDecoder::new().decode_cancellable(&session, id, || {
            cold_visits += 1;
            false
        });
        assert!(visits < cold_visits, "frame {id:?} redecoded the GOP");
        assert_eq!(stepped.frame().unwrap(), fresh.frame().unwrap());
    }
}
