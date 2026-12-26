mod common;

use analyzer_core::{AnalysisSession, ByteSource, FrameId, FrameKind};
use analyzer_decode::CodecBlocks;
use analyzer_decode::{
    BlockRect, BoundaryStrengths, DecodeState, LoopFilters, MotionVector, Prediction,
    SampleAdaptiveOffset, VideoDecoder,
};
use analyzer_inputs::DecoderParameters;
use analyzer_playback::dependencies::{InputKind, Link, Observation, ReadRole, Stage};
use analyzer_playback::prediction::{
    CandidateOrigin, Decision, PredictionTrace, TemporalScale, Weight, Weighting,
};
use analyzer_playback::reconstruction::{
    Component, FilterSettings, Reconstruction, ResidualSource, SaoMerge, Scan, TransformKind,
};
use codec_hevc::decode::{AccessUnit, Capture, DecodedPicture, Decoder, Segment};
use tokio_util::bytes::Bytes;
use wire_codec::{BitCoding, BitHit, BitPos, InspectFocus, SyntaxValue};
use yams_diagnostics::{DiagnosticReport, Value, find_source};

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

fn stream(bytes: impl Into<Bytes>) -> (AnalysisSession, Vec<FrameId>) {
    let source = ByteSource::from_bytes("sample.h265", bytes.into());
    let session =
        analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
            .unwrap();
    let pictures = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    (session, pictures)
}

fn check_picture(
    decoder: &mut analyzer_playback::VideoCursor,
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
    assert_eq!((frame.width(), frame.height()), (94, 62));
    assert_eq!(frame.source_bit_depth(), 8);

    // trace_headers gives the same SliceQpY on both segments. These PPSs
    // disable CU deltas, so every CU must carry that value, even after seeks.
    const QP_BY_POC: [i8; 10] = [21, 26, 25, 26, 24, 26, 25, 26, 21, 24];
    let blocks = frame
        .motion_blocks::<analyzer_decode::HevcBlockMap>()
        .unwrap();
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
            assert_eq!(block.filters, LoopFilters::default());
            // x265 analysis-save reports every B CU as a 32×32 bi-predicted
            // skip. Zero displacement still selects both lists, even on RASLs.
            if matches!(poc, 1..=3 | 5..=7) {
                let still = MotionVector {
                    field: None,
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
    assert_eq!(frame.planes.samples(Component::Y).len(), 94 * 62);
    for (i, &y) in frame.planes.as_u8().unwrap()[0].iter().enumerate() {
        let expected = 20 + 15 * poc + 32 * u8::from(i % 94 >= 48) + 15 * u8::from(i / 94 >= 32);
        assert_eq!(y, expected, "POC {poc}, luma sample {i}");
    }
    for (channel, plane, value) in [
        ("U", &frame.planes.as_u8().unwrap()[1], 70 + 6 * poc),
        ("V", &frame.planes.as_u8().unwrap()[2], 180 - 9 * poc),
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
    let DecodeState::Ready(frame) = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[0])
    else {
        panic!("missing IDR picture")
    };
    let map = frame
        .motion_blocks::<analyzer_decode::HevcBlockMap>()
        .unwrap();
    // FFmpeg trace_headers reports PPS beta/2 = -2 and tc/2 = 1. Each
    // internal CTU edge has an intra neighbour, the picture edges have none.
    for (x, y, left_bs, top_bs) in [(0, 0, 0, 0), (32, 0, 2, 0), (0, 32, 0, 2), (32, 32, 2, 2)] {
        let filters = map.at(x, y).unwrap().filters;
        let probe = frame.blocks.as_ref().unwrap().at(x, y).unwrap();
        assert_eq!(probe.cell, map.at(x, y).unwrap().cell);
        assert_eq!(probe.evidence.filters, Some(filters));
        assert!(!filters.bypass);
        assert_eq!(
            filters.deblock,
            Some(BoundaryStrengths {
                left_bs,
                top_bs,
                beta_offset_div2: -2,
                tc_offset_div2: 1,
            })
        );
        let luma = if (x, y) == (32, 32) {
            SampleAdaptiveOffset::Band {
                start: 10,
                offsets: [0, 0, -1, 1],
            }
        } else {
            SampleAdaptiveOffset::Band {
                start: 12,
                offsets: [0, 1, 0, 1],
            }
        };
        assert_eq!(
            filters.sao,
            [luma, SampleAdaptiveOffset::Off, SampleAdaptiveOffset::Off]
        );
    }
    // FFmpeg's reconstructed luma on the two sides of the SAO change.
    assert_eq!(frame.planes.as_u8().unwrap()[0][32], 103);
    assert_eq!(frame.planes.as_u8().unwrap()[0][32 * 64 + 32], 102);
    let mut replay = analyzer_decode::playback().video();
    // Cancel the one-slice IDR after deblocking. The next seek must not
    // inherit partially filtered planes or a masked set of CTU flags.
    let mut polls = 0;
    let cancelled = replay.trace_prediction(&session, ids[0], &frame, (32, 32), || {
        polls += 1;
        polls >= 4
    });
    let cancelled = cancelled.unwrap_err();
    assert!(cancelled.to_string().contains("cancelled"));
    assert_eq!(
        DiagnosticReport::capture(&cancelled).code(),
        "video.cancelled"
    );
    for (point, merge, expected) in [
        ((32, 0), Some(SaoMerge::Left(0)), [101, 103, 103]),
        ((0, 32), Some(SaoMerge::Above(0)), [101, 101, 101]),
        ((32, 32), None, [101, 103, 102]),
        ((3, 0), None, [105, 105, 106]),
    ] {
        let trace = replay
            .trace_prediction(&session, ids[0], &frame, point, || false)
            .unwrap();
        for plane in &trace.inputs.planes {
            assert_eq!(plane.issue, None, "filter inputs at {point:?}");
        }
        if point == (32, 32) {
            let groups = &trace.inputs.planes[0].groups;
            let edge = groups
                .iter()
                .find(|g| matches!(g.kind, InputKind::Deblock { vertical: true, .. }))
                .unwrap();
            assert_eq!(edge.reads.len(), 32);
            assert_eq!((edge.reads[4].at, edge.reads[4].value), (point, 101));
            for (stage, value, n_edges) in [
                (Stage::PreFilter, 101, 0),
                (Stage::BeforeEdge(0), 101, 0),
                (Stage::BeforeEdge(1), 103, 1),
                (Stage::Deblocked, 103, 2),
                (Stage::Output, 102, 2),
            ] {
                let node =
                    Observation::from_trace(&session, &trace, Component::Y, stage, 0).unwrap();
                assert_eq!(node.value, value);
                let mut count = 0;
                for op in &node.operations {
                    match op.kind {
                        InputKind::Deblock { order, .. } => {
                            assert_eq!(op.input_stage, Stage::BeforeEdge(order));
                            count += 1;
                        }
                        InputKind::Sao { .. } => {
                            assert_eq!(stage, Stage::Output);
                            assert_eq!(op.input_stage, Stage::Deblocked);
                        }
                        _ => continue,
                    }
                    assert_eq!(op.edges.iter().filter(|e| e.link == Link::Local).count(), 1);
                }
                assert_eq!(count, n_edges);
            }
            assert!(matches!(
                groups.last().unwrap().kind,
                InputKind::Sao {
                    before: 103,
                    after: 102,
                    ..
                }
            ));
        }
        if point == (32, 0) {
            let block = trace.reconstruction.planes[0].as_ref().unwrap();
            assert_eq!(block.pre_filter[0], 101);
            assert_eq!(block.predictor[0], 128);
            assert_eq!(block.residual[0], -27);
        }
        let filters = trace.filters.as_ref().unwrap();
        assert_eq!(
            filters.settings,
            FilterSettings::Adaptive {
                picture_deblock: true,
                picture_sao: true,
                merge
            }
        );
        let y = &filters.planes[0];
        let i = y.index_at(point).unwrap();
        assert_eq!([y.pre_filter[i], y.deblocked[i], y.output()[i]], expected);
        for chroma in &filters.planes[1..] {
            assert_eq!(chroma.deblocked, chroma.output());
        }
        assert_native_filters(FILTERED, &trace, 0xb2ee9c0138c45965);
    }
}

/// Decode without observations, then verify *every* output sample against
/// FNV-1a goldens of FFmpeg's uncropped native 4:2:0 rawvideo output. These
/// fixtures have no crop. Values above eight bits are little-endian u16.
fn plain_pictures(data: &'static [u8], goldens: &[u64]) -> Vec<DecodedPicture> {
    let (session, ids) = stream(data);
    let mut decoder = Decoder::default();
    let mut pictures = Vec::new();
    for id in ids {
        let index = session.picture_references(id).unwrap();
        let segments = index
            .slices
            .iter()
            .map(|slice| {
                let unit = session.sub_unit(slice.sub_unit_id).unwrap();
                Segment {
                    nal: session.source.slice_bytes(unit.byte_range.clone()).unwrap(),
                    sets: session.hevc_parameter_sets(unit.id).unwrap(),
                }
            })
            .collect::<Vec<_>>();
        let picture = decoder
            .decode(
                AccessUnit {
                    id: id.0,
                    segments: &segments,
                },
                Capture::default(),
                || false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(picture.picture.poc, index.poc);
        pictures.push(picture);
    }
    pictures.sort_by_key(|p| p.picture.poc);
    assert_eq!(pictures.len(), goldens.len());
    for (p, &expected) in pictures.iter().zip(goldens) {
        let bytes = if p.image.bit_depth == 8 { 1 } else { 2 };
        let mut hash = 0xcbf29ce484222325u64;
        for &value in p.image.planes.iter().flatten() {
            for &b in &value.to_le_bytes()[..bytes] {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        }
        assert_eq!(
            hash, expected,
            "native HEVC picture at POC {}",
            p.picture.poc
        );
    }
    pictures
}

fn assert_native_filters(data: &'static [u8], trace: &PredictionTrace, expected: u64) {
    assert_native_window(&plain_pictures(data, &[expected])[0], trace);
}

fn assert_native_window(picture: &DecodedPicture, trace: &PredictionTrace) {
    for (c, region) in trace.filters.as_ref().unwrap().planes.iter().enumerate() {
        let n = region.rect.width as usize;
        let x = region.rect.x as usize;
        for (dy, row) in region.output().chunks_exact(n).enumerate() {
            let start = (region.rect.y as usize + dy) * picture.image.stride(c) + x;
            assert_eq!(row, &picture.image.planes[c][start..start + n]);
        }
    }
}

#[test]
fn filtered_references_survive_cross_slice_windows_and_out_of_order_seeks() {
    // libx265 96x64 I420, Y = 100 + 3*t + 2*(x%16), Cb = Cr = 128.
    // pools=1:frame-threads=1:info=0:ctu=32:slices=2:qp=28:sao=1:deblock=1,-2:
    // weightp=0:keyint=24:scenecut=0:bframes=2:b-adapt=0:ref=1
    const MULTI: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x90, 0x09, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x30, 0x81, 0x05, 0x96, 0x56, 0x4b, 0x93, 0x2b, 0x9a,
        0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10, 0x00, 0x00, 0x00,
        0x01, 0x44, 0x01, 0xc1, 0x71, 0x82, 0x85, 0x44, 0x80, 0x00, 0x00, 0x01, 0x28, 0x01, 0xaf,
        0x78, 0x18, 0x52, 0x60, 0x1b, 0xee, 0x84, 0xc6, 0xbc, 0x04, 0x2d, 0x4c, 0xb6, 0x9c, 0x9f,
        0xd2, 0xf3, 0x95, 0x76, 0xab, 0xd5, 0x7a, 0x08, 0x18, 0x86, 0xba, 0x9f, 0xa7, 0x6a, 0x35,
        0x45, 0x23, 0x36, 0x55, 0xc4, 0x57, 0x54, 0xd0, 0xfa, 0x8a, 0x7a, 0xe0, 0x00, 0x00, 0x01,
        0x28, 0x01, 0x2d, 0xef, 0x18, 0x52, 0x60, 0x1b, 0xee, 0x84, 0xc6, 0xbc, 0x04, 0x2d, 0x4c,
        0xb6, 0x9c, 0x9f, 0xd2, 0xf3, 0x95, 0x76, 0xab, 0xd5, 0x7a, 0x08, 0x18, 0x86, 0xba, 0x9f,
        0xa7, 0x6a, 0x35, 0x45, 0x23, 0x36, 0x55, 0xc4, 0x57, 0x54, 0xd0, 0xfa, 0x8a, 0x7a, 0xe0,
        0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xd0, 0x19, 0x5f, 0x99, 0x30, 0xe6, 0x11, 0xb0, 0x72,
        0x0c, 0xb1, 0xa7, 0x61, 0x74, 0x61, 0x7a, 0x76, 0xa6, 0x78, 0xe7, 0xdf, 0xa3, 0x5c, 0x8a,
        0x78, 0x00, 0x00, 0x01, 0x02, 0x01, 0x5a, 0x03, 0x2b, 0xf3, 0x26, 0xe6, 0x11, 0xb0, 0x72,
        0x0c, 0xb1, 0xa7, 0x61, 0x74, 0x61, 0x7a, 0x76, 0xa6, 0x78, 0xe7, 0xdf, 0xa3, 0x5c, 0x8a,
        0x78, 0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xe0, 0x44, 0x97, 0xe1, 0x9b, 0x1b, 0xa6, 0xeb,
        0x06, 0xcd, 0xc8, 0xb2, 0x00, 0x00, 0x01, 0x02, 0x01, 0x5c, 0x08, 0x92, 0xfc, 0x33, 0x60,
        0x1b, 0xa6, 0xeb, 0x06, 0xcd, 0xc8, 0xb2, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0xe0, 0x24,
        0xff, 0xfa, 0x2c, 0x46, 0x95, 0x04, 0x00, 0x00, 0x01, 0x00, 0x01, 0x5c, 0x04, 0x9f, 0xff,
        0x45, 0x88, 0xc0, 0x95, 0x04,
    ];
    let (session, ids) = stream(MULTI);
    assert_eq!(ids.len(), 4);
    let display = plain_pictures(
        MULTI,
        &[
            0x23137d3bef0388a5,
            0xa18edc3b448e5025,
            0xea372a418d6884a5,
            0x35570be290342c25,
        ],
    );
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
    // The lower half belongs to the second slice. The 8×8 window reaches
    // into the other slice, whose entropy reader does not run with a probe.
    for index in [0, 1, 2, 3, 2, 0, 3] {
        let id = ids[index];
        let point = [(32, 32), (32, 32), (63, 31), (95, 63)][index];
        let state = primary.decode_frame(&session, id);
        let trace = replay
            .trace_prediction(&session, id, state.frame().unwrap(), point, || false)
            .unwrap();
        let picture = &display[[0, 3, 2, 1][index]];
        for (c, plane) in trace.inputs.planes.iter().enumerate() {
            assert_eq!(plane.issue, None, "picture {index}, component {c}");
            for input in &plane.groups {
                if let InputKind::Inter { frame, .. } = input.kind {
                    let poc = session.picture_references(frame).unwrap().poc;
                    let source = &display[poc as usize].image;
                    for r in &input.reads {
                        assert_eq!(
                            r.value,
                            source.planes[c][r.at.1 as usize * source.stride(c) + r.at.0 as usize]
                        );
                    }
                }
            }
        }
        assert_eq!(
            session.picture_references(id).unwrap().poc,
            picture.picture.poc
        );
        assert_eq!(trace.block.slice_index, usize::from(point.1 >= 32));
        assert_native_window(picture, &trace);
        if index == 2 {
            let y = &trace.filters.as_ref().unwrap().planes[0];
            let i = y.index_at(point).unwrap();
            assert_eq!(
                [y.pre_filter[i], y.deblocked[i], y.output()[i]],
                [131, 128, 130]
            );
        }
    }
}

fn pcm_idr(first_y: u8) -> (AnalysisSession, [[u8; 3]; 2]) {
    // A 32×16 IDR with two 16×16 PCM CTUs, QP 26. The second segment
    // inherits the first segment's header and updated split_cu context.
    // FFmpeg trace_headers confirms dependent_slice_segment_flag=1 at CTU 1.
    let mut data = vec![
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03,
        0x00, 0x9f, 0xa8, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0xba, 0x02, 0x40, 0x00, 0x00, 0x00,
        0x01, 0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9f, 0xa8, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x1e, 0xa0, 0x42, 0x11, 0x65, 0xba, 0xab, 0xc5, 0xdd, 0x77, 0x80, 0xb4, 0x04,
        0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x64, 0x20, 0x00, 0x00, 0x00, 0x01,
        0x44, 0x01, 0xe1, 0x71, 0x81, 0xa4, 0x80,
    ];
    let samples = [[first_y, 96, 128], [181, 145, 161]];
    for (header, [y, cb, cr]) in [
        ([0xaf, 0x86, 0x80], samples[0]),
        ([0x3c, 0x8d, 0], samples[1]),
    ] {
        data.extend([0, 0, 0, 1, 0x28, 1]);
        data.extend(header);
        if y == 0 {
            // 256 zero luma samples. The first pair follows a nonzero
            // alignment byte. Every subsequent pair requires an EPB.
            data.extend([0, 0]);
            for _ in 1..128 {
                data.extend([3, 0, 0]);
            }
        } else {
            data.extend([y; 256]);
        }
        data.extend([cb; 64]);
        data.extend([cr; 64]);
        data.extend([0xfe, 0x80]);
    }
    let session = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("pcm.h265", data.into()),
        analyzer_inputs::formats::HEVC_ANNEX_B,
    )
    .unwrap();
    (session, samples)
}

#[test]
fn dependent_segment_reuses_cabac_context_and_traces_its_own_pcm_samples() {
    let (session, samples) = pcm_idr(44);
    let id = session.frames.last().unwrap().id;
    let picture = session.picture_references(id).unwrap();
    assert_eq!(picture.slices.len(), 2);
    assert!(!picture.slices[0].dependent && picture.slices[1].dependent);
    let mut origins = Vec::new();
    for (segment, samples) in samples.iter().enumerate() {
        let unit = session
            .sub_unit(picture.slices[segment].sub_unit_id)
            .unwrap();
        let inspect = analyzer_decode::playback()
            .unit_inspector(&session, unit.id)
            .unwrap();
        let view = inspect(&session, unit, None, &mut || false).unwrap();
        assert!(view.error_message.is_none(), "{:?}", view.error_message);
        let tree = &view.tree;
        let root = format!("coding_tree_unit[{segment}].coding_unit[{}]", segment * 4);
        let cu = tree.find_by_path(&root).unwrap();
        origins.push(cu.span.start.to_wire_bits()..cu.span.end.to_wire_bits());
        let selected = tree.arithmetic_group(cu.id).unwrap();
        let page = inspect(&session, unit, Some(selected), &mut || false).unwrap();
        assert_eq!(page.tree.find_by_path(&root).unwrap().span, cu.span);
        for (index, offset, field, value) in [
            (0, 5, "pcm_sample_luma", samples[0]),
            (256, 261, "pcm_sample_chroma", samples[1]),
            (320, 325, "pcm_sample_chroma", samples[2]),
        ] {
            let node = page
                .tree
                .find_by_path(&format!("{root}.pcm_sample[{index}].{field}"))
                .unwrap();
            assert_eq!(node.coding, BitCoding::Bits(8));
            assert_eq!(node.span.byte_range(), offset..offset + 1);
            assert_eq!(node.value, SyntaxValue::UInt(u64::from(value)));
            assert_eq!(view.raw_bytes[offset], value);
            assert_eq!(
                page.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }
    let state = analyzer_decode::playback()
        .video()
        .decode_frame(&session, id);
    let frame = state.frame().unwrap();
    let mut replay = analyzer_decode::playback().video();
    for (x, slice) in [(31, 1), (15, 0), (16, 1)] {
        let trace = replay
            .trace_prediction(&session, id, frame, (x, 15), || false)
            .unwrap();
        assert_eq!(trace.block.slice_index, slice);
        assert_eq!(trace.slice, picture.slices[slice].sub_unit_id);
        assert_eq!(trace.unit.decision, Decision::Pcm);
        assert_eq!(trace.block.mode, Prediction::Pcm);
        assert_eq!(trace.block.evidence.intra_mode, None);
        assert_eq!(trace.block.evidence.luma_coded, None);
        let origin = trace.origin.as_ref().unwrap();
        assert_eq!(origin.bits, origins[slice]);
        assert_eq!(origin.resolve(&session).unwrap().id, trace.slice);
        assert_eq!(
            frame
                .blocks
                .as_ref()
                .unwrap()
                .region_at(x, 15)
                .unwrap()
                .unit,
            Some(trace.slice)
        );
        for (c, v) in samples[slice].into_iter().enumerate() {
            let block = trace.reconstruction.planes[c].as_ref().unwrap();
            assert_eq!(block.source, ResidualSource::Pcm);
            assert_eq!(
                block.pre_filter,
                vec![u16::from(v); if c == 0 { 256 } else { 64 }]
            );
            assert!(block.predictor.is_empty() && block.residual.is_empty());
            assert_eq!(trace.inputs.planes[c].issue, None);
            assert!(trace.inputs.planes[c].groups.is_empty());
        }
    }
}

#[test]
fn edge_sao_without_deblocking_preserves_native_ten_bit_chroma() {
    // 32×32 yuv420p10le libx265 IDR, ctu=32:qp=28:sao=1:no-deblock=1.
    // Each component is 4*(base + (3*x + 2*y)%24) for bases 100, 85, 165.
    const EDGE: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x98, 0x09, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x42, 0x08, 0x4d, 0x96, 0x56, 0x6b, 0x93, 0x2b, 0x9a,
        0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10, 0x00, 0x00, 0x00,
        0x01, 0x44, 0x01, 0xc1, 0x71, 0xa1, 0xa4, 0x80, 0x00, 0x00, 0x01, 0x28, 0x01, 0xaf, 0x78,
        0xa9, 0xa4, 0x8a, 0x38, 0x0c, 0x6f, 0xe0, 0x01, 0x6d, 0xaa, 0x64, 0x84, 0x5a, 0xa8, 0xf2,
        0x24, 0xae, 0x68, 0xd4, 0x6b, 0x5d, 0xee, 0x1c, 0x2b, 0xfb, 0x5b, 0x17, 0x35, 0x6a, 0x24,
        0xca, 0xbd, 0x85, 0xe5, 0x7e, 0x80, 0xda, 0x6a, 0xfa, 0x40, 0x9f, 0x3e, 0xa9, 0xa3, 0xaa,
        0xcd, 0x8e, 0x50, 0x5c, 0x8b, 0x76, 0xa5, 0xf5, 0x19, 0x41, 0x46, 0xb6, 0xe9, 0xf7, 0x65,
        0x1e, 0xd2, 0x1b, 0x32, 0x15, 0xcf, 0xdb, 0xc2, 0xa9, 0x23, 0x1d, 0x58, 0x24, 0xff, 0x07,
        0x6f, 0xc4, 0x5f, 0xff, 0xc1, 0xb6, 0x2f, 0x54, 0x15, 0xf6, 0xc9, 0x87, 0xa0, 0x27, 0x06,
        0x34, 0xbe, 0x3f, 0xfa, 0x7a, 0xb9, 0x3c, 0x8e, 0xda, 0xd8, 0x9a, 0x6f, 0xfe, 0x00, 0x49,
        0xde, 0xed, 0xc4, 0x82, 0x96, 0x9d, 0x68, 0x47, 0x91, 0x4b, 0xc5, 0xfd, 0x5d, 0x30, 0x7d,
        0x25, 0x82, 0x2d, 0xb8, 0xac, 0xf8, 0x41, 0x31, 0x42, 0xbf, 0x23, 0xba, 0xc5, 0xf9, 0xa5,
        0xbf, 0x64, 0x1d, 0xa1, 0x76, 0x21, 0x5f, 0xac, 0x82, 0x89, 0xb5, 0x4b, 0xdb,
    ];
    let trace = trace_one(EDGE, (1, 1));
    assert_eq!(trace.reconstruction.bit_depth, 10);
    assert!(matches!(trace.unit.decision, Decision::Intra { .. }));
    let sao = trace.inputs.planes[0].groups.last().unwrap();
    assert!(matches!(
        sao.kind,
        InputKind::Sao {
            before: 437,
            after: 432,
            offset: -5,
            edge_class: Some(_),
            ..
        }
    ));
    assert_eq!(sao.reads[0].value, 437);
    assert_eq!(sao.reads.len(), 3);
    assert!(
        sao.reads[1..]
            .iter()
            .all(|r| r.role == ReadRole::SaoNeighbor)
    );
    assert!(
        trace.inputs.planes[1]
            .groups
            .iter()
            .all(|g| !matches!(g.kind, InputKind::Sao { .. }))
    );
    assert_native_filters(EDGE, &trace, 0x9a7ec7f44c693063);
    let filters = trace.filters.unwrap();
    assert_eq!(
        filters.settings,
        FilterSettings::Adaptive {
            picture_deblock: false,
            picture_sao: true,
            merge: None
        }
    );
    // FFmpeg raw 10-bit output. Diagonal SAO has no neighbors at the corner.
    for (region, (before, after)) in filters
        .planes
        .iter()
        .zip([(437, 432), (363, 358), (688, 683)])
    {
        assert_eq!(region.pre_filter, region.deblocked);
        assert_eq!(region.output()[0], region.deblocked[0]);
        let i = region.index_at((1, 1)).unwrap();
        assert_eq!((region.deblocked[i], region.output()[i]), (before, after));
    }
}

#[test]
fn multislice_b_pictures_match_the_selected_access_unit_after_seeks() {
    let (session, ids) = stream(OPEN_GOP);
    assert_eq!(ids.len(), POCS.len());
    let mut decoder = analyzer_decode::playback().video();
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
    let mut decoder = analyzer_decode::playback().video();
    check_picture(&mut decoder, &session, ids[0], 8);
    for &id in &ids[1..4] {
        let picture = session.picture_references(id).unwrap();
        assert!(picture.skipped_rasl());
        let DecodeState::Undecodable { missing_prereq, .. } = decoder.decode_frame(&session, id)
        else {
            panic!("random access cannot display a RASL without the previous GOP");
        };
        assert_eq!(missing_prereq.stage(), "hevc.seek");
        for slice in &picture.slices {
            let unit = session.sub_unit(slice.sub_unit_id).unwrap();
            let inspect = analyzer_decode::playback()
                .unit_inspector(&session, unit.id)
                .unwrap();
            let view = inspect(&session, unit, None, &mut || false).unwrap();
            assert_eq!(
                view.error_message.as_deref(),
                Some(missing_prereq.summary())
            );
            assert!(view.tree.find_by_path("slice_segment_header").is_some());
            assert!(view.tree.find_by_path("slice_segment_data").is_none());
            assert_eq!(
                view.tree.root().unwrap().span.byte_range(),
                0..unit.byte_range.len()
            );
        }
    }
    check_picture(&mut decoder, &session, ids[4], 9);
}

#[test]
fn interrupted_replay_can_restart_without_carrying_partial_picture_state() {
    let (session, ids) = stream(OPEN_GOP);
    let mut decoder = analyzer_decode::playback().video();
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
    let session = analyzer_inputs::Inputs::from_bytes(
        "config-change.flv",
        Bytes::from_static(include_bytes!("config-change.flv")),
        None,
    )
    .unwrap();
    let mut decoder = analyzer_decode::playback().video();
    for (index, width, depth, y, u, v) in [
        (3, 80, 8, 161, 80, 163),
        (1, 64, 10, 403, 257, 733),
        (3, 80, 8, 161, 80, 163),
    ] {
        let decoded = decoder.decode_frame(&session, FrameId(index));
        let DecodeState::Ready(frame) = decoded else {
            panic!("frame #{index}: {decoded:?}")
        };
        assert_eq!(
            (frame.width(), frame.height(), frame.source_bit_depth()),
            (width, 64, depth)
        );
        for (c, value) in Component::ALL.into_iter().zip([y, u, v]) {
            let count = width as usize * if c == Component::Y { 64 } else { 16 };
            assert!(
                frame
                    .planes
                    .samples(c)
                    .eq(std::iter::repeat_n(value, count))
            );
        }
        let sample = frame.probe_pixel(width - 1, 63).unwrap();
        assert_eq!((sample.luma_y, sample.chroma_u, sample.chroma_v), (y, u, v));
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, FrameId(index), &frame, (width - 1, 63), || false)
            .unwrap();
        assert!(matches!(trace.unit.decision, Decision::Intra { .. }));
        let area = trace.visible_partition();
        assert_eq!((area.x + area.width, area.y + area.height), (width, 64));
        assert_eq!(trace.reconstruction.bit_depth, depth);
        for (plane, value) in trace.reconstruction.planes.into_iter().zip([y, u, v]) {
            assert!(plane.unwrap().pre_filter.iter().all(|&v| v == value));
        }
        for (region, value) in trace.filters.unwrap().planes.iter().zip([y, u, v]) {
            assert!(region.output().iter().all(|&v| v == value));
        }
    }
}

#[test]
fn absent_references_and_truncated_slices_never_reuse_an_earlier_picture() {
    let (session, ids) = stream(OPEN_GOP);
    let mut decoder = analyzer_decode::playback().video();
    let mut gap = OPEN_GOP.to_vec();
    gap.drain(session.frame(ids[1]).unwrap().byte_range.clone());
    let incomplete = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("gap.h265", gap.into()),
        analyzer_inputs::formats::HEVC_ANNEX_B,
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
    assert_eq!(error.to_string(), missing_prereq.to_string());
    assert!(find_source::<analyzer_decode::FrameError>(&error).is_some());
    assert_eq!(
        DiagnosticReport::capture(&error),
        DiagnosticReport::capture(&missing_prereq)
    );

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
    let DecodeState::Undecodable { missing_prereq, .. } = analyzer_decode::playback()
        .video()
        .decode_frame(&partial, ids[0])
    else {
        panic!("a lost second slice must not produce a padded preview");
    };
    let report = DiagnosticReport::capture(&missing_prereq);
    assert_eq!(report.code(), "hevc.missing_ctu");
    assert_eq!(
        report.reason().unwrap().fields()[0].value,
        Value::Unsigned(3)
    );
    assert!(
        missing_prereq
            .to_string()
            .contains("Missing CTU at raster address 3"),
        "{missing_prereq}"
    );
}

#[test]
fn small_merge_suppresses_l1_but_bipredicted_amvp_infers_its_zero_difference() {
    // x265 16×16 I/P anchors (Y=16,176), CTU 16, QP 26, one slot/list,
    // no TMVP, weighting or filters. B slice with mvd_l1_zero_flag=1.
    // Top 8×8 CUs split horizontally and vertically, merge_idx=1.
    // Bottom CUs use bi-predicted AMVP. FFmpeg Y is 16 above and 96 below.
    const DATA: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x91, 0x30, 0x24, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x88, 0x45, 0x96, 0x44, 0xea, 0xf0, 0x99, 0xa0, 0x20,
        0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21, 0x00, 0x00, 0x00, 0x01, 0x44,
        0x01, 0xc1, 0x71, 0x81, 0xa4, 0x80, 0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xaf, 0x04, 0xfb,
        0xfe, 0xcd, 0xdf, 0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xd0, 0x11, 0x54, 0xf0, 0x93, 0x6d,
        0x4b, 0x8f, 0x7e, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0xe0, 0x24, 0xbd, 0x78, 0xeb, 0x9a,
        0x4b, 0x9e, 0x97, 0x71,
    ];
    let (session, ids) = stream(DATA);
    let id = ids[2];
    let state = analyzer_decode::playback()
        .video()
        .decode_frame(&session, id);
    let frame = state.frame().unwrap();
    let mut replay = analyzer_decode::playback().video();
    for (x, y) in [(0, 0), (0, 4), (8, 0), (12, 0), (1, 8), (12, 8)] {
        let trace = replay
            .trace_prediction(&session, id, frame, (x, y), || false)
            .unwrap();
        let unit = trace.unit;
        let reads = &trace.inputs.planes[0];
        assert_eq!(reads.issue, None);
        let expected = if y < 8 { 16 } else { 96 };
        assert_eq!(
            frame.planes.as_u8().unwrap()[0][(y * 16 + x) as usize],
            expected
        );
        assert_eq!(
            trace.reconstruction.planes[0].as_ref().unwrap().predictor[0],
            u16::from(expected)
        );
        if y < 8 {
            let Decision::Merge {
                selected,
                candidates,
                suppressed_l1,
                integer_mv: [false, false],
            } = unit.decision
            else {
                panic!("expected merge")
            };
            assert_eq!(
                (unit.rect.width, unit.rect.height),
                if x < 8 { (8, 4) } else { (4, 8) }
            );
            assert!(suppressed_l1);
            assert_eq!(selected, 1);
            assert!(candidates[selected].motion.iter().all(Option::is_some));
            assert_eq!(unit.motion, [candidates[selected].motion[0], None]);
            assert_eq!(reads.groups.len(), 1);
        } else {
            let Decision::Amvp {
                lists: [Some(a), Some(b)],
                suppressed_l1: false,
            } = unit.decision
            else {
                panic!("expected AMVP")
            };
            assert!(!a.inferred_zero && b.inferred_zero);
            assert_eq!(b.difference, [0, 0]);
            assert_eq!(reads.groups.len(), 2);
        }
    }
}

#[test]
fn trace_asymmetric_prediction_distinguishes_the_two_units_in_one_cu() {
    let (session, ids) = stream(SPLIT);
    let state = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[1]);
    let frame = state.frame().unwrap();
    let mut replay = analyzer_decode::playback().video();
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
    let Decision::Amvp {
        lists: [Some(p), None],
        suppressed_l1: false,
    } = second.unit.decision
    else {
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
    let state = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[2]);
    let frame = state.frame().unwrap();
    let mut replay = analyzer_decode::playback().video();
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
                        field: None,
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
    let mut primary = analyzer_decode::playback().video();
    let reference = primary.decode_frame(&session, ids[0]);
    let state = primary.decode_frame(&session, ids[1]);
    let frame = state.frame().unwrap();
    let trace = analyzer_decode::playback()
        .video()
        .trace_prediction(&session, ids[1], frame, (32, 32), || false)
        .unwrap();
    assert_eq!(trace.block.mode, Prediction::Skip);
    for plane in &trace.reconstruction.planes {
        let block = plane.as_ref().unwrap();
        assert_eq!(block.source, ResidualSource::Skip);
        assert_eq!(block.pre_filter, block.predictor);
        assert!(block.residual.iter().all(|&v| v == 0));
    }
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
        frame.planes.as_u8().unwrap()[0][index],
        reference.frame().unwrap().planes.as_u8().unwrap()[0][index] + 20
    );
}

#[test]
fn trace_translation_preserves_amvp_merge_slots_and_intra_mode_after_seeks() {
    let (session, ids) = stream(TRANSLATION);
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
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
                        .motion_blocks::<analyzer_decode::HevcBlockMap>()
                        .unwrap()
                        .at(point.0, point.1)
                        .unwrap()
                        .intra_mode
                );
            }
            (
                1,
                (0, 0),
                Decision::Amvp {
                    lists: [Some(mvp), None],
                    suppressed_l1: false,
                },
            ) => {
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
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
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
            let filters = trace.filters.as_ref().unwrap();
            assert_eq!(
                filters.settings,
                FilterSettings::Adaptive {
                    picture_deblock: false,
                    picture_sao: false,
                    merge: None
                }
            );
            for region in &filters.planes {
                assert_eq!(region.pre_filter, region.deblocked);
                assert_eq!(region.after_sao.as_ref().unwrap(), &region.deblocked);
            }
            for (component, plane) in Component::ALL
                .into_iter()
                .zip(trace.reconstruction.planes.iter())
            {
                let block = plane.as_ref().unwrap();
                let (x, y) = trace
                    .reconstruction
                    .layout
                    .point(component, trace.coded)
                    .unwrap();
                assert!(x.wrapping_sub(block.rect.x) < block.rect.width);
                assert!(y.wrapping_sub(block.rect.y) < block.rect.height);
            }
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
    common::flip_low_bit(&mut image, Component::Y);
    assert!(
        replay
            .trace_prediction(&session, ids[6], &image, (0, 0), || false)
            .unwrap_err()
            .to_string()
            .contains("disagrees")
    );
    common::flip_low_bit(&mut image, Component::Y);
    let recovered = replay
        .trace_prediction(&session, ids[6], &image, (0, 0), || false)
        .unwrap();
    assert!(recovered.unit.motion.iter().all(Option::is_some));
}

#[test]
fn direct_inputs_preserve_extended_coordinates_slots_and_missing_neighbors() {
    let (session, ids) = stream(TRANSLATION);
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
    for index in [1, 0, 2, 1] {
        let id = ids[index];
        let state = primary.decode_frame(&session, id);
        for point in [(0, 0), (8, 0), (32, 32)] {
            let trace = replay
                .trace_prediction(&session, id, state.frame().unwrap(), point, || false)
                .unwrap();
            for (c, plane) in trace.inputs.planes.iter().enumerate() {
                assert_eq!(plane.issue, None);
                let group = &plane.groups[0];
                if index == 0 {
                    let InputKind::Intra { default_value, .. } = group.kind else {
                        panic!("intra")
                    };
                    if point == (0, 0) {
                        assert!(group.reads.is_empty());
                        assert_eq!(default_value, Some(128));
                    } else if c == 0 && point == (8, 0) {
                        assert_eq!(group.reads[0].at, (7, 0));
                        assert_eq!(group.reads[0].value, 64);
                        assert_eq!(group.reads[0].role, ReadRole::Left);
                    }
                } else if point == (32, 32) || (index == 1 && point == (0, 0)) {
                    let InputKind::Inter {
                        list, slot, frame, ..
                    } = group.kind
                    else {
                        panic!("reference")
                    };
                    assert_eq!((list, slot, frame), (0, index - 1, ids[0]));
                    assert_eq!(group.reads.len(), 1);
                    let read = group.reads[0];
                    if point == (0, 0) {
                        assert_eq!(read.at, (0, 0));
                        assert_eq!(
                            read.extended_from,
                            Some(if c == 0 { (-4, -2) } else { (-2, -1) })
                        );
                    } else {
                        assert_eq!(read.extended_from, None);
                        let source = if index == 1 { (28, 30) } else { (32, 32) };
                        assert_eq!(
                            read.at,
                            analyzer_playback::PlaneLayout::Yuv420
                                .point(Component::ALL[c], source)
                                .unwrap()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn reconstruction_uses_actual_transform_limits_and_signed_levels() {
    let (session, ids) = stream(TRANSLATION);
    let mut primary = analyzer_decode::playback().video();
    let mut replay = analyzer_decode::playback().video();
    let mut blocks = |id, point| {
        let state = primary.decode_frame(&session, id);
        replay
            .trace_prediction(&session, id, state.frame().unwrap(), point, || false)
            .unwrap()
            .reconstruction
            .planes
            .map(Result::unwrap)
    };
    let [y, cb, cr] = blocks(ids[0], (7, 7));
    assert_eq!(
        y.rect,
        BlockRect {
            x: 0,
            y: 0,
            width: 8,
            height: 8
        }
    );
    let ResidualSource::Coded(t) = y.source else {
        panic!("missing DCT")
    };
    assert_eq!(
        (t.kind, t.scan, t.qp),
        (TransformKind::Dct, Scan::Diagonal, Some(21))
    );
    assert_eq!(t.scan_to_raster[..5], [0, 8, 1, 16, 9]);
    assert_eq!(t.scan_to_raster[16], 32);
    assert_eq!(t.levels[0], -72);
    assert!(t.levels[1..].iter().all(|&v| v == 0));
    let dq = t.dequantized.unwrap();
    assert_eq!(dq[0], -8208);
    assert!(dq[1..].iter().all(|&v| v == 0));
    assert_eq!(y.predictor, [128; 64]);
    assert_eq!(y.residual, [-64; 64]);
    assert_eq!(y.pre_filter, [64; 64]);
    assert_eq!(cb.source, ResidualSource::Uncoded);
    assert_eq!(cb, cr);
    assert_eq!(cb.pre_filter, [128; 16]);
    let [neighbor, ..] = blocks(ids[0], (8, 0));
    assert_eq!(neighbor.source, ResidualSource::Uncoded);
    assert_eq!(neighbor.pre_filter, neighbor.predictor);
    let [inter, ..] = blocks(ids[1], (0, 0));
    assert_eq!(inter.source, ResidualSource::NoTransformTree);
    assert_eq!(inter.rect.width, 16);
    assert_eq!(inter.residual, [0; 256]);
}

// 16×16 I420 libx265 IDRs, pools=none:frame-threads=1:info=0:keyint=16:
// scenecut=0:bframes=0:ctu=16:no-sao=1:no-deblock=1. FFmpeg rawvideo
// supplies independent native reconstruction values.
fn reconstruct_one(data: &'static [u8], point: (u32, u32)) -> Box<Reconstruction> {
    trace_one(data, point).reconstruction
}

fn trace_one(data: &'static [u8], point: (u32, u32)) -> PredictionTrace {
    let (session, ids) = stream(data);
    let state = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[0]);
    analyzer_decode::playback()
        .video()
        .trace_prediction(&session, ids[0], state.frame().unwrap(), point, || false)
        .unwrap()
}

#[test]
fn transquant_bypass_preserves_native_residuals_without_fake_dequantization() {
    // lossless=1. Base 128, Y −5 at x+y<2, Cb −1 at x=0, Cr +3 in the top-left 4×4.
    const BYPASS: &[u8] = &[
        0x0, 0x0, 0x0, 0x1, 0x40, 0x1, 0xc, 0x1, 0xff, 0xff, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90,
        0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0, 0xff, 0x92, 0x80, 0x90, 0x0, 0x0, 0x0, 0x1, 0x42, 0x1,
        0x1, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90, 0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0, 0xff, 0xa0,
        0x88, 0x45, 0x96, 0x4a, 0xab, 0xc2, 0xe6, 0x80, 0x80, 0x0, 0x0, 0x3, 0x0, 0x80, 0x0, 0x0,
        0xc, 0x84, 0x0, 0x0, 0x0, 0x1, 0x44, 0x1, 0xc1, 0x71, 0xa9, 0xa4, 0x80, 0x0, 0x0, 0x1,
        0x28, 0x1, 0xac, 0x16, 0xc0, 0xc8, 0x8a, 0xfc, 0xb, 0x91, 0xa0, 0x63, 0xd0, 0x5f, 0xff,
        0xc, 0x2e, 0x70, 0x1, 0x60, 0x1, 0x92, 0x49, 0x25, 0xb8,
    ];
    let observed = trace_one(BYPASS, (0, 0));
    assert_native_filters(BYPASS, &observed, 0x1663b290ea89fd70);
    assert!(observed.block.evidence.filters.unwrap().bypass);
    for region in &observed.filters.unwrap().planes {
        assert_eq!(region.pre_filter, region.deblocked);
        assert_eq!(region.deblocked, region.output());
    }
    let trace = observed.reconstruction;
    for (plane, delta) in trace.planes.into_iter().zip([-5, -1, 3]) {
        let block = plane.unwrap();
        let ResidualSource::Coded(t) = block.source else {
            panic!("missing bypass")
        };
        assert_eq!(t.kind, TransformKind::TransquantBypass);
        assert!(t.qp.is_none() && t.dequantized.is_none());
        assert_eq!(t.levels, block.residual);
        assert_eq!(block.residual[0], delta);
        assert_eq!(i32::from(block.pre_filter[0]), 128 + delta);
    }
}

#[test]
fn transform_skip_retains_scaling_and_clipped_dst_retains_the_full_residual() {
    // qp=18:tskip=1:tskip-fast=0:rd=5:psy-rd=0. Top left 4×4 has
    // Y=0 on the diagonal and column 2. All other samples are 128.
    const SKIP: &[u8] = &[
        0x0, 0x0, 0x0, 0x1, 0x40, 0x1, 0xc, 0x1, 0xff, 0xff, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90,
        0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0, 0x1e, 0x92, 0x80, 0x90, 0x0, 0x0, 0x0, 0x1, 0x42, 0x1,
        0x1, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90, 0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0, 0x1e, 0xa0,
        0x88, 0x45, 0x96, 0x4a, 0xab, 0xc2, 0xe6, 0x80, 0x80, 0x0, 0x0, 0x3, 0x0, 0x80, 0x0, 0x0,
        0xc, 0x84, 0x0, 0x0, 0x0, 0x1, 0x44, 0x1, 0xc1, 0x75, 0xa1, 0xa4, 0x80, 0x0, 0x0, 0x1,
        0x28, 0x1, 0xac, 0x2f, 0x49, 0xd5, 0xde, 0xc9, 0x33, 0xf9, 0x30, 0xfe, 0x12, 0xc2, 0x4c,
        0xea, 0xc1, 0x83, 0x6, 0xdf, 0xab, 0x74, 0x4c, 0x73, 0xf0,
    ];
    let [y, cb, cr] = reconstruct_one(SKIP, (0, 0)).planes.map(Result::unwrap);
    let ResidualSource::Coded(t) = y.source else {
        panic!("missing transform skip")
    };
    assert_eq!(t.kind, TransformKind::TransformSkip);
    assert_eq!(t.levels[0], -36);
    assert_eq!(t.dequantized.unwrap()[0], -4104);
    assert_eq!(y.residual[0], -128);
    // The decoder visits this shared chroma block with the fourth luma child.
    let [_, other_cb, other_cr] = reconstruct_one(SKIP, (7, 7)).planes.map(Result::unwrap);
    assert_eq!((cb, cr), (other_cb, other_cr));

    // qp=22. A single white sample at (1,1) on black, Cb=Cr=128.
    const CLIP: &[u8] = &[
        0x0, 0x0, 0x0, 0x1, 0x40, 0x1, 0xc, 0x1, 0xff, 0xff, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90,
        0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0, 0x1e, 0x92, 0x80, 0x90, 0x0, 0x0, 0x0, 0x1, 0x42, 0x1,
        0x1, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90, 0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0, 0x1e, 0xa0,
        0x88, 0x45, 0x96, 0x4a, 0xab, 0xc2, 0xe6, 0x80, 0x80, 0x0, 0x0, 0x3, 0x0, 0x80, 0x0, 0x0,
        0xc, 0x84, 0x0, 0x0, 0x0, 0x1, 0x44, 0x1, 0xc1, 0x71, 0xa1, 0xa4, 0x80, 0x0, 0x0, 0x1,
        0x28, 0x1, 0xac, 0x7c, 0x3c, 0xf1, 0x75, 0xc7, 0x7d, 0xdf, 0xf5, 0xfd, 0x20, 0xe, 0x6d,
        0xc6, 0x4a, 0xdc, 0x54, 0x6c, 0x74, 0x73, 0xcf, 0xef, 0xf7, 0xf4, 0xff, 0xc0,
    ];
    let [y, ..] = reconstruct_one(CLIP, (2, 1)).planes.map(Result::unwrap);
    let ResidualSource::Coded(t) = y.source else {
        panic!("missing DST")
    };
    assert_eq!(t.kind, TransformKind::Dst);
    assert_eq!(
        (y.predictor[6], y.residual[6], y.pre_filter[6]),
        (128, -130, 0)
    );
}

#[test]
fn twelve_bit_samples_survive_native_reconstruction() {
    // yuv420p12le, qp=12. Original Y/Cb/Cr are 3351/89/3013.
    const HIGH: &[u8] = &[
        0x0, 0x0, 0x0, 0x1, 0x40, 0x1, 0xc, 0x1, 0xff, 0xff, 0x4, 0x8, 0x0, 0x0, 0x3, 0x0, 0x99,
        0x88, 0x0, 0x0, 0x3, 0x0, 0x0, 0x1e, 0x92, 0x80, 0x90, 0x0, 0x0, 0x0, 0x1, 0x42, 0x1, 0x1,
        0x4, 0x8, 0x0, 0x0, 0x3, 0x0, 0x99, 0x88, 0x0, 0x0, 0x3, 0x0, 0x0, 0x1e, 0xa0, 0x88, 0x44,
        0x52, 0x96, 0x4a, 0xab, 0xc2, 0xe6, 0x80, 0x80, 0x0, 0x0, 0x3, 0x0, 0x80, 0x0, 0x0, 0xc,
        0x84, 0x0, 0x0, 0x0, 0x1, 0x44, 0x1, 0xc1, 0x71, 0xa1, 0xa4, 0x80, 0x0, 0x0, 0x1, 0x28,
        0x1, 0xac, 0x11, 0xc0, 0xe6, 0x8c, 0x47, 0xe0, 0xcb, 0x1f, 0xff, 0xec, 0xa9, 0xfd, 0x97,
        0xb4, 0xa7, 0x60,
    ];
    let observed = trace_one(HIGH, (15, 15));
    assert_native_filters(HIGH, &observed, 0xfe88ad50ff83dfa5);
    let trace = observed.reconstruction;
    assert_eq!(trace.bit_depth, 12);
    for (plane, expected) in trace.planes.into_iter().zip([3350, 89, 3014]) {
        let block = plane.unwrap();
        assert!(block.predictor.iter().all(|&v| v == 2048));
        assert!(block.pre_filter.iter().all(|&v| v == expected));
    }
}

#[test]
fn decoded_cu_quantizers_and_motion_match_x265_analysis() {
    // x265 analysis-save level 10 reports sixteen 16×16 CUs on POC 1,
    // all using the same L0 vector, including skips.
    let (session, ids) = stream(TRANSLATION);
    let mut decoder = analyzer_decode::playback().video();
    let DecodeState::Ready(predicted) = decoder.decode_frame(&session, ids[1]) else {
        panic!("missing P picture")
    };
    let DecodeState::Ready(intra) = decoder.decode_frame(&session, ids[0]) else {
        panic!("missing IDR picture")
    };
    let first = intra
        .motion_blocks::<analyzer_decode::HevcBlockMap>()
        .unwrap();
    let origin = first.at(0, 0).unwrap();
    assert_eq!((origin.mode, origin.cu_size), (Prediction::Intra, 8));
    assert_eq!(origin.motion, [None; 2]);
    assert_eq!(origin.slice_qp_y, 29);
    assert_eq!((origin.qp_y, first.at(16, 16).unwrap().qp_y), (21, 26));

    let second = predicted
        .motion_blocks::<analyzer_decode::HevcBlockMap>()
        .unwrap();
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
                    field: None,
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
    assert_eq!(thumbnail.planes, predicted.planes);

    // FFmpeg reconstructs an exact translation throughout the overlap.
    for y in 2..64 {
        let src = (y - 2) * 64;
        assert_eq!(
            &predicted.planes.as_u8().unwrap()[0][y * 64 + 4..(y + 1) * 64],
            &intra.planes.as_u8().unwrap()[0][src..src + 60]
        );
    }
}

#[test]
fn luma_modes_match_x265_analysis_and_coded_flags_follow_prediction() {
    let (session, ids) = stream(TRANSLATION);
    let DecodeState::Ready(frame) = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[0])
    else {
        panic!("missing IDR picture")
    };
    let map = frame
        .motion_blocks::<analyzer_decode::HevcBlockMap>()
        .unwrap();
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
    let DecodeState::Ready(frame) = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[2])
    else {
        panic!("missing second P picture")
    };
    let blocks = frame
        .motion_blocks::<analyzer_decode::HevcBlockMap>()
        .unwrap();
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
fn eos_before_cra_discards_warm_references_and_skips_the_same_leading_pictures_as_a_cold_seek() {
    let (base, pictures) = stream(OPEN_GOP);
    let boundary = base.frame(pictures[4]).unwrap().byte_range.end;
    // EOS_NUT closes the preceding coded video sequence. The next CRA is
    // a reset even though the parameter sets happen to be identical.
    let mut bytes = OPEN_GOP.to_vec();
    bytes.splice(boundary..boundary, [0, 0, 0, 1, 0x48, 1]);
    let session = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("eos.h265", bytes.into()),
        analyzer_inputs::formats::HEVC_ANNEX_B,
    )
    .unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| session.picture_references(f.id).is_some())
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 10);
    assert!(
        session
            .picture_references(ids[5])
            .unwrap()
            .dpb
            .marking
            .is_random_access_reset()
    );
    assert!(
        ids[6..9]
            .iter()
            .all(|&id| session.picture_references(id).unwrap().skipped_rasl())
    );
    let mut warm = analyzer_decode::playback().video();
    check_picture(&mut warm, &session, ids[4], POCS[4]);
    check_picture(&mut warm, &session, ids[5], POCS[5]);
    let actual = warm.decode_frame(&session, ids[9]);
    let cold = analyzer_decode::playback()
        .video()
        .decode_frame(&session, ids[9]);
    assert!(cold.frame().is_some());
    assert_eq!(actual.frame(), cold.frame());
    for &id in &ids[6..9] {
        assert!(matches!(
            warm.decode_frame(&session, id),
            DecodeState::Undecodable { .. }
        ));
    }
}

#[test]
fn damaged_rasl_only_blocks_pictures_that_need_the_previous_gop() {
    let (source, frames) = stream(OPEN_GOP);
    // The reference RASL's last CABAC byte is missing. Both segment headers
    // are intact, so a seek from the CRA can still pass the leading pictures.
    let segment = source.picture_references(frames[6]).unwrap().slices[1].sub_unit_id;
    let mut bytes = OPEN_GOP.to_vec();
    bytes.remove(source.sub_unit(segment).unwrap().byte_range.end - 1);
    let (session, ids) = stream(bytes);
    assert_eq!(ids, frames);
    let playback = analyzer_decode::playback();
    let trailing = ids[9];
    let cold = playback.video().decode_frame(&session, trailing);
    let expected = cold.frame().unwrap();
    for prefix in [&[4][..], &[4, 5]] {
        let mut warm = playback.video();
        for &i in prefix {
            check_picture(&mut warm, &session, ids[i], POCS[i]);
        }
        check_picture(&mut warm, &session, trailing, POCS[9]);
    }
    let mut probe = playback.video();
    check_picture(&mut probe, &session, ids[4], POCS[4]);
    check_picture(&mut probe, &session, ids[5], POCS[5]);
    let trace = probe
        .trace_prediction(&session, trailing, expected, (93, 61), || false)
        .unwrap();
    let slice = session.picture_references(trailing).unwrap().slices[1].sub_unit_id;
    assert_eq!(trace.slice, slice);
    let inspect = playback.unit_inspector(&session, slice).unwrap();
    let view = inspect(
        &session,
        session.sub_unit(slice).unwrap(),
        None,
        &mut || false,
    )
    .unwrap();
    assert!(view.error_message.is_none());
    assert!(view.tree.find_by_path("slice_segment_data").is_some());

    check_picture(&mut probe, &session, ids[4], POCS[4]);
    let mut polls = 0;
    let (stopped, blocked) = probe.decode_for_scan(&session, trailing, || {
        polls += 1;
        polls == 5
    });
    let DecodeState::Undecodable { missing_prereq, .. } = stopped else {
        panic!("a cancelled restart cannot produce a picture");
    };
    assert_eq!(
        DiagnosticReport::capture(&missing_prereq).code(),
        "video.cancelled"
    );
    assert_eq!(blocked, None);
    check_picture(&mut probe, &session, trailing, POCS[9]);
    // Requesting the damaged picture or a dependent RASL must still fail
    // on the damaged record. Neither failure may poison the next seek.
    for &id in &ids[6..9] {
        let DecodeState::Undecodable { missing_prereq, .. } = probe.decode_frame(&session, id)
        else {
            panic!("the missing RASL data was ignored");
        };
        assert_eq!(missing_prereq.frame_id(), ids[6]);
        assert!(matches!(
            find_source::<wire_codec::WireCodecError>(&missing_prereq),
            Some(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
        check_picture(&mut probe, &session, trailing, POCS[9]);
    }
}

#[test]
fn sequential_cra_rasl_and_trailing_pictures_reuse_the_previous_gop() {
    let (session, ids) = stream(OPEN_GOP);
    let mut decoder = analyzer_decode::playback().video();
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
        let fresh = analyzer_decode::playback()
            .video()
            .decode_cancellable(&session, id, || {
                cold_visits += 1;
                false
            });
        assert!(visits < cold_visits, "frame {id:?} redecoded the GOP");
        assert_eq!(stepped.frame().unwrap(), fresh.frame().unwrap());
    }
}

#[test]
fn monochrome_seeks_and_point_replay_retain_only_luma() {
    let (session, ids) =
        stream(include_bytes!("../../../codec/hevc/tests/fixtures/mono12.h265").as_slice());
    assert_eq!(ids.len(), 5);
    let mut decoder = analyzer_decode::playback().video();
    for index in [0, 4, 2, 1, 3] {
        let id = ids[index];
        assert!(decoder.supports_thumbnail(&session, id));
        let DecodeState::Ready(frame) = decoder.decode_frame(&session, id) else {
            panic!("missing monochrome frame {index}");
        };
        assert_eq!(
            (frame.width(), frame.height(), frame.source_bit_depth()),
            (65, 49, 12)
        );
        assert_eq!(frame.layout(), analyzer_playback::PlaneLayout::Monochrome);
        assert_eq!(frame.planes.samples(Component::Y).len(), 65 * 49);
        assert!(
            frame.planes.samples(Component::Cb).len() == 0
                && frame.planes.samples(Component::Cr).len() == 0
        );
        let trace = decoder
            .trace_prediction(&session, id, &frame, (64, 48), || false)
            .unwrap();
        assert_eq!(trace.reconstruction.bit_depth, 12);
        assert!(trace.reconstruction.planes[0].is_ok());
        assert_eq!(trace.inputs.planes[0].issue, None);
        for c in 1..3 {
            assert!(trace.reconstruction.planes[c].is_err());
            assert!(trace.inputs.planes[c].groups.is_empty());
        }
    }
}

#[test]
fn cross_component_prediction_keeps_luma_contributions_without_fabricating_levels() {
    let (session, ids) =
        stream(include_bytes!("../../../codec/hevc/tests/fixtures/cross-inter.h265").as_slice());
    let mut decoder = analyzer_decode::playback().video();
    for (index, point, c, expected_scale, local, expected_first) in [
        (0, (0, 0), 1, 8, false, -1571),
        (0, (0, 0), 2, -8, false, 1571),
        (1, (12, 0), 2, -8, true, -233),
        (1, (12, 8), 1, 2, false, -12),
        (0, (36, 0), 1, 8, true, 359),
    ] {
        let id = ids[index];
        assert!(decoder.supports_thumbnail(&session, id));
        let DecodeState::Ready(frame) = decoder.decode_frame(&session, id) else {
            panic!("missing picture {index}");
        };
        let trace = decoder
            .trace_prediction(&session, id, &frame, point, || false)
            .unwrap();
        let y = trace.reconstruction.planes[0].as_ref().unwrap();
        let chroma = trace.reconstruction.planes[c].as_ref().unwrap();
        let ResidualSource::CrossComponent { scale, transform } = &chroma.source else {
            panic!("missing cross-component evidence at {point:?}");
        };
        assert_eq!(chroma.rect, y.rect);
        assert_eq!(*scale, expected_scale);
        assert_eq!(transform.is_some(), local);
        assert_eq!(chroma.residual[0], expected_first);
        let inverse = transform
            .as_ref()
            .map(|tx| tx.before_modification.as_ref().unwrap());
        for (i, &value) in chroma.residual.iter().enumerate() {
            let from_y = (i32::from(*scale) * y.residual[i]) >> 3;
            assert_eq!(value, inverse.map_or(0, |v| v[i]) + from_y);
        }
    }
}

#[test]
fn range_extension_seeks_trace_each_component_at_its_own_coordinates() {
    use analyzer_playback::PlaneLayout::{Yuv422, Yuv444};
    for (data, layout, width, chroma_width) in [
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/422-12.h265").as_slice(),
            Yuv422,
            66,
            33,
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/444-12.h265").as_slice(),
            Yuv444,
            65,
            65,
        ),
    ] {
        let (session, ids) = stream(data);
        let mut decoder = analyzer_decode::playback().video();
        for index in [0, 4, 2, 1, 3] {
            let id = ids[index];
            assert!(decoder.supports_thumbnail(&session, id));
            let DecodeState::Ready(frame) = decoder.decode_frame(&session, id) else {
                panic!("missing {layout:?} frame {index}");
            };
            assert_eq!(
                (frame.width(), frame.height(), frame.layout()),
                (width, 49, layout)
            );
            assert_eq!(frame.planes.samples(Component::Cb).len(), chroma_width * 49);
            assert_eq!(frame.planes.samples(Component::Cr).len(), chroma_width * 49);
            for point in [(7, 2), (7, 6), (27, 21), (width - 1, 48)] {
                let trace = decoder
                    .trace_prediction(&session, id, &frame, point, || false)
                    .unwrap();
                assert_eq!(trace.reconstruction.bit_depth, 12);
                for component in Component::ALL {
                    let c = component as usize;
                    let block = trace.reconstruction.planes[c].as_ref().unwrap();
                    let (x, y) = layout.point(component, point).unwrap();
                    assert!(x.wrapping_sub(block.rect.x) < block.rect.width);
                    assert!(y.wrapping_sub(block.rect.y) < block.rect.height);
                    assert_eq!(trace.inputs.planes[c].issue, None);
                    let filter = &trace.filters.as_ref().unwrap().planes[c];
                    let value = filter.output()[filter.index_at((x, y)).unwrap()];
                    assert_eq!(frame.component_at(component, point.0, point.1), Some(value));
                }
            }
        }
    }
}

#[test]
fn thumbnail_selection_follows_the_active_hevc_format() {
    // libx265 4:4:4, a 32×32 red IDR with no informational SEI.
    // All three sequences reuse parameter set IDs on one track.
    const CHROMA_444: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03,
        0x00, 0x9e, 0x28, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0xba, 0x02, 0x40, 0x00, 0x00, 0x00,
        0x01, 0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x28, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x1e, 0x90, 0x08, 0x41, 0x0b, 0x2d, 0xd5, 0xc9, 0x95, 0xe0, 0x2d, 0x01, 0x00,
        0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x19, 0x08, 0x00, 0x00, 0x00, 0x01, 0x44,
        0x01, 0xc1, 0x73, 0x18, 0x30, 0x08, 0x90, 0x00, 0x00, 0x01, 0x28, 0x01, 0xaf, 0x78, 0xf7,
        0x04, 0x03, 0xff, 0xdb, 0xa3, 0xff, 0xed, 0x27, 0xd2, 0xf6, 0xc5, 0x0c,
    ];
    let (session, _) = stream([TRANSLATION, CHROMA_444, TRANSLATION].concat());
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
    let state = decoder.decode_frame(&session, middle);
    assert_eq!(
        state.frame().unwrap().layout(),
        analyzer_playback::PlaneLayout::Yuv444
    );
    let slice = session.picture_references(middle).unwrap().slices[0].sub_unit_id;
    let unit = session.sub_unit(slice).unwrap();
    let inspect = playback.unit_inspector(&session, slice).unwrap();
    let view = inspect(&session, unit, None, &mut || false).unwrap();
    assert!(
        view.tree
            .find_by_path("slice_segment_header.slice_type")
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
    let state = decoder.decode_thumbnail(&session, middle, || false);
    assert_eq!(
        state.frame().unwrap().layout(),
        analyzer_playback::PlaneLayout::Yuv444
    );
}

#[test]
fn unit_inspection_keeps_complete_nal_coordinates_through_cra_and_cancellation() {
    let (session, ids) = stream(OPEN_GOP);
    let playback = analyzer_decode::playback();
    let mut cursor = playback.video();
    check_picture(&mut cursor, &session, ids[4], POCS[4]);
    for frame in [ids[6], ids[0], ids[5], ids[8]] {
        let picture = session.picture_references(frame).unwrap();
        for (i, slice) in picture.slices.iter().enumerate() {
            let id = slice.sub_unit_id;
            let unit = session.sub_unit(id).unwrap();
            let inspect = playback.unit_inspector(&session, id).unwrap();
            let bytes = session.source.slice_bytes(unit.byte_range.clone()).unwrap();
            let sets = session.hevc_parameter_sets(id).unwrap();
            let (_, start) = sets.slice_and_data(&bytes).unwrap();
            // The stop signal is a pulse during replay, not a permanent flag.
            let mut polls = 0;
            let cancelled = inspect(&session, unit, None, &mut || {
                polls += 1;
                polls == 5
            })
            .unwrap_err();
            assert_eq!(
                DiagnosticReport::capture(&cancelled).code(),
                "video.cancelled"
            );
            assert!(
                inspect(
                    &session,
                    unit,
                    Some(InspectFocus::Byte(bytes.len())),
                    &mut || false
                )
                .is_err()
            );
            let mut wrong = unit.clone();
            wrong.byte_range.start += 1;
            assert!(inspect(&session, &wrong, None, &mut || false).is_err());

            let first = inspect(&session, unit, None, &mut || false).unwrap();
            assert!(first.error_message.is_none(), "{:?}", first.error_message);
            let path = format!("substream[0].symbols.coding_tree_unit[{}]", 3 * i);
            let ctu = first.tree.find_by_path(&path).unwrap();
            for focus in [
                first.tree.arithmetic_group(ctu.id).unwrap(),
                InspectFocus::Byte(ctu.span.start.byte as usize),
            ] {
                let page = inspect(&session, unit, Some(focus), &mut || false).unwrap();
                assert!(page.belongs_to(&session));
                assert_eq!(page.target, unit.inspect_target);
                assert_eq!(page.raw_bytes, bytes);
                assert!(page.error_message.is_none(), "{:?}", page.error_message);
                let tree = &page.tree;
                let root = tree.root().unwrap();
                assert_eq!(root.span.byte_range(), 0..bytes.len());
                let payload = tree.find_by_path("ebsp_payload").unwrap();
                assert_eq!(payload.parent, Some(root.id));
                assert_eq!(payload.span.byte_range(), 2..bytes.len());
                assert_eq!(
                    tree.find_by_path("nal_unit_type").unwrap().span.start,
                    BitPos::new(0, 1)
                );
                assert_eq!(
                    tree.find_by_path("slice_segment_header")
                        .unwrap()
                        .span
                        .byte_range(),
                    2..start
                );
                assert_eq!(tree.find_by_path(&path).unwrap().span, ctu.span);
                assert_eq!(
                    tree.find_by_path("slice_segment_data")
                        .unwrap()
                        .span
                        .byte_range(),
                    start..bytes.len()
                );
                assert!(!tree.output_budget_exhausted);
            }
        }
    }
    check_picture(&mut cursor, &session, ids[5], POCS[5]);
}

#[test]
fn damaged_segment_still_returns_its_own_prefix_and_wire_diagnostic() {
    let (original, ids) = stream(OPEN_GOP);
    let owner = original.picture_references(ids[0]).unwrap().slices[1].sub_unit_id;
    let end = original.sub_unit(owner).unwrap().byte_range.end;
    let (session, ids) = stream(&OPEN_GOP[..end - 1]);
    let id = session.picture_references(ids[0]).unwrap().slices[1].sub_unit_id;
    let unit = session.sub_unit(id).unwrap();
    let inspect = analyzer_decode::playback()
        .unit_inspector(&session, id)
        .unwrap();
    let view = inspect(&session, unit, None, &mut || false).unwrap();
    assert!(view.error_message.is_some());
    assert_eq!(&view.raw_bytes[..], &OPEN_GOP[unit.byte_range.clone()]);
    assert!(!view.tree.diagnostics.is_empty());
    assert!(
        view.tree
            .find_by_path("slice_segment_header.slice_type")
            .is_some()
    );
    let preload = view
        .tree
        .find_by_path("substream[0].symbols.ivl_offset")
        .unwrap();
    assert_eq!(preload.coding, BitCoding::Bits(9));
    assert_eq!(
        view.tree.node_at_bit(preload.span.start),
        BitHit::Node(preload.id)
    );
}

#[test]
fn pcm_origin_includes_physical_escapes_and_reopens_the_same_cu() {
    let (session, _) = pcm_idr(0);
    let id = session.frames.last().unwrap().id;
    let playback = analyzer_decode::playback();
    let state = playback.video().decode_frame(&session, id);
    let trace = playback
        .video()
        .trace_prediction(&session, id, state.frame().unwrap(), (2, 0), || false)
        .unwrap();
    let origin = trace.origin.as_ref().unwrap();
    let unit = origin.resolve(&session).unwrap();
    assert_eq!(unit.id, trace.slice);
    let inspect = playback.unit_inspector(&session, unit.id).unwrap();
    let page = inspect(
        &session,
        unit,
        Some(InspectFocus::Byte((origin.bits.start / 8) as usize)),
        &mut || false,
    )
    .unwrap();
    let tree = &page.tree;
    assert_eq!(
        tree.ebsp_escapes,
        (0..127).map(|i| 7 + 3 * i).collect::<Vec<_>>()
    );
    let cu = tree
        .find_by_path("coding_tree_unit[0].coding_unit[0]")
        .unwrap();
    assert_eq!(
        origin.bits,
        cu.span.start.to_wire_bits()..cu.span.end.to_wire_bits()
    );
    assert_eq!(
        origin.bits.end - origin.bits.start,
        u64::from(cu.span.effective_bits) + 127 * 8
    );
    let cb = tree
        .find_by_path("pcm_sample[256].pcm_sample_chroma")
        .unwrap();
    assert_eq!(cb.span.byte_range(), 388..389);
    assert_eq!(cb.value, SyntaxValue::UInt(96));
    assert_eq!(
        tree.node_at_bit(BitPos::from_byte(388)),
        BitHit::Node(cb.id)
    );
    assert!(matches!(
        tree.node_at_bit(BitPos::from_byte(7)),
        BitHit::EmulationPreventionByte { .. }
    ));
}

#[test]
fn a_cu_with_no_cabac_refill_keeps_its_slice_without_claiming_adjacent_bits() {
    let (session, ids) = stream(TRANSLATION);
    let playback = analyzer_decode::playback();
    let mut replay = playback.video();
    let mut saw_empty = false;
    let mut saw_nonempty = false;
    for id in ids {
        let state = playback.video().decode_frame(&session, id);
        let frame = state.frame().unwrap();
        let map = frame.blocks.as_ref().unwrap();
        let slice = session.picture_references(id).unwrap().slices[0].sub_unit_id;
        let unit = session.sub_unit(slice).unwrap();
        let inspect = playback.unit_inspector(&session, slice).unwrap();
        let view = inspect(&session, unit, None, &mut || false).unwrap();
        for (x, y) in [(0, 0), (32, 32)] {
            let trace = replay
                .trace_prediction(&session, id, frame, (x, y), || false)
                .unwrap();
            assert_eq!(trace.slice, slice);
            assert_eq!(map.region_at(x, y).unwrap().unit, Some(slice));
            let index = trace.block.unit.y / 4 * 16 + trace.block.unit.x / 4;
            let cu = view
                .tree
                .find_by_path(&format!(
                    "coding_tree_unit[{}].coding_unit[{index}]",
                    trace.block.address
                ))
                .unwrap();
            let bits = cu.span.start.to_wire_bits()..cu.span.end.to_wire_bits();
            if bits.is_empty() {
                saw_empty = true;
                assert_eq!(cu.span.effective_bits, 0);
                assert_eq!(trace.origin, None);
            } else {
                saw_nonempty = true;
                let origin = trace.origin.unwrap();
                assert_eq!(origin.resolve(&session), Some(unit));
                assert_eq!(origin.bits, bits);
            }
        }
    }
    assert!(saw_empty && saw_nonempty);
}

fn with_first_suffix(bytes: &'static [u8], suffix: &[u8]) -> (AnalysisSession, Vec<FrameId>) {
    let (session, ids) = stream(bytes);
    let picture = session.picture_references(ids[0]).unwrap();
    let last = session
        .sub_unit(picture.slices.last().unwrap().sub_unit_id)
        .unwrap();
    let mut changed = bytes.to_vec();
    let end = last.byte_range.end;
    changed.splice(
        end..end,
        [0, 0, 1, 0x50].into_iter().chain(suffix.iter().copied()),
    );
    stream(changed)
}

#[test]
fn picture_hash_checks_filtered_native_planes_before_crop_and_keeps_decode_order() {
    use analyzer_playback::{PictureHashCheck, PictureHashMethod};
    // Independent FFmpeg output with apply_cropping=0. Coded sizes are
    // 128×112 (two slices), 56×40 and 72×56, respectively.
    for (source, suffix, method, dimensions, chroma) in [
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/slices.h265").as_slice(),
            &[1, 132, 7, 1, 0x48, 0x2b, 0x2d, 0x92, 0xb8, 0x1f, 0x80][..],
            PictureHashMethod::Crc,
            (126, 110, 10),
            Some([true, true]),
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/crop.h265").as_slice(),
            &[
                1, 132, 13, 2, 0, 5, 0x61, 0x5f, 0, 1, 0x2a, 0, 0, 3, 1, 0x27, 0xbd, 0x80,
            ],
            PictureHashMethod::Checksum,
            (50, 34, 12),
            Some([true, true]),
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/mono10.h265").as_slice(),
            &[1, 132, 3, 1, 0x61, 0x44, 0x80],
            PictureHashMethod::Crc,
            (65, 49, 10),
            None,
        ),
    ] {
        let (session, ids) = with_first_suffix(source, suffix);
        let mut cursor = analyzer_decode::playback().video();
        for index in [0, 1, 0] {
            let DecodeState::Ready(frame) = cursor.decode_frame(&session, ids[index]) else {
                panic!("missing picture {index}");
            };
            assert_eq!(
                (frame.width(), frame.height(), frame.source_bit_depth()),
                dimensions
            );
            let expected = PictureHashCheck::Compared {
                method,
                y: true,
                chroma,
            };
            assert_eq!(frame.picture_hash, (index == 0).then_some(expected));
        }
    }
}

fn suffix_diagnostic(
    error: &analyzer_playback::FrameError,
    unit: &analyzer_core::SubUnit,
) -> DiagnosticReport {
    assert_eq!(error.stage(), "hevc.picture_hash");
    assert_eq!(error.frame_id(), unit.frame_id);
    let report = DiagnosticReport::capture(error);
    let context = report
        .frames()
        .iter()
        .find(|c| c.operation() == "hevc.suffix")
        .unwrap();
    for (key, value) in [
        ("unit_id", u64::from(unit.id.0)),
        ("offset", unit.byte_range.start as u64),
        ("bytes", unit.byte_range.len() as u64),
    ] {
        assert!(
            context
                .fields()
                .iter()
                .any(|f| f.key == key && f.value == Value::Unsigned(value)),
            "{key} in {report}"
        );
    }
    assert!(context.location().file().ends_with("hash.rs"));
    report
}

#[test]
fn picture_hash_must_follow_all_the_slices_and_report_its_own_location() {
    use analyzer_playback::PictureHashCheck;
    let original = include_bytes!("../../../codec/hevc/tests/fixtures/slices.h265");
    let (mut session, ids) = with_first_suffix(
        original,
        &[1, 132, 7, 1, 0x48, 0x2b, 0x2d, 0x92, 0xb8, 0x1f, 0x80],
    );
    // Annex B closes the access unit at its suffix. Exercise an inconsistent
    // index by attributing the existing suffix to the following picture.
    let suffix = session.frames[ids[0].0 as usize].sub_units.pop().unwrap();
    let tail = session.frames[ids[1].0 as usize].sub_units.len();
    // Check NAL order alone, byte order alone, then both together.
    for (id, slot) in [(ids[0], 0), (ids[1], tail), (ids[1], 0)] {
        session.sub_units[suffix.0 as usize].frame_id = id;
        let last = session
            .picture_references(id)
            .unwrap()
            .slices
            .last()
            .unwrap()
            .sub_unit_id;
        session.frames[id.0 as usize].sub_units.insert(slot, suffix);
        let mut cursor = analyzer_decode::playback().video();
        let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
            panic!("suffix placement must not suppress the preview");
        };
        let Some(PictureHashCheck::Invalid(reason)) = frame.picture_hash else {
            panic!("expected an invalid binding, got {:?}", frame.picture_hash);
        };
        let unit = session.sub_unit(suffix).unwrap();
        let report = suffix_diagnostic(&reason, unit);
        assert_eq!(report.code(), "hevc.hash_order");
        assert!(
            report
                .reason()
                .unwrap()
                .fields()
                .iter()
                .any(|f| f.key == "suffix_start"
                    && f.value == Value::Unsigned(unit.byte_range.start as u64))
        );
        assert!(report.frames().iter().any(|context| {
            context
                .fields()
                .iter()
                .any(|f| f.key == "slice_id" && f.value == Value::Unsigned(last.0.into()))
        }));
        session.frames[id.0 as usize].sub_units.remove(slot);
    }
}

#[test]
fn picture_hash_scan_preflights_the_suffix_before_materializing_the_body() {
    use analyzer_playback::PictureHashCheck;
    let original = include_bytes!("../../../codec/hevc/tests/fixtures/slices.h265");
    let (mut session, ids) = with_first_suffix(original, &[1, 5, 16, 0x41, 0x80]);
    let suffix = *session.frame(ids[0]).unwrap().sub_units.last().unwrap();
    let unit = &mut session.sub_units[suffix.0 as usize];
    let max = wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN;
    unit.byte_range.end = unit.byte_range.start + codec_hevc::nalu::HevcNaluHeader::LEN + max + 1;
    let mut cursor = analyzer_decode::playback().video();
    let DecodeState::Ready(frame) = cursor.decode_frame(&session, ids[0]) else {
        panic!("budgeted suffix must not suppress the preview");
    };
    let Some(PictureHashCheck::Limit(reason)) = frame.picture_hash else {
        panic!("expected the suffix byte limit");
    };
    let report = suffix_diagnostic(&reason, session.sub_unit(suffix).unwrap());
    assert_eq!(report.code(), "wire.length_overflow");
    assert!(
        matches!(find_source::<wire_codec::WireCodecError>(&*reason),
        Some(wire_codec::WireCodecError::LengthOverflow {value, max: limit}) if *value == max + 1 && *limit == max)
    );
}

#[test]
fn unrelated_truncation_after_a_picture_hash_keeps_the_failing_message_context() {
    use analyzer_playback::PictureHashCheck;
    let original = include_bytes!("../../../codec/hevc/tests/fixtures/slices.h265");
    let (session, ids) = with_first_suffix(
        original,
        &[
            1, 132, 7, 1, 0x48, 0x2b, 0x2d, 0x92, 0xb8, 0x1f, 5, 16, 0x41, 0x80,
        ],
    );
    let mut cursor = analyzer_decode::playback().video();
    let DecodeState::Ready(frame) = cursor.decode_frame(&session, ids[0]) else {
        panic!("expected a preview");
    };
    let Some(PictureHashCheck::Incomplete(reason)) = frame.picture_hash else {
        panic!("expected an incomplete suffix");
    };
    let unit = session
        .sub_unit(*session.frame(ids[0]).unwrap().sub_units.last().unwrap())
        .unwrap();
    let report = suffix_diagnostic(&reason, unit);
    assert_eq!(report.code(), "wire.unexpected_eof");
    assert!(matches!(
        find_source::<wire_codec::WireCodecError>(&*reason),
        Some(wire_codec::WireCodecError::UnexpectedEof { .. })
    ));
    for (key, value) in [("message_index", 1), ("payload_type", 5)] {
        assert!(
            report
                .reason()
                .unwrap()
                .fields()
                .iter()
                .any(|f| f.key == key && f.value == Value::Unsigned(value))
        );
    }
}

#[test]
fn duplicate_and_reserved_suffixes_do_not_take_ownership_of_a_component_error() {
    use analyzer_playback::PictureHashCheck;
    let bytes = include_bytes!("../../../codec/hevc/tests/fixtures/slices.h265");
    let (session, ids) = with_first_suffix(
        bytes,
        &[
            1, 132, 3, 1, 0x48, 0x2b, 0x80, 0, 0, 1, 0x50, 1, 132, 3, 1, 0x48, 0x2b, 0x80, 0, 0, 1,
            0x50, 1, 132, 1, 99, 0x80,
        ],
    );
    let mut cursor = analyzer_decode::playback().video();
    let DecodeState::Ready(frame) = cursor.decode_frame(&session, ids[0]) else {
        panic!("expected a preview");
    };
    let Some(PictureHashCheck::Invalid(reason)) = frame.picture_hash else {
        panic!("expected a component count error");
    };
    let units = session.sub_units_of(ids[0]);
    let report = suffix_diagnostic(&reason, units[units.len() - 3]);
    assert_eq!(report.code(), "hevc.hash_components");
}

#[test]
fn invalid_picture_hash_preserves_both_the_preview_and_the_typed_source() {
    use analyzer_playback::PictureHashCheck;
    use codec_hevc::decode::DecodeError;
    use wire_codec::WireCodecError;

    let bytes = include_bytes!("../../../codec/hevc/tests/fixtures/slices.h265");
    for suffix in [
        &[1, 132, 7, 1, 0x48, 0x2b, 0x80][..],
        &[1, 132, 3, 1, 0x48, 0x2b, 0x80],
        &[2, 132, 7, 1, 0x48, 0x2b, 0x2d, 0x92, 0xb8, 0x1f, 0x80],
    ] {
        let (session, ids) = with_first_suffix(bytes, suffix);
        let mut cursor = analyzer_decode::playback().video();
        let DecodeState::Ready(frame) = cursor.decode_frame(&session, ids[0]) else {
            panic!("invalid optional metadata must not suppress the preview");
        };
        let Some(PictureHashCheck::Invalid(reason)) = frame.picture_hash else {
            panic!("expected a metadata error");
        };
        let unit = session
            .sub_unit(*session.frame(ids[0]).unwrap().sub_units.last().unwrap())
            .unwrap();
        let report = suffix_diagnostic(&reason, unit);
        match (suffix[0], suffix[2]) {
            (1, 7) => {
                assert!(matches!(
                    find_source::<WireCodecError>(&*reason),
                    Some(WireCodecError::UnexpectedEof { .. })
                ));
                assert_eq!(report.code(), "wire.unexpected_eof");
            }
            (1, 3) => {
                assert!(matches!(
                    find_source::<DecodeError>(&*reason),
                    Some(DecodeError::HashComponents {
                        expected: 3,
                        actual: 1
                    })
                ));
                assert_eq!(report.code(), "hevc.hash_components");
            }
            _ => {
                assert_eq!(report.code(), "hevc.hash_temporal_id");
                for (key, value) in [("expected", 0), ("actual", 1)] {
                    assert!(
                        report
                            .reason()
                            .unwrap()
                            .fields()
                            .iter()
                            .any(|f| f.key == key && f.value == Value::Unsigned(value))
                    );
                }
            }
        }
        let DecodeState::Ready(next) = cursor.decode_frame(&session, ids[1]) else {
            panic!("a metadata error must not damage the next reference");
        };
        assert!(next.picture_hash.is_none());
    }
}

#[test]
fn spatial_and_multiview_samples_replay_only_the_embedded_base() {
    use codec_hevc::slice::BaseLayer;

    for (bytes, order, dimensions) in [
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/layered-spatial.h265").as_slice(),
            &[0, 1, 2][..],
            (64, 48, 8),
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/layered-views.h265").as_slice(),
            &[0, 8, 4, 2, 1, 3, 6, 5, 7],
            (128, 96, 10),
        ),
    ] {
        let (session, ids) = stream(bytes);
        assert_eq!(ids.len(), order.len());
        let mut cursor = analyzer_decode::playback().video();
        for (index, (&id, &poc)) in ids.iter().zip(order).enumerate().rev() {
            let params = session.hevc_decoder_parameters(id).unwrap();
            assert_eq!(params.base_layer, BaseLayer::Embedded);
            assert!(!session.hevc_single_layer_sample(id));
            let picture = session.picture_references(id).unwrap();
            assert_eq!(picture.poc, poc);
            assert_eq!(picture.slices.len(), 1);
            assert_eq!(session.frame(id).unwrap().dts_ms, index as i64 * 33);
            assert!(cursor.supports_thumbnail(&session, id));
            let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
                panic!("missing base picture {index}");
            };
            assert_eq!(
                (frame.width(), frame.height(), frame.source_bit_depth()),
                dimensions
            );
            let DecodeState::Ready(thumb) = cursor.decode_thumbnail(&session, id, || false) else {
                panic!("missing base thumbnail {index}");
            };
            assert_eq!(frame.planes, thumb.planes);
            assert!(frame.picture_hash.as_ref().unwrap().is_verified());
            assert!(thumb.picture_hash.is_none());
            let (x, y) = (dimensions.0 - 1, dimensions.1 - 1);
            let trace = cursor
                .trace_prediction(&session, id, &frame, (x, y), || false)
                .unwrap();
            for &c in frame.layout().components() {
                let probe = Observation::from_trace(&session, &trace, c, Stage::Output, 0).unwrap();
                assert_eq!(probe.issue, None);
                assert_eq!(probe.value, frame.component_at(c, x, y).unwrap());
            }
        }
    }
}

#[test]
fn screen_content_integer_vectors_keep_their_units_during_point_replay() {
    let (session, ids) =
        stream(include_bytes!("../../../codec/hevc/tests/fixtures/scc-integer.h265").as_slice());
    assert_eq!(ids.len(), 5);
    let mut cursor = analyzer_decode::playback().video();
    let mut saw_mvd = false;
    let mut saw_merge = false;
    for &id in ids.iter().skip(1).rev() {
        assert!(cursor.supports_thumbnail(&session, id));
        let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
            panic!("missing SCC frame")
        };
        let DecodeState::Ready(thumb) = cursor.decode_thumbnail(&session, id, || false) else {
            panic!("missing SCC thumbnail")
        };
        assert_eq!(frame.planes, thumb.planes);
        for (x, y) in [
            (0, 0),
            (8, 0),
            (0, 12),
            (7, 24),
            (16, 10),
            (16, 16),
            (24, 24),
            (31, 31),
        ] {
            let trace = cursor
                .trace_prediction(&session, id, &frame, (x, y), || false)
                .unwrap();
            let unit = trace.unit;
            for mv in unit.motion.iter().flatten() {
                assert_eq!((mv.dx & 3, mv.dy & 3), (0, 0));
            }
            match unit.decision {
                Decision::Amvp { lists, .. } => {
                    for item in lists.into_iter().flatten() {
                        assert!(item.integer_mv);
                        saw_mvd |= item.difference != [0, 0];
                    }
                }
                Decision::Merge { integer_mv, .. } => {
                    assert_eq!(integer_mv, [true, true]);
                    saw_merge = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_mvd && saw_merge, "AMVP {saw_mvd}, merge {saw_merge}");
}

#[test]
fn current_picture_slots_and_chroma_taps_survive_seek_and_replay() {
    use analyzer_playback::dependencies::Stage;
    let (session, ids) =
        stream(include_bytes!("../../../codec/hevc/tests/fixtures/scc-ibc-delay.h265").as_slice());
    assert_eq!(ids.len(), 5);
    let playback = analyzer_decode::playback();
    let mut cursor = playback.video();
    for (index, &id) in ids.iter().enumerate().rev() {
        assert!(cursor.supports_thumbnail(&session, id));
        let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
            panic!("missing IBC frame")
        };
        let DecodeState::Ready(thumb) = cursor.decode_thumbnail(&session, id, || false) else {
            panic!("missing IBC thumbnail")
        };
        assert_eq!(frame.planes, thumb.planes);
        let picture = session.picture_references(id).unwrap();
        assert_eq!(picture.missing_slot_count(), 0);
        assert_eq!(picture.slices[0].lists[0].last(), Some(&Some(id)));
        let at = if index == 2 { (48, 0) } else { (32, 0) };
        let trace = cursor
            .trace_prediction(&session, id, &frame, at, || false)
            .unwrap();
        let mv = trace.unit.motion[0].unwrap();
        assert_eq!((mv.slot(), mv.dx, mv.dy), (index, -128, 0));
        let obs =
            Observation::from_trace(&session, &trace, Component::Y, Stage::Output, 0).unwrap();
        assert_eq!(obs.issue, None);
        let input = &obs.operations[0];
        assert!(
            matches!(input.kind,InputKind::Inter{list:0,slot,frame,before_filter:true,..} if slot==index && frame==id)
        );
        assert_eq!(input.input_stage, Stage::PreFilter);
        assert_eq!(input.edges.len(), 1);
        let (source, _) = obs.source(input, input.edges[0].read);
        assert_eq!(
            (source.frame, source.at, source.stage),
            (id, (at.0 - 32, 0), Stage::PreFilter)
        );
    }
    for (bytes, at, offset, phase) in [
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/scc-ibc-delay.h265").as_slice(),
            (0, 24),
            [0, -44],
            [0, 4],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/scc-ibc-422.h265").as_slice(),
            (0, 8),
            [20, -16],
            [4, 0],
        ),
    ] {
        let (session, ids) = stream(bytes);
        let id = ids[0];
        let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
            panic!("missing chroma frame")
        };
        let trace = cursor
            .trace_prediction(&session, id, &frame, at, || false)
            .unwrap();
        for component in [Component::Cb, Component::Cr] {
            let obs =
                Observation::from_trace(&session, &trace, component, Stage::Output, 0).unwrap();
            assert_eq!(obs.issue, None);
            let input = &obs.operations[0];
            assert!(
                matches!(input.kind,InputKind::Inter{motion_qpel,phase:p,denominator:8,before_filter:true,..} if p==phase && motion_qpel==offset)
            );
            assert_eq!(input.edges.len(), 4);
            for edge in &input.edges {
                let (address, _) = obs.source(input, edge.read);
                assert_eq!(address.stage, Stage::PreFilter);
                let source = frame
                    .visible_luma(component, obs.geometry.crop, address.at)
                    .unwrap();
                let origin = cursor
                    .trace_prediction(&session, id, &frame, source, || false)
                    .unwrap();
                let read =
                    Observation::from_trace(&session, &origin, component, Stage::PreFilter, 1)
                        .unwrap();
                assert_eq!((read.address, read.value), (address, edge.read.value));
            }
        }
    }
}

#[test]
fn adaptive_colour_preserves_the_inputs_to_each_inverse_lift() {
    for (bytes, offsets, lossless) in [
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/scc-act.h265").as_slice(),
            [-5, -5, -3],
            false,
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/scc-act-offsets.h265").as_slice(),
            [-2, -4, -6],
            false,
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/scc-act-bypass.h265").as_slice(),
            [-5, -5, -3],
            true,
        ),
    ] {
        let (session, ids) = stream(bytes);
        let mut cursor = analyzer_decode::playback().video();
        let mut local_zero = false;
        let mut cross = false;
        let mut coded = false;
        for &id in ids.iter().rev() {
            assert!(cursor.supports_thumbnail(&session, id));
            let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
                panic!("missing ACT frame")
            };
            let DecodeState::Ready(thumb) = cursor.decode_thumbnail(&session, id, || false) else {
                panic!("missing ACT thumbnail")
            };
            assert_eq!(frame.planes, thumb.planes);
            for (x, y) in [(0, 0), (16, 0), (24, 0), (48, 16), (56, 8)] {
                if x >= frame.width() {
                    continue;
                }
                let trace = cursor
                    .trace_prediction(&session, id, &frame, (x, y), || false)
                    .unwrap();
                let blocks = trace
                    .reconstruction
                    .planes
                    .each_ref()
                    .map(|result| result.as_ref().unwrap());
                if !matches!(blocks[0].source, ResidualSource::AdaptiveColour { .. }) {
                    continue;
                }
                let mut inputs = [&[][..]; 3];
                for component in Component::ALL {
                    let c = component as usize;
                    let block = blocks[c];
                    let ResidualSource::AdaptiveColour {
                        before,
                        scale,
                        transform,
                        bypass,
                    } = &block.source
                    else {
                        panic!("ACT is shared by all three planes")
                    };
                    assert_eq!(*bypass, lossless);
                    assert_eq!(block.rect, blocks[0].rect);
                    assert_eq!(before.len(), block.residual.len());
                    inputs[c] = before;
                    if let Some(tx) = transform {
                        coded = true;
                        let depth_offset = 6 * i32::from(trace.reconstruction.bit_depth - 8);
                        let qp = i32::from(trace.block.qp_y) + depth_offset + offsets[c];
                        assert_eq!(tx.qp, (!lossless).then_some(qp));
                        assert_eq!(tx.kind == TransformKind::TransquantBypass, lossless);
                    } else {
                        local_zero |= block.residual.iter().any(|&r| r != 0);
                    }
                    if let Some(scale) = scale {
                        assert_eq!((c, *scale), (1, 2));
                        cross = true;
                    }
                    assert_eq!(trace.inputs.planes[c].issue, None);
                    let filter = &trace.filters.as_ref().unwrap().planes[c];
                    let value = filter.output()[filter.index_at((x, y)).unwrap()];
                    assert_eq!(frame.component_at(component, x, y), Some(value));
                }
                // Forward lift of the observed result must recover the input
                // to ACT, including any preceding cross-component prediction.
                for i in 0..inputs[0].len() {
                    let [g, b, r] = blocks.map(|block| block.residual[i]);
                    let average = (b + r) >> 1;
                    let shift = u8::from(!lossless);
                    assert_eq!(inputs[0][i], (g + average) >> 1);
                    assert_eq!(inputs[1][i] << shift, g - average);
                    assert_eq!(inputs[2][i] << shift, r - b);
                }
            }
        }
        assert!(coded && local_zero);
        assert_eq!(cross, offsets == [-2, -4, -6]);
    }
}

#[test]
fn palette_decisions_match_native_samples_and_have_no_prediction() {
    use analyzer_playback::reconstruction::PaletteSample;
    let mut reused_entry = false;
    let mut bypass_escape = false;
    let mut scaled_escape = false;
    let mut transposed = false;
    for bytes in [
        include_bytes!("../../../codec/hevc/tests/fixtures/scc-palette-mono.h265").as_slice(),
        include_bytes!("../../../codec/hevc/tests/fixtures/scc-palette-pps.h265").as_slice(),
        include_bytes!("../../../codec/hevc/tests/fixtures/scc-palette-422.h265").as_slice(),
        include_bytes!("../../../codec/hevc/tests/fixtures/scc-palette-wavefront.h265").as_slice(),
    ] {
        let (session, ids) = stream(bytes);
        let mut cursor = analyzer_decode::playback().video();
        let mut observed = false;
        for &id in ids.iter().rev() {
            assert!(cursor.supports_thumbnail(&session, id));
            let DecodeState::Ready(frame) = cursor.decode_frame(&session, id) else {
                panic!("missing palette frame")
            };
            let DecodeState::Ready(thumb) = cursor.decode_thumbnail(&session, id, || false) else {
                panic!("missing palette thumbnail")
            };
            assert_eq!(frame.planes, thumb.planes);
            for (x, y) in [
                (0, 0),
                (16, 0),
                (30, 15),
                (47, 63),
                (63, 63),
                (128, 123),
                (191, 191),
            ] {
                if x >= frame.width() || y >= frame.height() {
                    continue;
                }
                let trace = cursor
                    .trace_prediction(&session, id, &frame, (x, y), || false)
                    .unwrap();
                if trace.block.mode != Prediction::Palette {
                    continue;
                }
                observed = true;
                let Decision::Palette {
                    entries,
                    reused,
                    escape,
                    transpose,
                } = trace.unit.decision
                else {
                    panic!("missing palette")
                };
                transposed |= transpose;
                assert!(entries <= 64 && reused <= entries);
                for &component in frame.layout().components() {
                    let c = component as usize;
                    let block = trace.reconstruction.planes[c].as_ref().unwrap();
                    let ResidualSource::Palette(samples) = &block.source else {
                        panic!("missing palette decisions")
                    };
                    assert!(block.predictor.is_empty() && block.residual.is_empty());
                    assert_eq!(samples.len(), block.pre_filter.len());
                    for (sample, &pixel) in samples.iter().zip(&block.pre_filter) {
                        match *sample {
                            PaletteSample::Entry { index, predictor } => {
                                assert!(index < entries);
                                assert_eq!(predictor.is_some(), index < reused);
                                reused_entry |= predictor.is_some();
                            }
                            PaletteSample::Escape { value, qp } => {
                                assert!(escape);
                                if let Some(q) = qp {
                                    scaled_escape = true;
                                    let scale =
                                        [40u64, 45, 51, 57, 64, 72][usize::from(q % 6)] << (q / 6);
                                    assert_eq!(
                                        u64::from(pixel),
                                        ((u64::from(value) * scale + 32) >> 6)
                                            .min((1 << frame.source_bit_depth()) - 1)
                                    );
                                } else {
                                    bypass_escape = true;
                                    assert_eq!(pixel, value);
                                }
                            }
                        }
                    }
                    assert_eq!(trace.inputs.planes[c].issue, None);
                    let at = trace.component_sample(component).unwrap();
                    let filter = &trace.filters.as_ref().unwrap().planes[c];
                    let value = filter.output()[filter.index_at(at).unwrap()];
                    assert_eq!(frame.component_at(component, x, y), Some(value));
                }
            }
        }
        assert!(observed);
    }
    assert!(
        reused_entry && scaled_escape && bypass_escape && transposed,
        "{reused_entry} {scaled_escape} {bypass_escape} {transposed}"
    );
}

#[test]
fn extended_precision_seeks_keep_native_samples_filter_windows_and_prediction_scale() {
    // HM 20.0 reconstruction at display position (17,33). POC 8 occurs
    // second in decoding order for each random-access monochrome sample.
    let point = (17, 33);
    let mut inter = 0;
    for (data, depth, poc, expected) in [
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/420-9.h265").as_slice(),
            9,
            0,
            &[235][..],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/422-11.h265").as_slice(),
            11,
            0,
            &[909][..],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/mono13.h265").as_slice(),
            13,
            8,
            &[4723][..],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/444-14.h265").as_slice(),
            14,
            0,
            &[7420, 7165, 6864][..],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/mono15.h265").as_slice(),
            15,
            3,
            &[20426][..],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/mono16.h265").as_slice(),
            16,
            8,
            &[37410][..],
        ),
        (
            include_bytes!("../../../codec/hevc/tests/fixtures/444-16.h265").as_slice(),
            16,
            0,
            &[65534, 1, 65534][..],
        ),
    ] {
        let (session, ids) = stream(data);
        let mut decoder = analyzer_decode::playback().video();
        assert!(!ids.is_empty());
        let mut checked = false;
        for id in ids.into_iter().rev() {
            assert!(decoder.supports_thumbnail(&session, id));
            let DecodeState::Ready(frame) = decoder.decode_frame(&session, id) else {
                panic!("missing {depth}-bit frame {id:?}")
            };
            let thumb = decoder.decode_thumbnail(&session, id, || false);
            assert_eq!(thumb.frame().unwrap().planes, frame.planes);
            assert_eq!(frame.source_bit_depth(), depth);
            let histogram = frame.yuv_histogram();
            assert_eq!(histogram.bin_width, 1 << (depth - 6));
            assert_eq!(histogram.y_bins.iter().sum::<u32>(), 64 * 64);
            if session.picture_references(id).unwrap().poc == poc {
                for (&component, &value) in Component::ALL.iter().zip(expected) {
                    assert_eq!(frame.component_at(component, point.0, point.1), Some(value));
                }
                checked = true;
            }
            let trace = decoder
                .trace_prediction(&session, id, &frame, point, || false)
                .unwrap();
            assert_eq!(trace.reconstruction.bit_depth, depth);
            for &component in frame.layout().components() {
                let c = component as usize;
                let plane = &trace.inputs.planes[c];
                assert_eq!(plane.issue, None);
                for input in &plane.groups {
                    if let InputKind::Inter {
                        fractional_bits, ..
                    } = input.kind
                    {
                        inter += 1;
                        assert_eq!(fractional_bits, 2);
                    }
                }
                let at = frame.component_point(component, point).unwrap();
                let filter = &trace.filters.as_ref().unwrap().planes[c];
                assert_eq!(
                    Some(filter.output()[filter.index_at(at).unwrap()]),
                    frame.component_sample(component, at)
                );
            }
        }
        assert!(checked);
    }
    assert!(inter > 0);
}

// testsrc2=size=128x128:rate=12:duration=0.5, setfield=tff (or bff),separatefields.
// libx265 fast, YUV420p, interlace=tff (or bff), bframes=2:b-adapt=0:scenecut=0:
// open-gop=0:keyint=12:aud=1:hash=3:info=0:pools=none:frame-threads=1,
// tag hvc1, -video_track_timescale 24000 -use_editlist 0.
// FFprobe PTS = (POC + 2) * 1000 ticks, including the reorder delay.
#[test]
fn hevc_field_sequences_preserve_each_coded_picture_and_verify_its_own_hash() {
    use analyzer_core::{
        DisplayStructure, FieldAssociation,
        FieldParity::{Bottom, Top},
        SourceScan, TimingIndication,
    };
    use analyzer_playback::{PictureHashCheck, PictureHashMethod};
    const ORDER: [i64; 12] = [0, 3, 2, 1, 6, 5, 4, 9, 8, 7, 11, 10];
    for (data, first, second) in [
        (include_bytes!("field-tff.mp4").as_slice(), Top, Bottom),
        (include_bytes!("field-bff.mp4").as_slice(), Bottom, Top),
    ] {
        let session = analyzer_inputs::Inputs::from_bytes("fields.mp4", data.into(), None).unwrap();
        let ids = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), ORDER.len());
        let mut decoder = analyzer_decode::playback().video();
        for i in (0..ids.len()).chain([3, 10, 1, 0]) {
            let id = ids[i];
            let poc = ORDER[i];
            let reference = session
                .picture_references(id)
                .unwrap_or_else(|| panic!("missing {id:?}: {:?}", session.reference_error(id)));
            assert_eq!(reference.poc, poc);
            assert_eq!(
                session.presentation_time_us(id),
                Some((poc + 2) * 1_000_000 / 24)
            );
            let timing = reference.timing().unwrap();
            let parity = if poc % 2 == 0 { first } else { second };
            assert!(timing.field_sequence);
            assert_eq!(
                timing.structure(),
                Some(DisplayStructure::Field {
                    parity,
                    association: FieldAssociation::Unspecified
                })
            );
            let TimingIndication::Signalled(signal) = &timing.indication else {
                panic!("missing timing {timing:?}")
            };
            assert_eq!(signal.scan, SourceScan::Interlaced);
            assert!(!signal.duplicate);
            let unit = session.sub_unit(signal.unit).unwrap();
            assert_eq!(unit.frame_id, id);
            assert_eq!(
                (
                    signal.span.start.to_wire_bits(),
                    signal.span.end.to_wire_bits()
                ),
                (32, 39)
            );
            let raw = &data[unit.byte_range.clone()];
            assert_eq!(
                raw[signal.span.byte_range()],
                [if parity == Top { 0x11 } else { 0x21 }]
            );
            let state = decoder.decode_frame(&session, id);
            let DecodeState::Ready(frame) = state else {
                panic!("field {id:?}: {state:?}")
            };
            assert_eq!((frame.width(), frame.height()), (128, 64));
            assert_eq!(
                frame.picture_hash,
                Some(PictureHashCheck::Compared {
                    method: PictureHashMethod::Checksum,
                    y: true,
                    chroma: Some([true, true])
                })
            );
        }
    }
}

#[test]
#[ignore = "requires an independent ffmpeg HEVC decoder"]
fn hevc_field_planes_match_ffmpeg_by_output_poc() {
    for name in ["field-tff.mp4", "field-bff.mp4"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(name);
        let reference = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-threads", "1", "-i"])
            .arg(&path)
            .args([
                "-fps_mode",
                "passthrough",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap();
        assert!(reference.status.success());
        const SAMPLES: usize = 128 * 64 * 3 / 2;
        assert_eq!(reference.stdout.len(), 12 * SAMPLES);
        let session = analyzer_inputs::Inputs::open_file(path).unwrap();
        let mut decoder = analyzer_decode::playback().video();
        let mut seen = [false; 12];
        for record in session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        {
            let id = record.id;
            let poc = usize::try_from(session.picture_references(id).unwrap().poc).unwrap();
            assert!(!std::mem::replace(&mut seen[poc], true));
            let (DecodeState::Ready(frame), _) = decoder.decode_for_scan(&session, id, || false)
            else {
                panic!("missing native field {id:?}");
            };
            let actual = Component::ALL
                .into_iter()
                .flat_map(|c| frame.planes.samples(c));
            let expected = &reference.stdout[poc * SAMPLES..(poc + 1) * SAMPLES];
            assert!(
                actual.eq(expected.iter().copied().map(u16::from)),
                "{name} POC {poc}"
            );
        }
        assert!(seen.into_iter().all(|v| v));

        // The oracle's scanline order follows the fixture, independently
        // of the analyzer's pairing, row mapping and RGB conversion.
        let bottom_first = usize::from(name == "field-bff.mp4");
        let mut displayed = 0;
        for record in session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        {
            let poc = usize::try_from(session.picture_references(record.id).unwrap().poc).unwrap();
            if poc % 2 != 0 {
                assert!(!decoder.supports_thumbnail(&session, record.id));
                continue;
            }
            assert!(decoder.supports_thumbnail(&session, record.id));
            let DecodeState::Ready(woven) = decoder.decode_thumbnail(&session, record.id, || false)
            else {
                panic!("missing display {name} POC {poc}");
            };
            assert_eq!((woven.width(), woven.height()), (128, 128));
            assert!(woven.picture_hash.is_none());
            assert!(woven.blocks.is_none());
            let mut offset = poc * SAMPLES;
            for (component, (width, height)) in
                Component::ALL
                    .into_iter()
                    .zip([(128, 64), (64, 32), (64, 32)])
            {
                let mut samples = woven.planes.samples(component);
                for row in 0..2 * height {
                    let field = (row % 2) ^ bottom_first;
                    let start = offset + field * SAMPLES + row / 2 * width;
                    assert!(
                        samples
                            .by_ref()
                            .take(width)
                            .eq(reference.stdout[start..start + width]
                                .iter()
                                .copied()
                                .map(u16::from)),
                        "{name} POC {poc} {component:?} row {row}"
                    );
                }
                assert!(samples.next().is_none());
                offset += width * height;
            }
            displayed += 1;
        }
        assert_eq!(displayed, 6);
    }
}

// The first IDR of field-tff.mp4, remuxed with hevc_mp4toannexb, -muxdelay
// 0 -muxpreload 0 -f mpegts. Repacketize the 1411 PES bytes as 115, seven
// times 184 and 8 bytes, padding adaptation fields and preserving PCR.
// This splits the picture-timing NAL header, slice and checksum payload.
#[test]
fn hevc_ts_fragments_bind_timing_slice_inspection_and_hash_to_the_same_picture() {
    use analyzer_core::{ByteBacking, DisplayStructure, FieldParity, TimingIndication};
    let input = include_bytes!("field-fragments.ts");
    let session =
        analyzer_inputs::Inputs::from_bytes("sample.ts", input.as_slice().into(), None).unwrap();
    let id = FrameId(1);
    let picture = session.picture_references(id).unwrap();
    let timing = picture.timing().unwrap();
    assert!(matches!(
        timing.structure(),
        Some(DisplayStructure::Field {
            parity: FieldParity::Top,
            ..
        })
    ));
    let TimingIndication::Signalled(info) = &timing.indication else {
        panic!()
    };
    let prefix = analyzer_inputs::hevc_unit_backing(&session, id, info.unit).unwrap();
    let ByteBacking::Reassembled {
        bytes,
        source_ranges,
    } = &prefix
    else {
        panic!("{prefix:?}")
    };
    assert_eq!(source_ranges.len(), 2);
    assert_eq!(source_ranges[0].len(), 1);
    assert_eq!(bytes[info.span.byte_range()], [0x11]);
    assert_eq!(prefix.local_byte(source_ranges[1].start + 3), Some(4));

    let playback = analyzer_decode::playback();
    let slice = picture.slices[0].sub_unit_id;
    let inspect = playback.unit_inspector(&session, slice).unwrap();
    let unit = session.sub_unit(slice).unwrap();
    let view = inspect(&session, unit, None, &mut || false).unwrap();
    assert!(view.error_message.is_none(), "{:?}", view.error_message);
    assert!(view.tree.find_by_path("slice_segment_data").is_some());
    assert!(view.backing.byte_len() < unit.byte_range.len());
    assert!(
        inspect(
            &session,
            unit,
            Some(InspectFocus::Byte(view.backing.byte_len())),
            &mut || false
        )
        .is_err()
    );

    let suffix = *session.frame(id).unwrap().sub_units.last().unwrap();
    let ByteBacking::Reassembled { source_ranges, .. } =
        analyzer_inputs::hevc_unit_backing(&session, id, suffix).unwrap()
    else {
        panic!()
    };
    assert_eq!(source_ranges.len(), 2);
    let decode = |s: &AnalysisSession| {
        let DecodeState::Ready(frame) = playback.video().decode_frame(s, id) else {
            panic!()
        };
        frame
    };
    let raw = decode(&session);
    assert!(raw.picture_hash.as_ref().unwrap().is_verified());
    let mut changed = input.to_vec();
    changed[source_ranges[1].end - 2] ^= 1;
    let broken = analyzer_inputs::Inputs::from_bytes("changed.ts", changed.into(), None).unwrap();
    let also = decode(&broken);
    assert_eq!(raw.planes, also.planes);
    assert!(matches!(
        also.picture_hash,
        Some(analyzer_playback::PictureHashCheck::Compared {
            y: true,
            chroma: Some([true, false]),
            ..
        })
    ));
}

#[test]
fn hidden_hevc_reference_never_consumes_a_warm_display_cursor() {
    // weighted.h265 remuxed to hvc1, enabling output_flag_present_flag in
    // the PPS and inserting pic_output_flag = [1,0,1] before the POC syntax.
    // Unchanged CABAC data. FFmpeg emits pictures 0 and 2 bit-exactly.
    let session = analyzer_inputs::Inputs::from_bytes(
        "hidden.mp4",
        include_bytes!("weighted-hidden.mp4").as_slice().into(),
        None,
    )
    .unwrap();
    let [first, hidden, last] = [1, 2, 3].map(FrameId);
    assert!(
        session
            .picture_references(hidden)
            .unwrap()
            .output_suppressed()
    );
    assert!(
        session
            .picture_references(last)
            .unwrap()
            .slots()
            .any(|slot| *slot == Some(hidden))
    );
    let mut cursor = analyzer_decode::playback().video();
    assert!(matches!(
        cursor.decode_frame(&session, first),
        DecodeState::Ready(_)
    ));
    let DecodeState::Undecodable { missing_prereq, .. } = cursor.decode_frame(&session, hidden)
    else {
        panic!("reference without output must not produce a preview")
    };
    assert_eq!(missing_prereq.frame_id(), hidden);
    assert_eq!(missing_prereq.stage(), "hevc.output");
    let mut warm = 0;
    let DecodeState::Ready(frame) = cursor.decode_cancellable(&session, last, || {
        warm += 1;
        false
    }) else {
        panic!("dependent must reconstruct its hidden reference")
    };
    let mut cold = 0;
    let fresh = analyzer_decode::playback()
        .video()
        .decode_cancellable(&session, last, || {
            cold += 1;
            false
        });
    assert!(warm < cold, "warm={warm} cold={cold}");
    assert_eq!(fresh.frame(), Some(&frame));
    let (original, ids) = stream(WEIGHTED);
    let reference = analyzer_decode::playback()
        .video()
        .decode_frame(&original, ids[2]);
    assert_eq!(frame.planes, reference.frame().unwrap().planes);
}

#[test]
fn hev1_configuration_is_effective_inside_the_first_paired_sample() {
    // Reuse the original PPS, sent in the first sample. Make the old hvcC
    // version distinct by toggling constrained_intra_pred_flag. Single
    // chunk, unchanged offset, all subsequent samples keep their contents.
    let base = include_bytes!("field-tff.mp4");
    let mut bytes = base.to_vec();
    assert_eq!(&base[7591..7595], b"hvc1");
    bytes[7591..7595].copy_from_slice(b"hev1");
    bytes[7779] &= 0x7f; // PPS array no longer complete.
    bytes[7787] ^= 0x08;
    let pps = &base[7784..7791];
    let added = 4 + pps.len() as u32;
    for offset in [36, 8076] {
        // mdat size, stsz[0]
        let size = u32::from_be_bytes(base[offset..offset + 4].try_into().unwrap());
        bytes[offset..offset + 4].copy_from_slice(&(size + added).to_be_bytes());
    }
    bytes.splice(
        44..44,
        (pps.len() as u32)
            .to_be_bytes()
            .into_iter()
            .chain(pps.iter().copied()),
    );
    let session = analyzer_inputs::Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap();
    let graph = session.presentation();
    let first = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    let physical = graph.sample_for_record(first).unwrap();
    let active = graph.sample_for_decode(first).unwrap();
    assert_ne!(physical.configuration, active.configuration);
    let pair = graph.field_pair(first).unwrap_or_else(|| {
        panic!(
            "missing pair at {first:?}: {:?}",
            graph.field_mismatch(first)
        )
    });
    assert_eq!(
        graph
            .sample_for_decode(pair.second())
            .unwrap()
            .configuration,
        active.configuration
    );
    let mut decoder = analyzer_decode::playback().video();
    let DecodeState::Ready(woven) = decoder.decode_thumbnail(&session, first, || false) else {
        panic!("expected both fields with the in-band PPS");
    };
    let expected =
        analyzer_inputs::Inputs::from_bytes("original.mp4", base.as_slice().into(), None).unwrap();
    let baseline =
        analyzer_decode::playback()
            .video()
            .decode_thumbnail(&expected, FrameId(1), || false);
    assert_eq!(woven.planes, baseline.frame().unwrap().planes);
}

#[test]
fn hev1_new_generation_splits_fields_even_if_the_active_pps_is_unchanged() {
    let base = include_bytes!("field-tff.mp4");
    let mut bytes = base.to_vec();
    bytes[7591..7595].copy_from_slice(b"hev1");
    bytes[7779] &= 0x7f;
    // Same PPS syntax with pps_pic_parameter_set_id = 1. Insert after
    // the AUD in sample 2 (POC 2). Both fields still activate PPS 0.
    let pps = [0, 0, 0, 7, 0x44, 1, 0x50, 0x5c, 0xad, 0x08, 0x90];
    for offset in [36, 8076 + 2 * 4] {
        let size = u32::from_be_bytes(base[offset..offset + 4].try_into().unwrap());
        bytes[offset..offset + 4].copy_from_slice(&(size + pps.len() as u32).to_be_bytes());
    }
    bytes.splice(2363..2363, pps);
    let session = analyzer_inputs::Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap();
    let graph = session.presentation();
    let id = |poc| {
        session
            .frames
            .iter()
            .find(|f| {
                session
                    .picture_references(f.id)
                    .is_some_and(|picture| picture.poc == poc)
            })
            .unwrap()
            .id
    };
    let (first, second) = (id(2), id(3));
    assert_ne!(
        graph.sample_for_decode(first).unwrap().configuration,
        graph.sample_for_decode(second).unwrap().configuration
    );
    use analyzer_inputs::Movie;
    assert_ne!(
        session.mp4_record(first).unwrap().source.generation,
        session.mp4_record(second).unwrap().source.generation
    );
    assert_eq!(
        graph.field_mismatch(first),
        Some(analyzer_core::presentation::FieldMismatch::Configuration)
    );
    assert!(graph.field_pair(second).is_none());
}

#[test]
fn flv_repeated_sequence_header_keeps_reordered_fields_on_the_same_timeline() {
    let base = include_bytes!("field-tff.mp4");
    let mut bytes = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
    let mut tag = |time: u8, header: &[u8], payload: &[u8]| {
        let size = (header.len() + payload.len()) as u32;
        bytes.push(9);
        bytes.extend_from_slice(&size.to_be_bytes()[1..]);
        bytes.extend_from_slice(&[0, 0, time, 0, 0, 0, 0]);
        bytes.extend_from_slice(header);
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&(11 + size).to_be_bytes());
    };
    let config = &base[7681..7802];
    tag(0, b"\x90hvc1", config);
    tag(0, b"\x93hvc1", &base[44..1335]);
    // POC 3's bottom field precedes POC 2's top field in decode order.
    let mut bottom = base[1335..2356].to_vec();
    let mut top = base[2356..2681].to_vec();
    bottom[15] = 0xa1;
    top[15] = 0xb1;
    tag(42, b"\xa1hvc1\0\0\x53", &bottom);
    tag(83, b"\x90hvc1", config);
    tag(83, b"\xa3hvc1", &top);
    let session = analyzer_inputs::Inputs::from_bytes("fields.flv", bytes.into(), None).unwrap();
    let graph = session.presentation();
    let (first, second) = (FrameId(4), FrameId(2));
    assert_ne!(
        graph.sample_for_decode(first).unwrap().configuration,
        graph.sample_for_decode(second).unwrap().configuration
    );
    assert_eq!(
        graph.field_pair(first).map(|p| p.second()),
        Some(second),
        "{:?}",
        graph.field_mismatch(first)
    );
    check_woven_field_pair(&session, first);
}

#[test]
fn explicit_raw_field_pair_weaves_across_a_repeated_pps_without_a_container_sample() {
    let base = include_bytes!("field-tff.mp4");
    let mut bytes = Vec::new();
    for unit in [
        &base[7709..7733],
        &base[7738..7779],
        &base[7784..7791],
        &base[48..54],
        &base[58..1313],
        &base[1317..1335],
        &[0x4e, 1, 1, 1, 0xa1, 0x80],
        &base[1356..2334],
        &base[2338..2356],
        &base[7784..7791],
        &[0x4e, 1, 1, 1, 0xb1, 0x80],
        &base[2377..2659],
        &base[2663..2681],
    ] {
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(unit);
    }
    let session = analyzer_inputs::Inputs::from_source(
        ByteSource::from_bytes("fields.h265", bytes.into()),
        analyzer_inputs::formats::HEVC_ANNEX_B,
    )
    .unwrap();
    let first = session
        .frames
        .iter()
        .find_map(|f| session.presentation().field_pair(f.id))
        .unwrap()
        .first();
    assert!(session.presentation().sample_for_decode(first).is_none());
    check_woven_field_pair(&session, first);
}

fn check_woven_field_pair(session: &AnalysisSession, first: FrameId) {
    let base = include_bytes!("field-tff.mp4");
    let expected =
        analyzer_inputs::Inputs::from_bytes("original.mp4", base.as_slice().into(), None).unwrap();
    let baseline =
        analyzer_decode::playback()
            .video()
            .decode_thumbnail(&expected, FrameId(3), || false);
    let actual = analyzer_decode::playback()
        .video()
        .decode_thumbnail(session, first, || false);
    let DecodeState::Ready(woven) = actual else {
        panic!("{actual:?}");
    };
    assert_eq!(woven.planes, baseline.frame().unwrap().planes);
}
