//! Region providers must reproduce the same observation from the scan
//! map as from a full capture, without changing that map or the cursor.
mod common;

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_decode::{DecodeState, DecodedVideoFrame, VideoDecoder, playback};
use analyzer_inputs::Inputs;
use analyzer_playback::{PredictionError, reconstruction::Component, regions::EvidenceError};

fn open(input: &'static [u8]) -> AnalysisSession {
    Inputs::from_bytes("test.ivf", input.into(), None).unwrap()
}

fn ready(state: DecodeState) -> DecodedVideoFrame {
    let DecodeState::Ready(frame) = state else {
        panic!("Expected a display, got {state:?}")
    };
    frame
}

#[test]
fn selected_transform_matches_full_capture_and_rejects_stale_or_cancelled_replays() {
    let mut cursor = playback().video();
    let av1 = include_bytes!("av1-ref.ivf").as_slice();
    let vp9 = include_bytes!("vp9-refs.ivf").as_slice();
    for (input, index, point, component) in [
        (av1, 1, (81, 66), Component::Y),
        (av1, 8, (121, 66), Component::Y),
        (av1, 0, (49, 2), Component::Cb),
        (
            include_bytes!("av1-grain.ivf").as_slice(),
            1,
            (47, 28),
            Component::Cr,
        ),
        (
            include_bytes!("av1-sr.ivf").as_slice(),
            1,
            (39, 31),
            Component::Cb,
        ),
        (vp9, 1, (80, 64), Component::Y),
        (vp9, 2, (80, 64), Component::Cb),
        (vp9, 4, (125, 90), Component::Cr),
        (
            include_bytes!("vp9-12.ivf").as_slice(),
            1,
            (65, 49),
            Component::Cb,
        ),
    ] {
        let session = open(input);
        let id = FrameId(index);
        let full = ready(cursor.decode_frame(&session, id));
        let expected = full
            .blocks
            .as_ref()
            .unwrap()
            .regions()
            .unwrap()
            .sample(point, component)
            .unwrap();
        let scan = ready(cursor.decode_for_scan(&session, id, || false).0);
        let probe = scan.blocks.as_ref().unwrap().regions().unwrap();
        assert_eq!(
            probe.sample(point, component),
            Err(EvidenceError::NotCaptured)
        );
        let replay = probe.sample_replay().expect("point replay from blocks");
        let sample = replay(&session, id, &scan, point, component, &mut || false).unwrap();
        assert_eq!(sample, expected);
        assert!(
            replay(
                &session,
                id,
                &scan,
                (scan.width(), 0),
                component,
                &mut || false
            )
            .is_err()
        );
        assert!(replay(&open(input), id, &scan, point, component, &mut || false).is_err());
        assert!(
            matches!(replay(&session,id,&scan,point,component,&mut || true),Err(PredictionError::Replay(error)) if error.stage()=="sample.replay")
        );
        let mut mismatch = scan.clone();
        common::flip_low_bit(&mut mismatch, Component::Cr);
        assert!(matches!(
            replay(&session, id, &mismatch, point, component, &mut || false),
            Err(PredictionError::Unavailable(_))
        ));
        assert_eq!(
            probe.sample(point, component),
            Err(EvidenceError::NotCaptured)
        );
    }
}

#[test]
fn a_reference_replay_reads_the_hidden_producer_without_requesting_a_display() {
    use analyzer_core::presentation::PictureId;
    use analyzer_playback::regions::ProducerCapture;
    for (data, record, point, hidden) in [
        (
            include_bytes!("vp8-altref.ivf").as_slice(),
            2,
            (80, 16),
            PictureId(1),
        ),
        (
            include_bytes!("vp9-refs.ivf").as_slice(),
            1,
            (80, 64),
            PictureId(1),
        ),
        (
            include_bytes!("av1-ref.ivf").as_slice(),
            1,
            (81, 66),
            PictureId(4),
        ),
    ] {
        let session = open(data);
        let picture = ready(playback().video().decode_frame(&session, FrameId(record)));
        let map = picture.blocks.as_ref().unwrap().regions().unwrap();
        let source = map.dependency_source().unwrap();
        let sample = map.sample(point, Component::Y).unwrap();
        let input = sample
            .inputs
            .iter()
            .find(|i| i.picture == Some(hidden))
            .unwrap();
        let read = input.reads[0];
        let producer = session.presentation().picture(hidden).unwrap().producer;
        assert!(
            session
                .presentation()
                .action(producer)
                .unwrap()
                .display
                .is_none()
        );
        let mut full = None;
        for how in [
            ProducerCapture::Samples,
            ProducerCapture::Point {
                component: input.component,
                at: read.at,
            },
        ] {
            let replay = (source.replay)(&session, hidden, how, &mut || false).unwrap();
            let regions = replay.regions().unwrap();
            let identity = regions.dependency_source().unwrap();
            assert_eq!(identity.picture, hidden);
            assert_eq!(identity.trigger, None);
            let sample = regions.sample(read.at, input.component).unwrap();
            let value = sample
                .stages
                .last()
                .map_or(sample.block.pre_filter[sample.selected], |stage| {
                    stage.values[sample.selected]
                });
            assert_eq!(read.value, value);
            if let Some(previous) = full {
                assert_eq!(previous, sample);
            }
            full = Some(sample);
        }
        assert!(matches!(
            (source.replay)(&session, hidden, ProducerCapture::Samples, &mut || true),
            Err(PredictionError::Replay(_))
        ));
    }
}
