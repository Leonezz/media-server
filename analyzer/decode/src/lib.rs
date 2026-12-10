pub mod diagnostic;
pub mod errors;
pub mod frame;
pub mod traits;

pub use diagnostic::DiagnosticSoftwareDecoder;
pub use errors::{DecodeError, DecodeResult};
pub use frame::{
    ChannelView, DecodedAudioChunk, DecodedVideoFrame, PixelSample, YuvHistogram, yuv_bt709_to_rgb,
};
pub use traits::{AudioDecoder, DecodeState, VideoDecoder};

#[cfg(test)]
mod tests {
    use analyzer_core::{AnalysisSession, FrameKind, demo};

    use super::*;

    #[test]
    fn test_yuv_bt709_conversion_probe_and_histogram() {
        let raw = demo::build_demo_flv_bytes();
        let session = AnalysisSession::from_bytes("demo.flv", raw, None).unwrap();
        let mut decoder = DiagnosticSoftwareDecoder::new();

        let idr = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let DecodeState::Ready(frame) = decoder.decode_frame(&session, idr.id) else {
            panic!("expected Ready decode for clean IDR");
        };

        let sample = frame.probe_pixel(10, 10).unwrap();
        assert!(sample.r > 150 && sample.g > 150 && sample.b > 150);

        let rgba = frame.to_rgba(ChannelView::LumaY);
        let bgra = frame.to_bgra(ChannelView::Rgb);
        assert_eq!(rgba.len(), (frame.width * frame.height * 4) as usize);
        assert_eq!(bgra.len(), rgba.len());

        // Channel swaps R<->B properly between RGBA and BGRA
        let rgba_rgb = frame.to_rgba(ChannelView::ChromaV);
        let bgra_v = frame.to_bgra(ChannelView::ChromaV);
        assert_eq!(rgba_rgb[0], bgra_v[2]);
        assert_eq!(rgba_rgb[2], bgra_v[0]);

        let hist = frame.yuv_histogram();
        let sum_y: u32 = hist.y_bins.iter().sum();
        assert_eq!(sum_y, frame.width * frame.height);
    }

    #[test]
    fn test_decode_corrupted_and_undecodable_states() {
        let raw = demo::build_demo_flv_bytes();
        let session = AnalysisSession::from_bytes("demo.flv", raw, None).unwrap();
        let mut decoder = DiagnosticSoftwareDecoder::new();

        let prop_frame = session
            .frames
            .iter()
            .find(|f| f.is_error_propagated)
            .unwrap();
        match decoder.decode_frame(&session, prop_frame.id) {
            DecodeState::CorruptedBestEffort { reason, .. } => {
                assert!(reason.contains("propagated"));
            }
            other => panic!("expected CorruptedBestEffort, got {other:?}"),
        }

        let audio_frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        match decoder.decode_frame(&session, audio_frame.id) {
            DecodeState::Undecodable {
                nearest_keyframe, ..
            } => {
                assert!(nearest_keyframe.is_some());
            }
            other => panic!("expected Undecodable for audio frame on video canvas, got {other:?}"),
        }

        let chunk = decoder.decode_audio(&session, audio_frame.id).unwrap();
        assert_eq!(chunk.peak_envelope(16).len(), 16);
    }
}
