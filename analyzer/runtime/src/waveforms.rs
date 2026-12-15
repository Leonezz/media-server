//! Small amplitude previews for the visible part of the filmstrip. No
//! spectrum, audio output device, or selected-frame decode state is involved.
use std::sync::atomic::{AtomicBool, Ordering};

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_decode::{AudioDecoder, SessionAudioDecoder};

pub const BINS: usize = 32;
pub type Envelope = [f32; BINS];

/// Return a negative cache entry for a frame that failed to decode. Silence
/// is represented only by a successfully measured, all-zero envelope.
pub fn measure(
    session: &AnalysisSession,
    frames: &[FrameId],
    cancel: &AtomicBool,
) -> Vec<(FrameId, Option<Envelope>)> {
    let mut decoder = SessionAudioDecoder::default();
    frames
        .iter()
        .copied()
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .map(|id| {
            let waveform = decoder
                .decode_audio(session, id)
                .ok()
                .filter(|pcm| !pcm.samples.is_empty() && pcm.samples.iter().all(|s| s.is_finite()))
                .and_then(|pcm| pcm.peak_envelope(BINS).try_into().ok());
            (id, waveform)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{FrameKind, demo};

    #[test]
    fn filmstrip_tracks_real_pcm_and_never_substitutes_size_or_silence() {
        let s =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let ids = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| f.id)
            .collect::<Vec<_>>();
        let off = AtomicBool::new(false);
        let result = measure(&s, &ids, &off);
        assert!(result.len() > 2);
        assert!(result.iter().all(|(_, peaks)| peaks.is_some()));
        assert!(result.windows(2).any(|w| w[0].1 != w[1].1));
        let mut decoder = SessionAudioDecoder::default();
        for (id, peaks) in result {
            let pcm = decoder.decode_audio(&s, id).unwrap();
            let expected = pcm.samples.iter().map(|s| s.abs()).fold(0., f32::max);
            assert_eq!(peaks.unwrap().into_iter().fold(0., f32::max), expected);
        }
        assert_eq!(measure(&s, &[FrameId(0)], &off)[0].1, None);
        assert!(measure(&s, &ids, &AtomicBool::new(true)).is_empty());
    }
}
