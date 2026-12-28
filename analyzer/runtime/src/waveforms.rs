//! Small amplitude previews for the visible part of the filmstrip. No
//! spectrum, audio output device, or selected-frame decode state is involved.
use std::sync::atomic::{AtomicBool, Ordering};

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::AudioDecoder;

pub const BINS: usize = 32;
pub type Envelope = [Option<f32>; BINS];

/// Return a negative cache entry for a frame that failed to decode. Silence
/// is represented only by a successfully measured, all-zero envelope.
pub fn measure(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    program: Option<analyzer_app::AudioTrackProgram>,
    frames: &[FrameId],
    cancel: &AtomicBool,
) -> Vec<(FrameId, Option<Envelope>)> {
    let mut decoder = playback.audio();
    frames
        .iter()
        .copied()
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .map(|id| {
            decoder.select_program(program.and_then(|p| p.for_track(session.frame(id)?.track_id)));
            let waveform = decoder
                .decode_request(
                    session,
                    id,
                    analyzer_playback::AudioPurpose::Pcm,
                    &mut || cancel.load(Ordering::Relaxed),
                )
                .ok()
                .filter(|pcm| {
                    !pcm.samples.is_empty()
                        && pcm.valid_gaps()
                        && pcm.samples.iter().all(|s| s.is_finite())
                })
                .and_then(|pcm| pcm.peak_envelope(BINS).try_into().ok());
            (id, waveform)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::{FrameKind, demo};

    #[test]
    fn filmstrip_uses_the_selected_programme_only_on_its_own_track() {
        let bytes: &[u8] = include_bytes!("../../decode/tests/programs.eac3");
        let s = analyzer_inputs::Inputs::from_bytes("programs.eac3", bytes.into(), None).unwrap();
        let ids = [FrameId(0), FrameId(1)];
        let active = AtomicBool::new(false);
        let capture =
            |selection| measure(analyzer_decode::playback(), &s, selection, &ids, &active);
        let primary = capture(None);
        let choice = analyzer_app::AudioTrackProgram {
            track: s.frames[0].track_id,
            program: analyzer_playback::AudioProgram::Complete(1),
        };
        let alternate = capture(Some(choice));
        assert!(alternate.iter().all(|(_, data)| data.is_some()));
        assert_ne!(primary, alternate);
        assert_eq!(
            primary,
            capture(Some(analyzer_app::AudioTrackProgram {
                track: analyzer_core::TrackId(42),
                ..choice
            }))
        );
    }

    #[test]
    fn filmstrip_tracks_real_pcm_and_never_substitutes_size_or_silence() {
        let s = analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
            .unwrap();
        let ids = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| f.id)
            .collect::<Vec<_>>();
        let off = AtomicBool::new(false);
        let result = measure(analyzer_decode::playback(), &s, None, &ids, &off);
        assert!(result.len() > 2);
        assert!(result.iter().all(|(_, peaks)| peaks.is_some()));
        assert!(result.windows(2).any(|w| w[0].1 != w[1].1));
        let mut decoder = analyzer_decode::playback().audio();
        for (id, peaks) in result {
            let pcm = decoder.decode_audio(&s, id).unwrap();
            let expected = pcm.samples.iter().map(|s| s.abs()).fold(0., f32::max);
            assert_eq!(
                peaks.unwrap().into_iter().flatten().fold(0., f32::max),
                expected
            );
        }
        assert_eq!(
            measure(analyzer_decode::playback(), &s, None, &[FrameId(0)], &off)[0].1,
            None
        );
        assert!(
            measure(
                analyzer_decode::playback(),
                &s,
                None,
                &ids,
                &AtomicBool::new(true)
            )
            .is_empty()
        );
    }
}
