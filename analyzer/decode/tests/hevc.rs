use analyzer_core::{AnalysisSession, ByteSource, FrameId, FrameKind, InputFormat};
use analyzer_decode::{DecodeState, HybridVideoDecoder, VideoDecoder};
use tokio_util::bytes::Bytes;

// libx265, 10 YUV420 pictures, 94x62 cropped from 96x64, two slices per picture.
// pools=1:frame-threads=1:info=0:keyint=8:min-keyint=8:scenecut=0:bframes=3:
// b-adapt=0:open-gop=1:repeat-headers=1:slices=2:ctu=32:qp=24:no-sao=1:no-deblock=1
// FFprobe pkt_pos maps the FFmpeg rawvideo output to these decoding-order POCs.
const OPEN_GOP: &[u8] = include_bytes!("open_gop.h265");
const POCS: [u8; 10] = [0, 4, 2, 1, 3, 8, 6, 5, 7, 9];

fn stream(bytes: &'static [u8]) -> (AnalysisSession, Vec<FrameId>) {
    let source = ByteSource::from_bytes("open_gop.h265", Bytes::from_static(bytes));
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
    assert!(matches!(
        decoder.decode_frame(&incomplete, b.id),
        DecodeState::Undecodable { .. }
    ));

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
