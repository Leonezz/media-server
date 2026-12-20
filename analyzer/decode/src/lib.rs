mod aac;
mod av1;
mod avc;
mod blocks;
mod context;
pub mod demo;
mod dependencies;
#[cfg(test)]
mod diagnostic;
pub mod errors;
mod filters;
pub use analyzer_playback::{frame, spectrum, traits};
mod hevc;
mod opus;
mod prediction;
mod reconstruction;
mod replay;
mod video;
mod vp8;
mod vp9;

/// Notices for decoder source distributed in-tree, kept with the binary
/// even when an updater installs the executable without a resource folder.
pub const DECODER_NOTICES: &str = concat!(
    "fabric_vp9 (instrumented)\n",
    include_str!("../vendor/fabric-vp9/LICENSE-MIT"),
    "\n",
    include_str!("../vendor/fabric-vp9/LICENSE-VP9"),
    "\n",
    include_str!("../vendor/fabric-vp9/PATENTS-VP9"),
    "\nfabric_av1 (instrumented)\n",
    include_str!("../vendor/fabric-av1/LICENSE-MIT"),
    "\n",
    include_str!("../vendor/fabric-av1/LICENSE-AV1"),
    "\n",
    include_str!("../vendor/fabric-av1/PATENTS-AV1"),
    "\nrusty_h265 (instrumented)\n",
    include_str!("../vendor/rusty_h265/LICENSE"),
);

pub use aac::AacDecoder;
pub use analyzer_playback::MAX_ANALYSIS_RECORDS;
pub use analyzer_playback::model::{
    AvcLuma, AvcSample, BlockRect, HevcDeblock, HevcFilters, HevcSao, MotionVector, Prediction,
};
pub use avc::{AvcBlock, AvcBlockMap};
pub use blocks::{BlockDetails, CodecBlocks, VideoBlock, VideoBlockMap};
pub use context::{
    AudioChannelPlot, AudioContext, AudioContextError, AudioSpan, analyze_audio_context,
};
pub use demo::build_decodable_demo_flv_bytes;
pub use errors::{AudioError, BlockError, DecodeError, DecodeResult, PredictionError, VideoError};
pub use frame::{
    AudioAnalysis, ChannelAnalysis, ChannelView, DecodedAudioChunk, DecodedVideoFrame, PixelSample,
    YuvHistogram, yuv_bt709_to_rgb,
};
pub use hevc::{HevcBlock, HevcBlockMap};
pub use opus::OpusDecoder;
pub use spectrum::Spectrum;
pub use traits::{AudioDecoder, DecodeState, VideoDecoder};

/// This installation is explicit and local to the binary that links it.
pub fn playback() -> analyzer_playback::Playback {
    use analyzer_inputs::codecs::{AAC_ID, AV1_ID, AVC_ID, HEVC_ID, OPUS_ID, VP8_ID, VP9_ID};
    use analyzer_playback::{AudioProvider, Playback, VideoProvider};
    static VIDEOS: &[VideoProvider] = &[
        VideoProvider {
            inspect_unit: None,
            codec: AVC_ID,
            create: || Box::<video::Decoder<avc::AvcDecoder>>::default(),
        },
        VideoProvider {
            inspect_unit: None,
            codec: HEVC_ID,
            create: || Box::<video::Decoder<hevc::HevcDecoder>>::default(),
        },
        VideoProvider {
            inspect_unit: Some(vp8::inspect_unit),
            codec: VP8_ID,
            create: || Box::<video::Decoder<vp8::Vp8Decoder>>::default(),
        },
        VideoProvider {
            inspect_unit: None,
            codec: AV1_ID,
            create: || Box::<video::Decoder<av1::Av1Decoder>>::default(),
        },
        VideoProvider {
            inspect_unit: None,
            codec: VP9_ID,
            create: || Box::<video::Decoder<vp9::Vp9Decoder>>::default(),
        },
    ];
    static AUDIOS: &[AudioProvider] = &[
        AudioProvider {
            codec: AAC_ID,
            create: || Box::<AacDecoder>::default(),
            exact_duration_ms: false,
        },
        AudioProvider {
            codec: OPUS_ID,
            create: || Box::<OpusDecoder>::default(),
            exact_duration_ms: true,
        },
    ];
    Playback::try_new(VIDEOS, AUDIOS).expect("built-in decoder identities must be unique")
}

#[cfg(test)]
mod tests {
    use analyzer_inputs::{AnalysisSession, FrameKind, demo};
    use openh264::{encoder::Encoder, formats::YUVSlices};
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::diagnostic::DiagnosticSoftwareDecoder;

    #[test]
    fn unit_inspection_is_opt_in_and_bound_to_picture_actions() {
        use analyzer_core::{SubUnitId, presentation::ActionKind};
        use analyzer_inputs::{Inputs, codecs::AV1_ID};
        use analyzer_playback::{Playback, VideoProvider};

        const WITH_INSPECTOR: VideoProvider = VideoProvider {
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
                    assert!(
                        image
                            .y_plane
                            .iter()
                            .chain(&image.u_plane)
                            .chain(&image.v_plane)
                            .eq(expected)
                    );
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

        let session = analyzer_inputs::Inputs::from_bytes(
            "real.h264",
            Bytes::from(annexb),
            Some(std::path::Path::new("real.h264")),
        )
        .unwrap();
        let mut hybrid = crate::playback().video();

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
        let session = analyzer_inputs::Inputs::from_bytes(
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
        let mut decoder = crate::playback().video();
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
                matches!(
                    frame.blocks.as_ref().and_then(|m| m.native()),
                    Some(VideoBlockMap::Avc(_))
                ),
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
        let split = nal.len() / 2;
        let indicator = nal[0] & 0xe0 | 28;
        let mut start = vec![indicator, 0x85];
        let mut end = vec![indicator, 0x45];
        start.extend_from_slice(&nal[1..split]);
        end.extend_from_slice(&nal[split..]);

        let mut capture = rtp_capture([
            (1, 0, 90000, false, stap.as_slice()),
            (1, 1, 90000, false, &start),
            (2, 7, 90000, false, &[0x41, 0xde, 0xad, 0xbe, 0xef]),
            (1, 2, 90000, true, &end),
        ]);
        let mut decoder = crate::playback().video();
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

    fn single_packet_pcapng(pcap: &AnalysisSession) -> AnalysisSession {
        use tokio_util::bytes::{BufMut, BytesMut};

        // Reuse the raw IP packet after the classic PCAP file and record headers.
        assert_eq!(pcap.packets.len(), 1);
        let ip = &pcap.source.as_slice()[24 + 16..];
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
        block(6, &[0, 0, 0, ip.len() as u32, ip.len() as u32], ip);
        let session =
            analyzer_inputs::Inputs::from_bytes("test.pcapng", wire.freeze(), None).unwrap();
        assert_eq!(session.format, analyzer_inputs::formats::PCAP_NG);
        session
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
                single_packet_pcapng(&aggregate),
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
                for result in [
                    decoder.decode_frame(&capture, FrameId(0)),
                    decoder.decode_thumbnail(&capture, FrameId(0), || false),
                ] {
                    if same {
                        let picture = result.frame().unwrap();
                        assert_eq!(picture.y_plane[..32 * 64], [80; 32 * 64]);
                        assert_eq!(picture.y_plane[32 * 64..], [160; 32 * 64]);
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
