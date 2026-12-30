mod aac;
mod ac3;
mod audio;
mod av1;
mod avc;
mod blocks;
pub mod demo;
mod dependencies;
#[cfg(test)]
mod diagnostic;
mod elementary;
pub mod errors;
mod filters;
mod g711;
mod g722;
mod mp3;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_planes;
pub use analyzer_playback::{frame, spectrum, traits};
mod hevc;
mod opus;
mod prediction;
mod prores;
mod reconstruction;
mod replay;
mod video;
mod vp8;
mod vp9;

pub use aac::AacDecoder;
pub use ac3::Ac3Decoder;
pub use analyzer_playback::MAX_ANALYSIS_RECORDS;
pub use analyzer_playback::model::{BlockEvidence, VideoBlock};
pub use analyzer_playback::model::{
    BlockRect, BoundaryStrengths, ChromaSample, CoefficientSample, ComponentResidual, LoopFilters,
    MotionVector, Prediction, SampleAdaptiveOffset,
};
pub use avc::{AvcBlock, AvcBlockMap};
pub use blocks::CodecBlocks;
pub use demo::build_decodable_demo_flv_bytes;
pub use elementary::native_samples;

/// Largest AV2 luma leaf with per-sample fractional evidence.
pub const AV2_TRACE_FRACTIONAL_MAX_SIDE: u32 =
    codec_av2::decode::block_map::SamplePlan::MAX_FRACTIONAL_LUMA_SIDE;

/// Largest AV2 leaf with a verified explicit wedge or difference mask.
pub const AV2_TRACE_EXPLICIT_MASK_MAX_SIDE: u32 =
    codec_av2::decode::block_map::SamplePlan::MAX_EXPLICIT_MASK_LUMA_SIDE;

/// VVC deblocking exclusion distances in luma and chroma samples respectively.
pub const VVC_TRACE_DEBLOCKING_MARGINS: (u32, u32) = (
    codec_vvc::decode::UniPlane::Luma.deblocking_margin(),
    codec_vvc::decode::UniPlane::Cb.deblocking_margin(),
);
pub use errors::{BlockError, DecodeError, DecodeResult, FrameError, PredictionError};
pub use frame::{
    AudioAnalysis, ChannelAnalysis, ChannelView, DecodedAudioChunk, DecodedVideoFrame, PixelSample,
    YuvHistogram, yuv_bt709_to_rgb,
};
pub use g711::{G711PcmaDecoder, G711PcmuDecoder};
pub use g722::G722Decoder;
pub use hevc::{HevcBlock, HevcBlockMap};
pub use mp3::Mp3Decoder;
pub use opus::OpusDecoder;
pub use spectrum::Spectrum;
pub use traits::{AudioDecoder, DecodeState, VideoDecoder};

/// This installation is explicit and local to the binary that links it.
pub fn playback() -> analyzer_playback::Playback {
    use analyzer_inputs::codecs::{
        AAC_ID, AC3_ID, AV1_ID, AV2_ID, AVC_ID, EAC3_ID, G711_PCMA_ID, G711_PCMU_ID, G722_ID,
        HEVC_ID, MP3_ID, OPUS_ID, PRORES_ID, VP8_ID, VP9_ID, VVC_ID,
    };
    use analyzer_playback::{AudioProvider, Playback, VideoProvider};
    static VIDEOS: &[VideoProvider] = &[
        VideoProvider {
            probes: analyzer_playback::VideoProbes::MotionGrid,
            inspect_unit: Some(avc::inspect_unit),
            accepts_configuration: Some(avc::accepts_configuration),
            codec: AVC_ID,
            create: || Box::<video::Decoder<avc::AvcDecoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::MotionGrid,
            inspect_unit: Some(hevc::inspect_unit),
            accepts_configuration: None,
            codec: HEVC_ID,
            create: || Box::<video::Decoder<hevc::HevcDecoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::CodingUnits,
            inspect_unit: None,
            accepts_configuration: None,
            codec: VVC_ID,
            create: || Box::<video::Decoder<elementary::VvcDecoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::Av2Blocks,
            inspect_unit: None,
            accepts_configuration: None,
            codec: AV2_ID,
            create: || Box::<video::Decoder<elementary::Av2Decoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::Regions,
            inspect_unit: Some(vp8::inspect_unit),
            accepts_configuration: None,
            codec: VP8_ID,
            create: || Box::<video::Decoder<vp8::Vp8Decoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::Regions,
            inspect_unit: Some(av1::inspect_unit),
            accepts_configuration: None,
            codec: AV1_ID,
            create: || Box::<video::Decoder<av1::Av1Decoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::Regions,
            inspect_unit: Some(vp9::inspect_unit),
            accepts_configuration: None,
            codec: VP9_ID,
            create: || Box::<video::Decoder<vp9::Vp9Decoder>>::default(),
        },
        VideoProvider {
            probes: analyzer_playback::VideoProbes::Intra,
            inspect_unit: Some(prores::inspect_unit),
            accepts_configuration: None,
            codec: PRORES_ID,
            create: || Box::<video::Decoder<prores::ProResDecoder>>::default(),
        },
    ];
    static AUDIOS: &[AudioProvider] = &[
        AudioProvider {
            independent_substream: None,
            codec: MP3_ID,
            inspect_unit: Some(mp3::inspect_unit),
            create: || Box::<Mp3Decoder>::default(),
        },
        AudioProvider {
            independent_substream: None,
            codec: AC3_ID,
            inspect_unit: Some(ac3::inspect_unit),
            create: || Box::<Ac3Decoder>::default(),
        },
        AudioProvider {
            independent_substream: Some(0),
            codec: EAC3_ID,
            inspect_unit: Some(ac3::inspect_enhanced),
            create: || Box::new(Ac3Decoder::enhanced()),
        },
        AudioProvider {
            independent_substream: None,
            inspect_unit: Some(aac::inspect_unit),
            codec: AAC_ID,
            create: || Box::<AacDecoder>::default(),
        },
        AudioProvider {
            independent_substream: None,
            inspect_unit: Some(opus::inspect_unit),
            codec: OPUS_ID,
            create: || Box::<OpusDecoder>::default(),
        },
        AudioProvider {
            independent_substream: None,
            inspect_unit: Some(g711::inspect_pcmu),
            codec: G711_PCMU_ID,
            create: || Box::<G711PcmuDecoder>::default(),
        },
        AudioProvider {
            independent_substream: None,
            inspect_unit: Some(g711::inspect_pcma),
            codec: G711_PCMA_ID,
            create: || Box::<G711PcmaDecoder>::default(),
        },
        AudioProvider {
            independent_substream: None,
            inspect_unit: Some(g722::inspect_unit),
            codec: G722_ID,
            create: || Box::<G722Decoder>::default(),
        },
    ];
    Playback::try_new(VIDEOS, AUDIOS).expect("built-in decoder identities must be unique")
}

#[cfg(test)]
mod tests {
    use analyzer_inputs::{AnalysisSession, FrameKind, demo};
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::diagnostic::DiagnosticSoftwareDecoder;

    #[test]
    fn unit_inspection_is_opt_in_and_bound_to_picture_actions() {
        use analyzer_core::{SubUnitId, presentation::ActionKind};
        use analyzer_inputs::{Inputs, codecs::AV1_ID};
        use analyzer_playback::{Playback, VideoProvider};

        const WITH_INSPECTOR: VideoProvider = VideoProvider {
            probes: analyzer_playback::VideoProbes::PreviewOnly,
            accepts_configuration: None,
            codec: AV1_ID,
            create: || panic!("syntax capability lookup created a picture decoder"),
            inspect_unit: Some(|_, unit, focus, cancelled| {
                assert_eq!(focus, Some(wire_codec::InspectFocus::Byte(0)));
                assert!(cancelled());
                Err(crate::errors::VideoIssue::Cancelled.at(unit.frame_id, "unit.test"))
            }),
        };
        let host = Playback::try_new(&[WITH_INSPECTOR], &[]).unwrap();
        let offline = Playback::try_new(
            &[VideoProvider {
                inspect_unit: None,
                ..WITH_INSPECTOR
            }],
            &[],
        )
        .unwrap();
        let s = Inputs::from_bytes(
            "sample.ivf",
            Bytes::from_static(include_bytes!("../tests/av1.ivf")),
            None,
        )
        .unwrap();
        let mut seen = (false, false);
        for action in s.presentation().actions().iter() {
            for &id in &action.units {
                assert!(offline.unit_inspector(&s, id).is_none());
                assert!(Playback::default().unit_inspector(&s, id).is_none());
                if matches!(action.kind, ActionKind::Configure(_)) {
                    assert!(host.unit_inspector(&s, id).is_none());
                    seen.0 = true;
                } else {
                    let unit = s.sub_unit(id).unwrap();
                    let inspect = host.unit_inspector(&s, id).unwrap();
                    let err = inspect(
                        &s,
                        unit,
                        Some(wire_codec::InspectFocus::Byte(0)),
                        &mut || true,
                    )
                    .unwrap_err();
                    assert_eq!(err.frame_id(), unit.frame_id);
                    assert_eq!(err.stage(), "unit.test");
                    seen.1 = true;
                }
            }
        }
        assert_eq!(seen, (true, true));
        assert!(host.unit_inspector(&s, SubUnitId(u32::MAX)).is_none());
    }

    #[test]
    fn interleaving_observation_and_codec_changes_preserves_reference_pixels() {
        use analyzer_core::FrameId;
        use analyzer_inputs::Inputs;

        // Same record ids, different sources. Switching providers or observing
        // the intervening pictures must not carry a reference across sessions.
        let fixtures = [
            (
                &include_bytes!("../tests/vp8.ivf")[..],
                &include_bytes!("../tests/vp8.yuv")[..],
            ),
            (
                &include_bytes!("../tests/vp9.ivf")[..],
                &include_bytes!("../tests/vp9.yuv")[..],
            ),
            (
                &include_bytes!("../tests/av1.ivf")[..],
                &include_bytes!("../tests/av1.yuv")[..],
            ),
        ]
        .map(|(video, planes)| {
            let session =
                Inputs::from_bytes("sample.ivf", Bytes::from_static(video), None).unwrap();
            assert_eq!(session.frames.len(), 7);
            (session, planes)
        });
        let mut cursor = playback().video();
        for index in [0, 3, 2, 6, 1, 5, 4] {
            for (s, planes) in &fixtures {
                let id = FrameId(index);
                let size = planes.len() / s.frames.len();
                let expected = &planes[index as usize * size..][..size];
                let uses = cursor.scan_pictures(s, id, || false).unwrap().unwrap();
                let DecodeState::Ready(preview) = cursor.decode_frame(s, id) else {
                    panic!("no preview for {id:?}");
                };
                assert!(preview.blocks.is_some());
                let DecodeState::Ready(thumbnail) = cursor.decode_thumbnail(s, id, || false) else {
                    panic!("no thumbnail for {id:?}");
                };
                assert!(thumbnail.blocks.is_none());
                for image in [preview, thumbnail] {
                    assert_eq!(image.pts_ms, s.frames[index as usize].pts_ms);
                    assert!(image.planes.as_u8().unwrap().iter().flatten().eq(expected));
                }
                assert_eq!(
                    cursor.scan_pictures(s, id, || false).unwrap().unwrap(),
                    uses
                );
            }
        }
    }

    #[test]
    fn test_yuv_bt709_conversion_probe_and_histogram() {
        let raw = demo::build_demo_flv_bytes();
        let session = analyzer_inputs::Inputs::from_bytes("demo.flv", raw, None).unwrap();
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
        assert!(sample.rgb.unwrap().into_iter().all(|v| v > 150));

        let rgba = frame.to_rgba(ChannelView::LumaY).unwrap();
        let bgra = frame.to_bgra(ChannelView::Rgb).unwrap();
        assert_eq!(rgba.len(), (frame.width() * frame.height() * 4) as usize);
        assert_eq!(bgra.len(), rgba.len());

        let rgba_rgb = frame.to_rgba(ChannelView::ChromaV).unwrap();
        let bgra_v = frame.to_bgra(ChannelView::ChromaV).unwrap();
        assert_eq!(rgba_rgb[0], bgra_v[2]);
        assert_eq!(rgba_rgb[2], bgra_v[0]);

        let hist = frame.yuv_histogram();
        let sum_y: u32 = hist.y_bins.iter().sum();
        assert_eq!(sum_y, frame.width() * frame.height());
    }

    #[test]
    fn test_decode_corrupted_and_undecodable_states() {
        let raw = demo::build_demo_flv_bytes();
        let session = analyzer_inputs::Inputs::from_bytes("demo.flv", raw, None).unwrap();
        let mut decoder = DiagnosticSoftwareDecoder::new();

        let prop_frame = session
            .frames
            .iter()
            .find(|f| f.is_error_propagated)
            .unwrap();
        match decoder.decode_frame(&session, prop_frame.id) {
            DecodeState::CorruptedBestEffort { reason, .. } => {
                assert!(reason.to_string().contains("propagated"));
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

    // Two independently encoded GOPs. 160×96 Y=60,110,160 U=96 V=160,
    // then a 320×192 IDR with Y=90 U=V=128 using a replacement SPS.
    fn changing_stream() -> AnalysisSession {
        analyzer_inputs::Inputs::from_bytes(
            "changing.h264",
            Bytes::from_static(include_bytes!("../tests/changing.h264")),
            Some(std::path::Path::new("changing.h264")),
        )
        .unwrap()
    }

    #[test]
    fn real_annex_b_pictures_keep_their_coded_identity() {
        const W: usize = 160;
        const H: usize = 96;
        let session = changing_stream();
        let mut hybrid = crate::playback().video();

        // Decode IDR and trailing P-frame via incremental GOP decode
        let video_frames: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .collect();
        assert_eq!(video_frames.len(), 4);

        let DecodeState::Ready(first_decoded) = hybrid.decode_frame(&session, video_frames[0].id)
        else {
            panic!("expected Ready real H.264 IDR decode");
        };
        assert_eq!(
            (first_decoded.width(), first_decoded.height()),
            (W as u32, H as u32)
        );
        let p0 = first_decoded.probe_pixel(80, 48).unwrap();
        assert!(
            p0.luma_y.abs_diff(60) < 20,
            "decoded IDR luma {} should match encoded 60",
            p0.luma_y
        );

        let last_f = video_frames[2];
        let DecodeState::Ready(last_decoded) = hybrid.decode_frame(&session, last_f.id) else {
            panic!("expected Ready real H.264 P-frame decode");
        };
        assert!(last_decoded.label.contains("H.264"));
        let p_last = last_decoded.probe_pixel(80, 48).unwrap();
        assert!(
            p_last.luma_y.abs_diff(160) < 25,
            "decoded P-frame luma {} should match encoded 160",
            p_last.luma_y
        );
    }

    #[test]
    fn changing_resolution_uses_the_configuration_before_each_keyframe() {
        let session = changing_stream();
        let keys: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::VideoKey)
            .collect();
        assert_eq!(keys.len(), 2);
        let mut decoder = crate::playback().video();
        for (key, dimensions) in [(keys[1], (320, 192)), (keys[0], (160, 96))] {
            let DecodeState::Ready(frame) = decoder.decode_frame(&session, key.id) else {
                panic!("expected picture for keyframe {}", key.id.0);
            };
            assert_eq!((frame.width(), frame.height()), dimensions);
            let map = frame.blocks.expect("macroblocks for current SPS");
            assert!(map.at(dimensions.0 - 1, dimensions.1 - 1).is_some());
            assert!(map.at(dimensions.0, 0).is_none());
        }
    }

    #[test]
    fn decodable_demo_flv_recovers_after_damage() {
        let raw = build_decodable_demo_flv_bytes();
        let session = analyzer_inputs::Inputs::from_bytes("demo.flv", raw, None).unwrap();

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

        let mut hybrid = crate::playback().video();

        let DecodeState::Ready(f0) = hybrid.decode_frame(&session, first_idr.id) else {
            panic!("expected Ready decode for real AVC demo IDR");
        };
        assert_eq!((f0.width(), f0.height()), (320, 192));
        assert!(f0.label.contains("H.264"), "label: {}", f0.label);

        let DecodeState::Ready(fp) = hybrid.decode_frame(&session, first_clean_p.id) else {
            panic!("expected Ready decode for real AVC demo P-frame");
        };
        assert!(fp.label.contains("H.264"));

        let DecodeState::CorruptedBestEffort { frame: f_prop, .. } =
            hybrid.decode_frame(&session, propagated_p.id)
        else {
            panic!("expected CorruptedBestEffort for error-propagated P-frame");
        };
        assert!(f_prop.label.contains("H.264"));
        assert_eq!(f_prop.pts_ms, propagated_p.pts_ms);

        let DecodeState::Ready(f_rec) = hybrid.decode_frame(&session, recovery_idr.id) else {
            panic!("expected Ready decode for GOP 2 recovery IDR");
        };
        assert!(f_rec.label.contains("H.264"));
        for frame in [&f0, &fp, &f_rec] {
            assert!(
                frame.motion_blocks::<AvcBlockMap>().is_some(),
                "{:?}",
                frame.block_error
            );
        }
        assert!(f_prop.blocks.is_none());
    }

    #[test]
    fn fragmented_pcap_idr_matches_the_original_even_with_interleaved_traffic() {
        use analyzer_core::{FrameId, SubUnitKind};
        use tokio_util::bytes::BufMut;

        let source =
            analyzer_inputs::Inputs::from_bytes("demo.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let key = source
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut stap = vec![0x78];
        for sub in &source.sub_units {
            if matches!(
                sub.kind,
                SubUnitKind::Tagged {
                    schema: analyzer_inputs::units::H264_NALU,
                    code: 7 | 8
                }
            ) && sub.frame_id < key.id
            {
                let nal = source.source.slice(sub.byte_range.clone()).unwrap();
                stap.put_u16(nal.len() as u16);
                stap.extend_from_slice(nal);
            }
        }
        let idr = source
            .sub_units_of(key.id)
            .into_iter()
            .find(|sub| {
                matches!(
                    sub.kind,
                    SubUnitKind::Tagged {
                        schema: analyzer_inputs::units::H264_NALU,
                        code: 5
                    }
                )
            })
            .unwrap();
        let nal = source.source.slice(idr.byte_range.clone()).unwrap();
        let [start, end] = fu_a(nal);

        let mut capture = rtp_capture([
            (1, 0, 90000, false, stap.as_slice()),
            (1, 1, 90000, false, &start),
            (2, 7, 90000, false, &[0x41, 0xde, 0xad, 0xbe, 0xef]),
            (1, 2, 90000, true, &end),
        ]);
        let mut decoder = crate::playback().video();
        let original = decoder.decode_frame(&source, key.id);
        assert!(decoder.supports_thumbnail(&capture, FrameId(0)));
        let decoded = decoder.decode_frame(&capture, FrameId(0));
        assert_eq!(capture.frames[0].packet_ids.len(), 3);
        assert_eq!(
            decoded.frame().unwrap().planes,
            original.frame().unwrap().planes
        );

        let stack = capture.resolve_lineage(analyzer_core::EntityAnchor::Frame(FrameId(0)));
        let selected = stack.slots.last().unwrap().siblings.last().unwrap();
        assert!(selected.sub_unit_id.is_none());
        let view = analyzer_core::inspect_lineage_node(&capture, selected).unwrap();
        assert_eq!(view.raw_bytes.as_ref(), nal);
        assert!(view.tree.find_by_path("slice_header.frame_num").is_some());
        assert!(capture.picture_references(FrameId(0)).is_none());
        assert!(
            capture.frames[0]
                .sub_units
                .iter()
                .all(|id| crate::playback().unit_inspector(&capture, *id).is_none())
        );
        capture.frames[0].packet_ids.pop();
        assert!(!decoder.supports_thumbnail(&capture, FrameId(0)));
        assert!(decoder.decode_frame(&capture, FrameId(0)).frame().is_none());
    }

    fn fu_a(nal: &[u8]) -> [Vec<u8>; 2] {
        let split = nal.len() / 2;
        let indicator = nal[0] & 0xe0 | 28;
        let kind = nal[0] & 0x1f;
        [
            [&[indicator, 0x80 | kind][..], &nal[1..split]].concat(),
            [&[indicator, 0x40 | kind][..], &nal[split..]].concat(),
        ]
    }

    fn rtp_capture<'a>(
        packets: impl IntoIterator<Item = (u32, u16, u32, bool, &'a [u8])>,
    ) -> AnalysisSession {
        use tokio_util::bytes::{BufMut, BytesMut};

        let mut pcap = BytesMut::new();
        pcap.extend_from_slice(&[0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0]);
        pcap.put_u64_le(0);
        pcap.put_u32_le(65535);
        pcap.put_u32_le(101); // LINKTYPE_RAW
        for (ssrc, seq, timestamp, marker, payload) in packets {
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
            pcap.extend_from_slice(&[0x80, if marker { 0xe0 } else { 0x60 }]);
            pcap.put_u16(seq);
            pcap.put_u32(timestamp);
            pcap.put_u32(ssrc);
            pcap.extend_from_slice(payload);
        }
        analyzer_inputs::Inputs::from_bytes("test.pcap", pcap.freeze(), None).unwrap()
    }

    fn as_pcapng(pcap: &AnalysisSession) -> AnalysisSession {
        use tokio_util::bytes::{BufMut, BytesMut};

        let mut wire = BytesMut::new();
        let mut block = |kind: u32, words: &[u32], payload: &[u8]| {
            let len = 12 + words.len() * 4 + payload.len().next_multiple_of(4);
            wire.put_u32_le(kind);
            wire.put_u32_le(len as u32);
            for &word in words {
                wire.put_u32_le(word);
            }
            wire.extend_from_slice(payload);
            wire.resize(wire.len().next_multiple_of(4), 0);
            wire.put_u32_le(len as u32);
        };
        block(0x0a0d_0d0a, &[0x1a2b_3c4d, 1, u32::MAX, u32::MAX], &[]);
        block(1, &[101, 65535], &[]); // LINKTYPE_RAW
        for packet in &pcap.packets {
            // The test capture uses IPv4/UDP with no options (20 + 8 bytes).
            let ip = &pcap.source.as_slice()[packet.byte_range.start - 28..packet.byte_range.end];
            block(6, &[0, 0, 0, ip.len() as u32, ip.len() as u32], ip);
        }
        let session =
            analyzer_inputs::Inputs::from_bytes("test.pcapng", wire.freeze(), None).unwrap();
        assert_eq!(session.format, analyzer_inputs::formats::PCAP_NG);
        session
    }

    #[test]
    fn rtp_cold_idr_uses_the_last_parameters_on_its_own_track() {
        use analyzer_core::FrameId;
        use analyzer_inputs::DecoderParameters;

        let stream = include_bytes!("../tests/weighted.h264");
        let capture = rtp_capture([
            (1, 65534, 81000, true, &stream[4..25]),
            (1, 65535, 84000, true, &stream[29..34]),
            (2, 0, 90000, true, &stream[37..149]),
            (1, 0, 90000, true, &stream[37..149]),
        ]);
        for session in [as_pcapng(&capture), capture] {
            let mut video = crate::playback().video();
            let key = FrameId(3);
            let output = video.decode_frame(&session, key);
            let picture = output.frame().expect("IDR after a standalone SPS and PPS");
            assert!(
                video
                    .decode_thumbnail(&session, key, || false)
                    .frame()
                    .is_some()
            );
            assert!(video.decode_frame(&session, FrameId(2)).frame().is_none());
            assert!(session.avc_decoder_parameters(FrameId(2)).is_none());
            assert!(session.avc_decoder_parameters(key).is_some());
            assert_eq!(session.frames[0].kind, FrameKind::Config);
            assert_eq!(session.frames[1].kind, FrameKind::Config);
            assert_eq!(session.frames[3].gop_index, 1);
            let id = session.picture_references(key).unwrap().slices[0].sub_unit_id;
            let unit = session.sub_unit(id).unwrap();
            assert_eq!(
                session.source.slice(unit.byte_range.clone()).unwrap(),
                &stream[37..149]
            );
            let trace = video
                .trace_prediction(&session, key, picture, (0, 0), || false)
                .unwrap();
            assert_eq!(trace.slice, id);
        }
    }

    #[test]
    fn rtp_invalid_parameter_replacement_cannot_reuse_an_earlier_snapshot() {
        use analyzer_core::FrameId;
        let stream = include_bytes!("../tests/weighted.h264");
        let capture = rtp_capture([
            (1, 0, 90000, false, &stream[4..25]),
            (1, 1, 90000, false, &stream[29..34]),
            (1, 2, 90000, false, &[0x68, 0]),
            (1, 3, 90000, true, &stream[37..149]),
            (1, 4, 93000, true, &stream[37..149]),
        ]);
        for session in [as_pcapng(&capture), capture] {
            let mut video = crate::playback().video();
            let error = session.reference_error(FrameId(0)).unwrap();
            assert!(
                yams_diagnostics::find_source::<codec_h264::errors::H264CodecError>(error)
                    .is_some()
            );
            for id in [FrameId(0), FrameId(1)] {
                assert!(video.decode_frame(&session, id).frame().is_none());
                assert!(session.picture_references(id).is_none());
            }
        }
    }

    #[test]
    fn rtp_repeated_headers_after_a_gap_cannot_restore_old_reference_pictures() {
        use analyzer_core::FrameId;
        let stream = include_bytes!("../tests/weighted.h264");
        let capture = rtp_capture([
            (1, 0, 90000, false, &stream[4..25]),
            (1, 1, 90000, false, &stream[29..34]),
            (1, 2, 90000, true, &stream[37..149]),
            (1, 4, 91000, true, &stream[4..25]),
            (1, 5, 92000, true, &stream[29..34]),
            (1, 6, 93000, true, &stream[153..162]),
            (1, 7, 96000, true, &stream[37..149]),
        ]);
        for session in [as_pcapng(&capture), capture] {
            let mut video = crate::playback().video();
            assert!(video.decode_frame(&session, FrameId(0)).frame().is_some());
            assert!(video.decode_frame(&session, FrameId(3)).frame().is_none());
            assert!(video.decode_frame(&session, FrameId(4)).frame().is_some());
        }
    }

    #[test]
    fn rtp_fragmented_sps_retains_its_sources_and_does_not_cross_a_gap() {
        use analyzer_core::{ByteBacking, EntityAnchor, FrameId};
        let stream = include_bytes!("../tests/weighted.h264");
        let start = [&[0x7c, 0x87][..], &stream[5..12]].concat();
        let end = [&[0x7c, 0x47][..], &stream[12..25]].concat();
        let capture = rtp_capture([
            (1, 10, 81000, false, start.as_slice()),
            (1, 11, 81000, true, end.as_slice()),
            (1, 12, 84000, true, &stream[29..34]),
            (1, 13, 90000, true, &stream[37..149]),
            (1, 15, 93000, true, &stream[37..149]),
        ]);
        for session in [as_pcapng(&capture), capture] {
            let mut video = crate::playback().video();
            assert!(video.decode_frame(&session, FrameId(2)).frame().is_some());
            assert!(video.decode_frame(&session, FrameId(3)).frame().is_none());
            assert!(video.decode_frame(&session, FrameId(2)).frame().is_some());
            let stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(0)));
            let node = stack.active_node().unwrap();
            assert!(node.sub_unit_id.is_none());
            let ByteBacking::Reassembled {
                bytes,
                source_ranges,
            } = &node.backing
            else {
                panic!("FU-A has no contiguous physical NAL header");
            };
            assert_eq!(bytes.as_ref(), &stream[4..25]);
            let expected = [0, 1].map(|i| {
                let range = session.packets[i].byte_range.clone();
                range.start + 12..range.end
            });
            assert_eq!(source_ranges.as_slice(), expected);
        }
    }

    #[test]
    fn rtp_complementary_fields_do_not_require_physical_nal_ids() {
        use analyzer_core::FrameId;
        use wire_codec::nalu::find_annexb_nalu_ranges;

        // JM 19.0, SPS, three PPSs, top IDR and complementary bottom P.
        let stream = include_bytes!("../../../codec/h264/tests/fixtures/paff-fields-cabac.264");
        let nals: Vec<_> = find_annexb_nalu_ranges(stream)
            .take(8)
            .map(|(_, range)| &stream[range])
            .collect();
        let capture = |units: &[&[u8]], fragment: usize| {
            let [start, end] = fu_a(units[fragment]);
            let mut packets = units.to_vec();
            packets.splice(fragment..=fragment, [start.as_slice(), end.as_slice()]);
            rtp_capture(
                packets
                    .iter()
                    .enumerate()
                    .map(|(i, &payload)| (1, i as u16, 90_000, i + 1 == packets.len(), payload)),
            )
        };
        let source =
            analyzer_inputs::Inputs::from_bytes("pair.h264", stream.as_slice().into(), None)
                .unwrap();
        let key = source
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let playback = crate::playback();
        let mut video = playback.video();
        let original = video.decode_frame(&source, key.id);
        let expected = &original.frame().unwrap().planes;
        let accepts = playback
            .video_provider(analyzer_inputs::codecs::AVC_ID)
            .unwrap()
            .accepts_configuration
            .unwrap();
        let id = FrameId(0);
        for fragment in [4, 5, 0] {
            let session = capture(&nals[..6], fragment);
            assert_eq!(session.frames.len(), 1);
            assert!(session.picture_references(id).is_none());
            assert!(
                analyzer_inputs::avc_units(&session, id)
                    .unwrap()
                    .all(|unit| unit.unwrap().unit.is_none())
            );
            assert!(accepts(&session, &session.frames[0]), "FU-A NAL {fragment}");
            assert!(video.supports_thumbnail(&session, id));
            for result in [
                video.decode_thumbnail(&session, id, || false),
                video.decode_frame(&session, id),
            ] {
                let DecodeState::Ready(frame) = result else {
                    panic!("missing field pair with FU-A NAL {fragment}")
                };
                assert_eq!(&frame.planes, expected);
            }
        }
        // A complete transport group does not prove a complete field pair.
        let mut mismatched = nals[..6].to_vec();
        mismatched[5] = nals[7];
        let mut truncated = nals[..6].to_vec();
        truncated[5] = &nals[5][..1];
        for units in [&nals[..5], &mismatched, &nals[..7], &truncated] {
            let session = capture(units, 4);
            if units.len() == 5 {
                assert!(!accepts(&session, &session.frames[0]));
            }
            assert!(!video.supports_thumbnail(&session, id));
            assert!(video.decode_frame(&session, id).frame().is_none());
        }
    }

    #[test]
    fn rtp_field_preflight_rejects_an_incompatible_sps_or_missing_bottom_origin() {
        use analyzer_core::FrameId;
        use wire_codec::nalu::find_annexb_nalu_ranges;

        let stream = include_bytes!("../../../codec/h264/tests/fixtures/paff-fields-cabac.264");
        let nals: Vec<_> = find_annexb_nalu_ranges(stream)
            .take(6)
            .map(|(_, range)| &stream[range])
            .collect();
        // Repeat SPS 0 between fields, then change only its frame_num gap
        // policy. The other damaged case starts the bottom field at MB 1.
        let mut changed = nals[0].to_vec();
        changed[5] ^= 0x02;
        let later = &[0x41, 0x46, 0x86, 0x39, 0xf6, 0x47, 0x25, 0xbb];
        let id = FrameId(0);
        let mut video = crate::playback().video();
        for (sps, bottom, valid) in [
            (nals[0], nals[5], true),
            (&changed, nals[5], false),
            (nals[0], later, false),
        ] {
            let [start, end] = fu_a(nals[4]);
            for top in [&[nals[4]][..], &[&start[..], &end[..]]] {
                let packets = [&[nals[0], nals[1]][..], top, &[sps, bottom]].concat();
                let session =
                    rtp_capture(packets.iter().enumerate().map(|(i, &payload)| {
                        (1, i as u16, 90_000, i + 1 == packets.len(), payload)
                    }));
                assert_eq!(session.frames.len(), 1);
                assert!(!session.frames[0].is_corrupted);
                assert_eq!(
                    session.picture_references(id).is_some(),
                    valid && top.len() == 1
                );
                assert_eq!(video.supports_thumbnail(&session, id), valid);
                assert_eq!(video.decode_frame(&session, id).frame().is_some(), valid);
            }
        }
    }

    #[test]
    fn rtp_stap_a_needs_an_idr_to_start_a_new_gop() {
        use analyzer_core::FrameId;
        use tokio_util::bytes::BufMut;
        let stream = include_bytes!("../tests/weighted.h264");
        let mut stap = vec![0x78];
        for nal in [&stream[29..34], &stream[153..162]] {
            stap.put_u16(nal.len() as u16);
            stap.extend_from_slice(nal);
        }
        let capture = rtp_capture([
            (1, 0, 90000, false, &stream[4..25]),
            (1, 1, 90000, false, &stream[29..34]),
            (1, 2, 90000, true, &stream[37..149]),
            (1, 3, 93000, true, &stap),
        ]);
        for session in [as_pcapng(&capture), capture] {
            let delta = FrameId(1);
            assert_eq!(session.frames[1].kind, FrameKind::VideoDelta);
            assert_eq!(session.frames[1].gop_index, 1);
            assert_eq!(session.nearest_restart_before(delta), Some(FrameId(0)));
            let mut video = crate::playback().video();
            let output = video.decode_frame(&session, delta);
            let picture = output.frame().expect("STAP-A carrying a P picture");
            let trace = video
                .trace_prediction(&session, delta, picture, (0, 0), || false)
                .unwrap();
            let unit = session.sub_unit(trace.slice).unwrap();
            assert_eq!(
                unit.byte_range.start,
                session.packets[3].byte_range.start + 12 + 1 + 2 + 5 + 2
            );
            let inspect = crate::playback().unit_inspector(&session, unit.id).unwrap();
            let view = inspect(&session, unit, None, &mut || false).unwrap();
            assert_eq!(view.raw_bytes.as_ref(), &stream[153..162]);
            assert!(view.error_message.is_none());
            let stack = session.resolve_lineage(analyzer_core::EntityAnchor::SubUnit(unit.id));
            let parent =
                analyzer_core::inspect_lineage_node(&session, stack.active_node().unwrap())
                    .unwrap();
            let region = parent.region_for_unit(&session, unit.id).unwrap();
            let page = parent.with_unit_page(&session, region, view).unwrap();
            assert!(page.unit_loaded(unit.id));
            assert_eq!(page.raw_bytes.as_ref(), &stream[153..162]);
        }
    }

    #[test]
    fn rtp_picture_identity_is_independent_of_packet_and_slice_counts() {
        use analyzer_core::FrameId;
        use tokio_util::bytes::BufMut;

        let stream = include_bytes!("../tests/avc_cavlc.h264");
        for (first, second, same) in [
            (&stream[37..209], &stream[213..225], false), // IDR and P
            (&stream[262..278], &stream[281..], true),    // halves of one IDR
        ] {
            let units = [&stream[4..25], &stream[29..34], first, second];
            let mut stap = vec![0x78];
            for nal in units {
                stap.put_u16(nal.len() as u16);
                stap.extend_from_slice(nal);
            }
            let aggregate = rtp_capture([(1, 0, 90000, true, stap.as_slice())]);
            for capture in [
                as_pcapng(&aggregate),
                aggregate,
                rtp_capture(
                    units
                        .into_iter()
                        .enumerate()
                        .map(|(i, nal)| (1, i as u16, 90000, i == units.len() - 1, nal)),
                ),
            ] {
                assert_eq!(capture.frames.len(), 1);
                let mut decoder = crate::playback().video();
                if same {
                    use analyzer_core::{ByteBacking, EntityAnchor};
                    let result = decoder.decode_frame(&capture, FrameId(0));
                    let trace = decoder
                        .trace_prediction(
                            &capture,
                            FrameId(0),
                            result.frame().unwrap(),
                            (4, 40),
                            || false,
                        )
                        .unwrap();
                    let picture = capture.picture_references(FrameId(0)).unwrap();
                    assert_eq!(picture.slices.len(), 2);
                    assert_eq!(trace.slice, picture.slices[1].sub_unit_id);
                    assert_ne!(trace.slice, picture.slices[0].sub_unit_id);
                    let origin = trace.origin.unwrap();
                    let unit = origin.resolve(&capture).unwrap();
                    let lineage = capture.resolve_lineage(EntityAnchor::SubUnit(unit.id));
                    let node = lineage.active_node().unwrap();
                    let last = capture.packets.last().unwrap();
                    assert_eq!(node.packet_id, Some(last.id));
                    assert_eq!(
                        lineage.slots[0].active_node().unwrap().packet_id,
                        Some(last.id)
                    );
                    assert_eq!(node.byte_range, unit.byte_range);
                    assert!(
                        matches!(&node.backing, ByteBacking::StreamSlice {outer_range, layer_range}
                        if *outer_range == last.byte_range && *layer_range == unit.byte_range)
                    );
                }
                for result in [
                    decoder.decode_frame(&capture, FrameId(0)),
                    decoder.decode_thumbnail(&capture, FrameId(0), || false),
                ] {
                    if same {
                        let picture = result.frame().unwrap();
                        assert_eq!(picture.planes.as_u8().unwrap()[0][..32 * 64], [80; 32 * 64]);
                        assert_eq!(
                            picture.planes.as_u8().unwrap()[0][32 * 64..],
                            [160; 32 * 64]
                        );
                    } else {
                        assert!(
                            matches!(result, DecodeState::Undecodable { missing_prereq, .. }
                            if missing_prereq.to_string().contains("multiple AVC pictures"))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rtp_replay_retains_parameter_sets_but_resets_slice_identity_per_timestamp() {
        use analyzer_core::FrameId;

        let stream = include_bytes!("../tests/weighted.h264");
        for merged in [false, true] {
            let capture = rtp_capture([
                (1, 0, 90000, false, &stream[4..25]),
                (1, 1, 90000, false, &stream[29..34]),
                (1, 2, 90000, true, &stream[37..149]),
                (1, 3, 93000, !merged, &stream[153..162]),
                (
                    1,
                    4,
                    if merged { 93000 } else { 96000 },
                    true,
                    &stream[166..],
                ),
            ]);
            let mut decoder = crate::playback().video();
            assert!(decoder.decode_frame(&capture, FrameId(0)).frame().is_some());
            let id = capture.frames.last().unwrap().id;
            let result = decoder.decode_frame(&capture, id);
            if merged {
                assert!(
                    matches!(result, DecodeState::Undecodable { missing_prereq, .. }
                    if missing_prereq.to_string().contains("multiple AVC pictures"))
                );
            } else {
                assert!(result.frame().is_some());
            }
        }
    }

    #[test]
    fn production_decoder_refuses_synthetic_video_and_audio() {
        let mut session = analyzer_inputs::Inputs::from_bytes(
            "sample.flv",
            build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let mut decoder = crate::playback().video();
        let frame = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        frame.codec = analyzer_inputs::codecs::VP9;
        let id = frame.id;
        let DecodeState::Undecodable { missing_prereq, .. } = decoder.decode_frame(&session, id)
        else {
            panic!("unsupported video must have no pixels");
        };
        assert_eq!(missing_prereq.stage(), "vp9.display");
        session.frames[id.0 as usize].codec =
            analyzer_core::CodecKind::Unknown("private-codec".into());
        let DecodeState::Undecodable { missing_prereq, .. } = decoder.decode_frame(&session, id)
        else {
            panic!("unrecognized video must have no pixels");
        };
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
            "video.unsupported"
        );
        assert_eq!(missing_prereq.unavailable_codec(), Some("unknown codec"));
        assert!(!format!("{missing_prereq} {missing_prereq:?}").contains("private-codec"));
        let audio = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        audio.codec = analyzer_inputs::codecs::OPUS;
        let id = audio.id;
        assert!(matches!(
            AacDecoder::default().decode_audio(&session, id),
            Err(DecodeError::UnsupportedTrack(_))
        ));
    }

    #[test]
    fn unsupported_audio_does_not_render_an_untrusted_codec_name() {
        let mut session =
            analyzer_inputs::Inputs::from_bytes("sample.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let frame = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        frame.codec = analyzer_core::CodecKind::Unknown("private-codec".into());
        let id = frame.id;
        let error = crate::playback()
            .audio()
            .decode_audio(&session, id)
            .unwrap_err();
        assert!(matches!(error, DecodeError::UnsupportedTrack(_)));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "audio.unsupported");
        assert!(!format!("{error} {error:?} {report}").contains("private-codec"));
    }

    #[test]
    fn missing_target_output_never_reuses_an_earlier_picture() {
        let mut session = analyzer_inputs::Inputs::from_bytes(
            "sample.flv",
            build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let frame = session
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        frame.sub_units.clear();
        let id = frame.id;
        let mut decoder = crate::playback().video();
        assert!(matches!(
            decoder.decode_frame(&session, id),
            DecodeState::Undecodable { .. }
        ));
    }

    #[test]
    fn cancelled_gop_can_be_restarted() {
        let session = analyzer_inputs::Inputs::from_bytes(
            "sample.flv",
            build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap()
            .id;
        let mut decoder = crate::playback().video();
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
