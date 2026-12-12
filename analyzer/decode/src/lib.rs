pub mod demo;
pub mod diagnostic;
pub mod errors;
pub mod frame;
pub mod openh264_backend;
pub mod traits;

pub use demo::build_decodable_demo_flv_bytes;
pub use diagnostic::DiagnosticSoftwareDecoder;
pub use errors::{DecodeError, DecodeResult};
pub use frame::{
    ChannelView, DecodedAudioChunk, DecodedVideoFrame, PixelSample, YuvHistogram, yuv_bt709_to_rgb,
};
pub use openh264_backend::HybridVideoDecoder;
pub use traits::{AudioDecoder, DecodeState, VideoDecoder};

#[cfg(test)]
mod tests {
    use analyzer_core::{AnalysisSession, FrameKind, demo};
    use openh264::{encoder::Encoder, formats::YUVSlices};
    use tokio_util::bytes::Bytes;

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

    #[test]
    fn test_real_openh264_encode_ingest_and_hybrid_decode() {
        const W: usize = 160;
        const H: usize = 96;
        let mut encoder = Encoder::new().expect("openh264 encoder creates");
        let mut annexb = Vec::new();

        for idx in 0..3u8 {
            let y_val = 60u8 + idx * 50;
            let u_val = 96u8;
            let v_val = 160u8;
            let y = vec![y_val; W * H];
            let u = vec![u_val; (W / 2) * (H / 2)];
            let v = vec![v_val; (W / 2) * (H / 2)];
            let slices = YUVSlices::new((&y, &u, &v), (W, H), (W, W / 2, W / 2));
            let bs = encoder.encode(&slices).expect("openh264 encode succeeds");
            bs.write_vec(&mut annexb);
        }

        let session = AnalysisSession::from_bytes(
            "real.h264",
            Bytes::from(annexb),
            Some(std::path::Path::new("real.h264")),
        )
        .unwrap();
        let mut hybrid = HybridVideoDecoder::new();

        // Decode IDR and trailing P-frame via incremental GOP decode
        let video_frames: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .collect();
        assert!(video_frames.len() >= 2);

        let DecodeState::Ready(first_decoded) = hybrid.decode_frame(&session, video_frames[0].id)
        else {
            panic!("expected Ready real H.264 IDR decode");
        };
        assert_eq!(
            (first_decoded.width, first_decoded.height),
            (W as u32, H as u32)
        );
        let p0 = first_decoded.probe_pixel(80, 48).unwrap();
        assert!(
            p0.luma_y.abs_diff(60) < 20,
            "decoded IDR luma {} should match encoded 60",
            p0.luma_y
        );

        let last_f = video_frames.last().unwrap();
        let DecodeState::Ready(last_decoded) = hybrid.decode_frame(&session, last_f.id) else {
            panic!("expected Ready real H.264 P-frame decode");
        };
        assert!(last_decoded.label.contains("OpenH264"));
        let p_last = last_decoded.probe_pixel(80, 48).unwrap();
        assert!(
            p_last.luma_y.abs_diff(160) < 25,
            "decoded P-frame luma {} should match encoded 160",
            p_last.luma_y
        );
    }

    #[test]
    fn test_decodable_demo_flv_real_openh264_decode() {
        let raw = build_decodable_demo_flv_bytes();
        let session = AnalysisSession::from_bytes("demo.flv", raw, None).unwrap();

        let first_idr = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
            .expect("has clean IDR");
        let first_clean_p = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta && !f.is_corrupted && !f.is_error_propagated)
            .expect("has clean P-frame");
        let propagated_p = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta && !f.is_corrupted && f.is_error_propagated)
            .expect("has propagated P-frame");
        let recovery_idr = session
            .frames
            .iter()
            .rfind(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
            .expect("has recovery IDR");
        assert_ne!(first_idr.id, recovery_idr.id);

        let mut hybrid = HybridVideoDecoder::new();

        let DecodeState::Ready(f0) = hybrid.decode_frame(&session, first_idr.id) else {
            panic!("expected Ready decode for real OpenH264 demo IDR");
        };
        assert_eq!((f0.width, f0.height), (320, 192));
        assert!(f0.label.contains("OpenH264"), "label: {}", f0.label);

        let DecodeState::Ready(fp) = hybrid.decode_frame(&session, first_clean_p.id) else {
            panic!("expected Ready decode for real OpenH264 demo P-frame");
        };
        assert!(fp.label.contains("OpenH264"));

        let DecodeState::CorruptedBestEffort { frame: f_prop, .. } =
            hybrid.decode_frame(&session, propagated_p.id)
        else {
            panic!("expected CorruptedBestEffort for error-propagated P-frame");
        };
        assert!(f_prop.label.contains("OpenH264"));

        let DecodeState::Ready(f_rec) = hybrid.decode_frame(&session, recovery_idr.id) else {
            panic!("expected Ready decode for GOP 2 recovery IDR");
        };
        assert!(f_rec.label.contains("OpenH264"));
    }
}
