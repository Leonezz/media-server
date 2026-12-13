mod aac;
mod avc;
mod blocks;
mod context;
pub mod demo;
mod dependencies;
#[cfg(test)]
mod diagnostic;
pub mod errors;
mod filters;
pub mod frame;
mod hevc;
mod opus;
mod prediction;
mod reconstruction;
mod spectrum;
pub mod traits;
mod video;

pub use aac::AacDecoder;
pub use analyzer_core::model::{
    AvcLuma, AvcSample, BlockRect, HevcDeblock, HevcFilters, HevcSao, MotionVector, Prediction,
};
pub use avc::{AvcBlock, AvcBlockMap};
pub use blocks::{BlockDetails, VideoBlock, VideoBlockMap};
pub use context::{AudioContext, AudioSpan, analyze_audio_context};
pub use demo::build_decodable_demo_flv_bytes;
pub use errors::{DecodeError, DecodeResult};
pub use frame::{
    AudioAnalysis, ChannelAnalysis, ChannelView, DecodedAudioChunk, DecodedVideoFrame, PixelSample,
    YuvHistogram, yuv_bt709_to_rgb,
};
pub use hevc::{HevcBlock, HevcBlockMap};
pub use opus::OpusDecoder;
pub use spectrum::Spectrum;
pub use traits::{AudioDecoder, DecodeState, VideoDecoder};
pub use video::HybridVideoDecoder;

/// Compatibility path for callers that imported the original backend.
#[doc(hidden)]
pub mod openh264_backend {
    pub use crate::HybridVideoDecoder;
}

/// Codec state belongs to one session. Each backend validates its own input
/// framing and restores its prediction state after non-sequential selections.
#[derive(Default)]
pub struct SessionAudioDecoder {
    aac: AacDecoder,
    opus: OpusDecoder,
}

impl AudioDecoder for SessionAudioDecoder {
    fn decode_audio(
        &mut self,
        session: &analyzer_core::AnalysisSession,
        id: analyzer_core::FrameId,
    ) -> DecodeResult<DecodedAudioChunk> {
        let frame = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        match &frame.codec {
            analyzer_core::CodecKind::Aac => self.aac.decode_audio(session, id),
            analyzer_core::CodecKind::Opus => self.opus.decode_audio(session, id),
            other => Err(DecodeError::UnsupportedTrack(format!(
                "No audio decoder for {}",
                other.short_name()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::{AnalysisSession, FrameKind, demo};
    use openh264::{encoder::Encoder, formats::YUVSlices};
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::diagnostic::DiagnosticSoftwareDecoder;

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
                // A video keyframe on another track cannot recover an audio frame.
                assert!(nearest_keyframe.is_none());
            }
            other => panic!("expected Undecodable for audio frame on video canvas, got {other:?}"),
        }

        let chunk = AacDecoder::default()
            .decode_audio(&session, audio_frame.id)
            .unwrap();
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
    fn changing_resolution_uses_the_configuration_before_each_keyframe() {
        let mut stream = Vec::new();
        for (w, h) in [(160, 96), (320, 192)] {
            let mut encoder = Encoder::new().unwrap();
            let y = vec![90; w * h];
            let uv = vec![128; w * h / 4];
            let planes = YUVSlices::new((&y, &uv, &uv), (w, h), (w, w / 2, w / 2));
            encoder.encode(&planes).unwrap().write_vec(&mut stream);
        }
        let session = AnalysisSession::from_bytes(
            "changing.h264",
            Bytes::from(stream),
            Some(std::path::Path::new("changing.h264")),
        )
        .unwrap();
        let keys: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::VideoKey)
            .collect();
        assert_eq!(keys.len(), 2);
        let mut decoder = HybridVideoDecoder::new();
        for (key, dimensions) in [(keys[1], (320, 192)), (keys[0], (160, 96))] {
            let DecodeState::Ready(frame) = decoder.decode_frame(&session, key.id) else {
                panic!("expected picture for keyframe {}", key.id.0);
            };
            assert_eq!((frame.width, frame.height), dimensions);
            let map = frame.blocks.expect("macroblocks for current SPS");
            assert!(map.at(dimensions.0 - 1, dimensions.1 - 1).is_some());
            assert!(map.at(dimensions.0, 0).is_none());
        }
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

        // Verify the same bytes consumed by the decoder can be inspected as
        // complete I/P headers, including the second configuration epoch.
        for frame in [first_idr, first_clean_p, recovery_idr] {
            let stack = session.resolve_lineage(analyzer_core::EntityAnchor::Frame(frame.id));
            let tag = stack.slots[0].active_node().unwrap();
            let view = analyzer_core::inspect_lineage_node(&session, tag).unwrap();
            for name in ["slice_type", "frame_num", "slice_qp_delta", "slice_qp_y"] {
                assert!(
                    view.tree.find_by_path(name).is_some(),
                    "Missing {name} in frame {:?}: {:?}",
                    frame.id,
                    view.tree.diagnostics
                );
            }
            assert_eq!(
                view.tree.find_by_path("idr_pic_id").is_some(),
                frame.kind == FrameKind::VideoKey
            );
        }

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
        assert_eq!(f_prop.pts_ms, propagated_p.pts_ms);

        let DecodeState::Ready(f_rec) = hybrid.decode_frame(&session, recovery_idr.id) else {
            panic!("expected Ready decode for GOP 2 recovery IDR");
        };
        assert!(f_rec.label.contains("OpenH264"));
        for frame in [&f0, &fp, &f_rec] {
            assert!(
                matches!(frame.blocks.as_deref(), Some(VideoBlockMap::Avc(_))),
                "{:?}",
                frame.block_error
            );
        }
        assert!(f_prop.blocks.is_none());
    }

    #[test]
    fn fragmented_pcap_idr_matches_the_original_even_with_interleaved_traffic() {
        use analyzer_core::{FrameId, SubUnitKind};
        use tokio_util::bytes::{BufMut, BytesMut};

        let source =
            AnalysisSession::from_bytes("demo.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let key = source
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut stap = vec![0x78];
        for sub in &source.sub_units {
            if matches!(sub.kind, SubUnitKind::H264Nalu { nal_type: 7 | 8 })
                && sub.frame_id < key.id
            {
                let nal = source.source.slice(sub.byte_range.clone()).unwrap();
                stap.put_u16(nal.len() as u16);
                stap.extend_from_slice(nal);
            }
        }
        let idr = source
            .sub_units_of(key.id)
            .into_iter()
            .find(|sub| matches!(sub.kind, SubUnitKind::H264Nalu { nal_type: 5 }))
            .unwrap();
        let nal = source.source.slice(idr.byte_range.clone()).unwrap();
        let split = nal.len() / 2;
        let indicator = nal[0] & 0xe0 | 28;
        let mut start = vec![indicator, 0x85];
        let mut end = vec![indicator, 0x45];
        start.extend_from_slice(&nal[1..split]);
        end.extend_from_slice(&nal[split..]);

        let mut pcap = BytesMut::new();
        pcap.extend_from_slice(&[0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0]);
        pcap.put_u64_le(0);
        pcap.put_u32_le(65535);
        pcap.put_u32_le(101); // LINKTYPE_RAW
        for (ssrc, seq, payload) in [
            (1, 0, stap),
            (1, 1, start),
            (2, 7, vec![0x41, 0xde, 0xad, 0xbe, 0xef]),
            (1, 2, end),
        ] {
            let len = 20 + 8 + 12 + payload.len() as u16;
            pcap.put_u64_le(0);
            pcap.put_u32_le(len.into());
            pcap.put_u32_le(len.into());
            pcap.extend_from_slice(&[0x45, 0]);
            pcap.put_u16(len);
            pcap.extend_from_slice(&[0, 0, 0, 0, 64, 17, 0, 0, 127, 0, 0, 1, 127, 0, 0, 1]);
            pcap.put_u32(0);
            pcap.put_u16(len - 20);
            pcap.put_u16(0);
            pcap.extend_from_slice(&[0x80, if seq == 2 { 0xe0 } else { 0x60 }]);
            pcap.put_u16(seq);
            pcap.put_u32(90000);
            pcap.put_u32(ssrc);
            pcap.extend_from_slice(&payload);
        }
        let mut capture = AnalysisSession::from_bytes("test.pcap", pcap.freeze(), None).unwrap();
        let mut decoder = HybridVideoDecoder::new();
        let original = decoder.decode_frame(&source, key.id);
        let decoded = decoder.decode_frame(&capture, FrameId(0));
        assert_eq!(capture.frames[0].packet_ids.len(), 3);
        assert_eq!(
            decoded.frame().unwrap().y_plane,
            original.frame().unwrap().y_plane
        );

        capture.frames[0].packet_ids.pop();
        assert!(decoder.decode_frame(&capture, FrameId(0)).frame().is_none());
    }

    #[test]
    fn production_decoder_refuses_synthetic_video_and_audio() {
        let mut session =
            AnalysisSession::from_bytes("sample.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let mut decoder = HybridVideoDecoder::new();
        let frame = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        frame.codec = analyzer_core::CodecKind::Vp9;
        let id = frame.id;
        let DecodeState::Undecodable { missing_prereq, .. } = decoder.decode_frame(&session, id)
        else {
            panic!("unsupported video must have no pixels");
        };
        assert!(missing_prereq.contains("VP9"));
        let audio = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        audio.codec = analyzer_core::CodecKind::Opus;
        let id = audio.id;
        assert!(matches!(
            AacDecoder::default().decode_audio(&session, id),
            Err(DecodeError::UnsupportedTrack(_))
        ));
    }

    #[test]
    fn missing_target_output_never_reuses_an_earlier_picture() {
        let mut session =
            AnalysisSession::from_bytes("sample.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let frame = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        frame.sub_units.clear();
        let id = frame.id;
        let mut decoder = HybridVideoDecoder::new();
        assert!(matches!(
            decoder.decode_frame(&session, id),
            DecodeState::Undecodable { .. }
        ));
    }

    #[test]
    fn cancelled_gop_can_be_restarted() {
        let session =
            AnalysisSession::from_bytes("sample.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap()
            .id;
        let mut decoder = HybridVideoDecoder::new();
        let mut steps = 0;
        let result = decoder.decode_cancellable(&session, id, || {
            steps += 1;
            steps > 1
        });
        assert!(matches!(result, DecodeState::Undecodable { .. }));
        assert!(matches!(
            decoder.decode_frame(&session, id),
            DecodeState::Ready(_)
        ));
    }
}
