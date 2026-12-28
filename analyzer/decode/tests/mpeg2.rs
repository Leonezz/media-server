//! The two FFmpeg fixtures carry the same twelve 16x16 YUV420P frames
//! (-r 25 -c:v mpeg2video -bf 2 -g 6 -q:v 3 -sc_threshold 1000000000).
//! Every 8x8 block is constant. FFmpeg's independent decode reproduces
//! the input values below exactly, including the open-group B pictures.
use analyzer_core::FrameKind;
use analyzer_inputs::{Inputs, Movie, codecs, indexed_h262_sample, indexed_video_color};
use analyzer_playback::{DecodeState, PlaneLayout, VideoDecoder, reconstruction::Component};
use tokio_util::bytes::Bytes;

const MP4: &[u8] = include_bytes!("h262-replay.mp4");
const MKV: &[u8] = include_bytes!("h262-replay.mkv");

#[test]
fn decoding_order_and_random_seeks_match_every_native_sample_and_pts() {
    for (name, bytes) in [("replay.mp4", MP4), ("replay.mkv", MKV)] {
        let s = Inputs::from_bytes(name, Bytes::from_static(bytes), None).unwrap();
        let track = s.tracks[0].id;
        let playback = analyzer_decode::playback();
        assert_eq!(s.tracks[0].codec, codecs::MPEG2_VIDEO);
        let ids = s
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect::<Vec<_>>();
        assert_eq!(
            ids.len(),
            12,
            "{name} {:?}",
            s.frames.iter().map(|f| &f.summary).collect::<Vec<_>>()
        );
        assert_eq!(s.indexed_samples(track), 12);
        assert!(
            playback.can_preview(&s, track),
            "{:?}",
            s.track_capabilities(track)
        );
        assert_eq!(s.presentation().pictures().len(), 12);
        assert_eq!(s.presentation().displays().len(), 12);
        let mut cursor = playback.video();
        let order = [0u16, 3, 1, 2, 6, 4, 5, 9, 7, 8, 11, 10];
        let anchors = [0, 0, 0, 0, 4, 0, 0, 4, 4, 4, 10, 4];
        for i in (0..12).chain([11, 5, 9, 0, 7, 4, 6, 1, 10, 3, 2, 8]) {
            let id = ids[i];
            let display = order[i];
            let frame = s.frame(id).unwrap();
            assert_eq!(frame.kind == FrameKind::VideoKey, matches!(i, 0 | 4 | 10));
            assert_eq!(
                indexed_h262_sample(&s, id).unwrap().replay_anchor(),
                Some(ids[anchors[i]])
            );
            let time = 40 * i64::from(display);
            // The MP4 edit starts at DTS -40 ms. The shared normalized
            // timeline shifts both clocks, preserving their difference.
            let pts = if let Some(mp4) = s.mp4_record(id) {
                assert_eq!(mp4.edited_ns.unwrap().1, i128::from(time) * 1_000_000);
                time + 40
            } else {
                time
            };
            assert_eq!(
                s.presentation_at_or_before(track, pts),
                Some(id),
                "{name} at {display}"
            );
            assert!(cursor.supports_thumbnail(&s, id));
            let state = cursor.decode_frame(&s, id);
            let DecodeState::Ready(p) = state else {
                panic!("{name} {i} {state:?}")
            };
            assert_eq!(
                (p.width(), p.height(), p.layout()),
                (16, 16, PlaneLayout::Yuv420)
            );
            assert_eq!(p.pts_ms, pts);
            assert_eq!(Some(p.color.coded()), indexed_video_color(&s, id));
            assert!(p.blocks.is_none());
            for component in Component::ALL {
                let samples = p.planes.samples(component);
                assert_eq!(
                    samples.len(),
                    if component == Component::Y { 256 } else { 64 }
                );
                for (at, actual) in samples.enumerate() {
                    let expected = match component {
                        Component::Y => {
                            32 + ((display * 10
                                + (at as u16 % 16) / 8 * 64
                                + (at as u16 / 128) * 32)
                                % 177)
                        }
                        Component::Cb => 90 + display * 3,
                        Component::Cr => 168 - display * 5,
                    };
                    assert_eq!(
                        actual, expected,
                        "{name} sample {i} display {display} {component:?} {at}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_cancelled_replay_does_not_publish_partial_references() {
    use yams_diagnostics::Diagnostic;
    let s = Inputs::from_bytes("cancel.mkv", Bytes::from_static(MKV), None).unwrap();
    let mut cursor = analyzer_decode::playback().video();
    let target = s
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoDelta)
        .nth(3)
        .unwrap()
        .id;
    let mut polls = 0;
    let (state, blocked) = cursor.decode_for_scan(&s, target, || {
        polls += 1;
        polls == 5
    });
    let DecodeState::Undecodable { missing_prereq, .. } = state else {
        panic!("{state:?}")
    };
    assert_eq!(
        missing_prereq.diagnostic().unwrap().code(),
        "video.cancelled"
    );
    assert_eq!(blocked, None);
    let DecodeState::Ready(picture) = cursor.decode_frame(&s, target) else {
        panic!()
    };
    assert_eq!(picture.planes.samples(Component::Y).next(), Some(72));
}

#[test]
fn a_broken_reference_retains_the_cause_and_does_not_poison_the_next_restart() {
    let mut damaged = MP4.to_vec();
    let original = Inputs::from_bytes("known.mp4", Bytes::from_static(MP4), None).unwrap();
    let pictures = original
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .collect::<Vec<_>>();
    let broken = pictures[1];
    let bytes = &mut damaged[broken.payload_range.clone()];
    let start = bytes.windows(4).position(|w| w == b"\0\0\x01\x01").unwrap();
    // Keep all start codes and container sizes intact. Only the lazy
    // slice reader should see the forbidden zero quantiser scale.
    bytes[start + 4] = 0;
    let s = Inputs::from_bytes("damaged.mp4", damaged.into(), None).unwrap();
    assert!(!s.frame(broken.id).unwrap().is_corrupted);
    let mut cursor = analyzer_decode::playback().video();
    let (state, blocked) = cursor.decode_for_scan(&s, pictures[2].id, || false);
    let DecodeState::Undecodable { missing_prereq, .. } = state else {
        panic!("{state:?}")
    };
    assert_eq!(blocked, Some(broken.id));
    assert_eq!(missing_prereq.frame_id(), broken.id);
    assert!(
        yams_diagnostics::find_source::<codec_mpeg_video::VideoError>(&missing_prereq).is_some()
    );
    // The first B after this open group still needs the earlier P.
    assert!(cursor.decode_frame(&s, pictures[5].id).frame().is_none());
    for i in [4, 7, 11] {
        assert!(
            matches!(
                cursor.decode_frame(&s, pictures[i].id),
                DecodeState::Ready(_)
            ),
            "picture {i}"
        );
    }
}

#[test]
fn explicit_actions_must_belong_to_the_selected_record() {
    let s = Inputs::from_bytes("selection.mp4", Bytes::from_static(MP4), None).unwrap();
    let mut cursor = analyzer_decode::playback().video();
    let graph = s.presentation();
    let first = &graph.displays()[0];
    let second = &graph.displays()[1];
    let record = graph.action(first.trigger).unwrap().record;
    assert!(
        cursor
            .decode_selection(&s, record, Some(second.trigger), || false)
            .frame()
            .is_none()
    );
    let state = cursor.decode_selection(&s, record, Some(first.trigger), || false);
    assert!(matches!(state, DecodeState::Ready(_)));
}
