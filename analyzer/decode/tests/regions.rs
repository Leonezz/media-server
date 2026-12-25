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
