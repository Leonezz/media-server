use analyzer_core::{AnalysisSession, ByteSource, FrameId, FrameKind, InputFormat, SliceKind};
use analyzer_decode::{
    BlockDetails, BlockRect, DecodeState, DecodedVideoFrame, HybridVideoDecoder, MotionVector,
    Prediction, VideoDecoder,
};
use codec_h264::reconstruct::{AccessUnit, Preview, Reconstructor};
use tokio_util::bytes::{BufMut, Bytes, BytesMut};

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

fn stream(bytes: &'static [u8]) -> (AnalysisSession, [FrameId; 3]) {
    let source = ByteSource::from_bytes("sample.h264", Bytes::from_static(bytes));
    let session = AnalysisSession::from_source(source, InputFormat::AnnexBH264).unwrap();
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
fn cabac_b_skip_uses_both_references_and_clips_the_last_macroblock() {
    let (session, [idr, p, b]) = stream(CABAC);
    let mut decoder = HybridVideoDecoder::new();
    // Seek directly to B, then replay in decode order. FFmpeg's trace_headers
    // and -debug qp+mb_type agree on the POC, SliceQPY and all twelve MBs.
    for (id, poc, y, qp) in [
        (b, 2, 96, 26),
        (idr, 0, 16, 21),
        (p, 4, 176, 24),
        (b, 2, 96, 26),
    ] {
        let frame = ready(decoder.decode_frame(&session, id));
        assert_eq!((frame.width, frame.height), (62, 46));
        assert_eq!(frame.y_plane, vec![y; 62 * 46]);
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
        assert!(blocks.at(62, 0).is_none());
        assert!(blocks.at(0, 46).is_none());

        for row in 0..3 {
            for col in 0..4 {
                let block = blocks.at(col * 16, row * 16).unwrap();
                assert_eq!(block.address, row * 4 + col);
                assert_eq!(block.slice_index, 0);
                assert_eq!((block.qp_y, block.slice_qp_y), (qp, qp));
                assert_eq!(
                    block.details,
                    BlockDetails::Avc {
                        cabac: true,
                        cbp: Some(0),
                        transform_8x8: None,
                    }
                );
                if id == b {
                    // FFmpeg +export_mvs reports both a past and a future vector
                    // for each of these MBs, even though neither moves.
                    let still = MotionVector {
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
    let mut decoder = HybridVideoDecoder::new();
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
            assert_eq!(
                block.details,
                BlockDetails::Avc {
                    cabac: false,
                    cbp: None,
                    transform_8x8: None,
                }
            );
            assert_eq!(
                block.mode,
                if x < 16 || y < 16 {
                    Prediction::Inter
                } else {
                    Prediction::Skip
                }
            );
            let mv = MotionVector {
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
            &frame.y_plane[y * 64 + 4..(y + 1) * 64],
            &first.y_plane[src..src + 60]
        );
    }
}

#[test]
fn unsupported_multi_slice_idr_keeps_pixels_and_drops_previous_blocks() {
    let (session, [_, p, multi]) = stream(CAVLC);
    let mut decoder = HybridVideoDecoder::new();
    assert!(ready(decoder.decode_frame(&session, p)).blocks.is_some());
    assert_eq!(session.picture_references(multi).unwrap().slices.len(), 2);
    let frame = ready(decoder.decode_frame(&session, multi));
    assert_eq!((frame.width, frame.height), (64, 64));
    assert_eq!(frame.y_plane[..32 * 64], [80; 32 * 64]);
    assert_eq!(frame.y_plane[32 * 64..], [160; 32 * 64]);
    assert!(frame.blocks.is_none());
    assert!(frame.block_error.is_some_and(|e| !e.is_empty()));
    assert!(ready(decoder.decode_frame(&session, p)).blocks.is_some());
}

#[test]
fn a_missing_second_slice_cannot_seed_the_reference_buffer() {
    let (session, [_, _, multi]) = stream(CAVLC);
    let picture = session.picture_references(multi).unwrap();
    // The first slice is a complete RBSP, but covers just two of four MB rows.
    // Even an intermediate reference must have complete slice coverage.
    let slice = &picture.slices[0];
    let unit = session.sub_unit(slice.sub_unit_id).unwrap();
    let partial = AccessUnit {
        id: multi.0,
        prediction_poc: picture.poc,
        parameters: session.avc_decoder_parameters(multi).unwrap(),
        nal: &CAVLC[unit.byte_range.clone()],
        lists: Default::default(),
    };
    let preview = Preview {
        width: 64,
        height: 64,
        planes: [&[80; 4096], &[128; 1024], &[128; 1024]],
        strides: [64, 32, 32],
    };
    let error = Reconstructor::default()
        .decode(partial, preview, false)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("incomplete AVC macroblock coverage"),
        "{error}"
    );
}

#[test]
fn thumbnail_skips_the_map_without_changing_b_frame_pixels() {
    let (session, [_, p, b]) = stream(CABAC);
    let mut decoder = HybridVideoDecoder::new();
    let thumbnail = ready(decoder.decode_thumbnail(&session, b, || false));
    assert!(thumbnail.blocks.is_none());
    assert_eq!(thumbnail.block_error, None);
    // Switching back to inspection must populate the missing reference state.
    let _ = ready(decoder.decode_thumbnail(&session, p, || false));
    let frame = ready(decoder.decode_frame(&session, b));
    assert!(frame.blocks.is_some(), "{:?}", frame.block_error);
    assert_eq!(thumbnail.y_plane, frame.y_plane);
    assert_eq!(thumbnail.u_plane, frame.u_plane);
    assert_eq!(thumbnail.v_plane, frame.v_plane);
}

#[test]
fn a_one_sample_chroma_difference_rejects_a_replayed_reference() {
    let (session, [idr, _, _]) = stream(CABAC);
    let picture = session.picture_references(idr).unwrap();
    let unit = session.sub_unit(picture.slices[0].sub_unit_id).unwrap();
    let input = || AccessUnit {
        id: idr.0,
        prediction_poc: picture.poc,
        parameters: session.avc_decoder_parameters(idr).unwrap(),
        nal: &CABAC[unit.byte_range.clone()],
        lists: Default::default(),
    };
    // A cropped 62×46 IDR. Padding is unrelated to the visible image.
    let mut chroma = [128; 32 * 23];
    chroma[31] = 0;
    let mut decoder = Reconstructor::default();
    for mismatch in [true, false] {
        chroma[22 * 32 + 30] = if mismatch { 127 } else { 128 };
        let preview = Preview {
            width: 62,
            height: 46,
            strides: [64, 32, 32],
            planes: [&[16; 64 * 46], &[128; 32 * 23], &chroma],
        };
        let result = decoder.decode(input(), preview, false);
        if mismatch {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("differs from the preview")
            );
        } else {
            assert_eq!(result.unwrap(), None);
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
    let expected = ready(HybridVideoDecoder::new().decode_frame(&original, p));
    let check = |session: &AnalysisSession| {
        let last = session.frames.last().unwrap().id;
        let key = session.nearest_keyframe_before(last).unwrap();
        let mut decoder = HybridVideoDecoder::new();
        for id in [last, key, last] {
            let actual = ready(decoder.decode_frame(session, id));
            assert!(actual.avc_blocks().is_some(), "{:?}", actual.block_error);
            if id == last {
                assert_eq!(actual.y_plane, expected.y_plane);
                assert_eq!(actual.blocks, expected.blocks);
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
        let session = AnalysisSession::from_source(
            ByteSource::from_bytes("switch.h264", bytes.into()),
            InputFormat::AnnexBH264,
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
    let mut flv = BytesMut::from(&b"FLV\x01\x01\0\0\0\x09\0\0\0\0"[..]);
    let tags = [
        config(pps0),
        picture(0x17, idr),
        config(pps1),
        picture(0x27, p1),
    ];
    for (i, tag) in tags.iter().enumerate() {
        flv.put_u8(9);
        flv.put_uint(tag.len() as u64, 3);
        flv.put_uint(i as u64 * 33, 3);
        flv.put_u32(0);
        flv.extend_from_slice(tag);
        flv.put_u32(tag.len() as u32 + 11);
    }
    let mut session = AnalysisSession::from_bytes("switch.flv", flv.freeze(), None).unwrap();
    session.frames[2].sub_units.truncate(1);
    check(&session);
}

#[test]
fn damaged_target_never_advances_the_prediction_cursor() {
    let (mut session, [_, p, b]) = stream(CABAC);
    session.frames[p.0 as usize].is_corrupted = true;
    let mut decoder = HybridVideoDecoder::new();
    assert!(matches!(
        decoder.decode_frame(&session, p),
        DecodeState::CorruptedBestEffort { .. }
    ));
    // A cold seek skips the damaged P. A stale cursor would decode just B.
    let mut visits = 0;
    let _ = decoder.decode_cancellable(&session, b, || {
        visits += 1;
        false
    });
    assert_eq!(visits, 3);
}

#[test]
fn missing_avc_configuration_reports_the_specific_prerequisite() {
    let (session, [idr, _, _]) = stream(CABAC);
    let offset = session.frame(idr).unwrap().byte_range.start;
    let bare = AnalysisSession::from_source(
        ByteSource::from_bytes("bare.h264", Bytes::from_static(&CABAC[offset..])),
        InputFormat::AnnexBH264,
    )
    .unwrap();
    let DecodeState::Undecodable { missing_prereq, .. } =
        HybridVideoDecoder::new().decode_frame(&bare, FrameId(0))
    else {
        panic!("an IDR alone has no parameter sets")
    };
    assert!(missing_prereq.contains("SPS or PPS"), "{missing_prereq}");
}
