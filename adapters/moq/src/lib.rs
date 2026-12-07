//! Pure synchronous Sans-I/O media frame remuxing engines bridging `StreamCenter` [`MediaFrame`]
//! and IETF Media over QUIC (`MSF` Catalog + `LOC` Low Overhead Media Container).

pub mod codec_bridge;
pub mod egress;
pub mod errors;
pub mod ingest;

#[cfg(test)]
mod tests {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
            SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use moq_formats::{
        codec_id::WebCodecsCodec,
        loc::{LOC_MICROSECOND_TIMESCALE, LocProperty, VideoFrameMarking},
        msf::{
            MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument, MsfPackaging, MsfTrack,
            MsfTrackRole,
        },
        primitives::{GroupId, Location, ObjectId},
    };
    use stream_center::gop::MediaFrame;
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    use crate::{
        egress::{MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind},
        ingest::MoqIngestEngine,
    };

    // Baseline 64x64 H.264 SPS & PPS test vectors
    const TEST_SPS_NALU: &[u8] = &[
        0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x42, 0x99, 0x60,
    ];
    const TEST_PPS_NALU: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
    const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

    fn make_test_video_config() -> VideoConfig {
        let sps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_SPS_NALU)).unwrap();
        let pps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_PPS_NALU)).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
        VideoConfig::from(AvcDecoderConfigurationRecord::from((&sps, &pps)))
    }

    #[test]
    fn test_egress_to_ingest_roundtrip_gop_boundaries_and_fetch_cache() {
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();

        let vcfg = make_test_video_config();
        let acfg = AudioConfig::Opus(OpusConfig::default());
        let afmt = AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Stereo,
        };

        let idr_nal = NalUnit::decode_from_bytes(Bytes::from_static(TEST_IDR_NALU)).unwrap();
        let p_nal = NalUnit::decode_from_bytes(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

        let input_frames = vec![
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            },
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg),
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr_nal.clone()],
                },
            },
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    20_000_000,
                ),
                payload: Bytes::from_static(b"opus-pkt-1"),
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::with_timestamp_nano(33_333_000),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![p_nal],
                },
            },
            // Second GOP starts here -> GroupId(1)
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(66_666_000),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr_nal],
                },
            },
        ];

        let mut egress_events = Vec::new();
        for f in &input_frames {
            egress_events.extend(egress.push_frame(f).unwrap());
        }

        // Verify FETCH range query on Group 0..=1
        let fetched = egress.fetch_range(
            MoqStandardTrackKind::Video,
            Location {
                group: GroupId(0),
                object: ObjectId(0),
            },
            Location {
                group: GroupId(1),
                object: ObjectId(0),
            },
        );
        assert_eq!(fetched.len(), 3);
        assert_eq!(fetched[0].group_id, GroupId(0));
        assert_eq!(fetched[1].group_id, GroupId(0));
        assert_eq!(fetched[2].group_id, GroupId(1));

        // Feed all egress objects into ingest engine
        let mut recovered = Vec::new();
        for ev in egress_events {
            if let MoqEgressEvent::Object(obj) = ev {
                recovered.extend(
                    ingest
                        .on_media_object(
                            obj.track.track_name(),
                            obj.group_id,
                            obj.object_id,
                            &obj.properties,
                            obj.payload,
                        )
                        .unwrap(),
                );
            }
        }

        let video_frames: Vec<_> = recovered
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        let audio_frames: Vec<_> = recovered
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .collect();
        assert_eq!(video_frames.len(), 3);
        assert_eq!(audio_frames.len(), 1);
        assert!(video_frames[0].is_video_key_frame());
        assert!(!video_frames[1].is_video_key_frame());
        assert!(video_frames[2].is_video_key_frame());
        assert_eq!(video_frames[1].get_presentation_timestamp_ns(), 33_333_000);
        assert_eq!(audio_frames[0].get_presentation_timestamp_ns(), 20_000_000);
    }

    #[test]
    fn test_annexb_avc3_inband_sps_pps_ingest() {
        let mut annexb = Vec::new();
        annexb.extend_from_slice(&[0, 0, 0, 1]);
        annexb.extend_from_slice(TEST_SPS_NALU);
        annexb.extend_from_slice(&[0, 0, 0, 1]);
        annexb.extend_from_slice(TEST_PPS_NALU);
        annexb.extend_from_slice(&[0, 0, 1]);
        annexb.extend_from_slice(TEST_IDR_NALU);

        let parts = wire_codec::nalu::split_annexb_nalus(
            tokio_util::bytes::Bytes::copy_from_slice(&annexb),
        );
        assert_eq!(parts.len(), 3);

        let mut ingest = MoqIngestEngine::new();
        let catalog = MsfCatalog {
            version: MSF_CATALOG_VERSION,
            generated_at: None,
            is_complete: Some(true),
            tracks: vec![MsfTrack {
                namespace: None,
                name: "video".to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: None,
                codec: Some(WebCodecsCodec::Avc3 {
                    profile_idc: 0x42,
                    constraint_flags: 0xc0,
                    level_idc: 0x1e,
                }),
                width: Some(64),
                height: Some(64),
                framerate: Some(30.0),
                bitrate: None,
                timescale: Some(LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: vec![],
            }],
        };
        let cat_bytes = MsfCatalogDocument::Snapshot(catalog).to_json_vec().unwrap();
        let cat_out = ingest.on_catalog_object(&cat_bytes).unwrap();
        assert!(cat_out.is_empty()); // No out-of-band initData yet

        let frames = ingest
            .on_media_object(
                "video",
                GroupId(0),
                ObjectId(0),
                &[
                    LocProperty::VideoFrameMarking(VideoFrameMarking::keyframe()),
                    LocProperty::Timestamp(10_000),
                ],
                Bytes::from(annexb),
            )
            .unwrap();

        // Should synthesize VideoConfig from in-band SPS/PPS + emit KeyFrame Video
        assert_eq!(frames.len(), 2);
        assert!(matches!(frames[0], MediaFrame::VideoConfig { .. }));
        assert!(frames[1].is_video_key_frame());
        assert_eq!(frames[1].get_presentation_timestamp_ns(), 10_000_000);
    }

    #[test]
    fn test_moq_multichannel_opus_head_init_data_roundtrip() {
        let surround_opus = AudioConfig::Opus(OpusConfig {
            sample_rate: SampleRate::Hz48000,
            channels: ChannelLayout::Channels(6),
            pre_skip: 384,
            output_gain: codec_opus::head::Q7_8Db::from_raw(256),
            channel_mapping: None,
            inband_fec: true,
            dtx: false,
        });
        let (track, raw_opt) =
            crate::codec_bridge::build_audio_msf_track(&surround_opus, Some(256_000)).unwrap();
        assert!(raw_opt.is_some());
        assert!(track.init_data.is_some());

        let (fmt, decoded_cfg) = crate::codec_bridge::decode_audio_config_from_track(&track)
            .unwrap()
            .unwrap();
        assert_eq!(fmt.channels, ChannelLayout::Channels(6));
        match decoded_cfg {
            AudioConfig::Opus(c) => {
                assert_eq!(c.pre_skip, 384);
                assert_eq!(c.output_gain, codec_opus::head::Q7_8Db::from_raw(256));
                assert_eq!(c.channels, ChannelLayout::Channels(6));
                assert!(c.channel_mapping.is_some());
            }
            _ => panic!("expected OpusConfig"),
        }
    }

    #[test]
    fn test_moq_vp8_egress_and_ingest_roundtrip() {
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();

        // 1280x720 VP8 keyframe + interframe
        let vp8_kf = Bytes::from_static(&[
            0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x00, 0x05, 0xD0, 0x02, 0x11, 0x22,
        ]);
        let vp8_inter = Bytes::from_static(&[0x31, 0x00, 0x00, 0xAA, 0xBB]);

        let mut events = Vec::new();
        events.extend(
            egress
                .push_frame(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: vp8_kf.clone(),
                    },
                })
                .unwrap(),
        );
        events.extend(
            egress
                .push_frame(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::CodedFrames,
                        MediaFrameTimestamp::with_timestamp_nano(33_333_000),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: vp8_inter.clone(),
                    },
                })
                .unwrap(),
        );

        let mut out_frames = Vec::new();
        for ev in events {
            if let MoqEgressEvent::Object(obj) = ev {
                out_frames.extend(
                    ingest
                        .on_media_object(
                            obj.track.track_name(),
                            obj.group_id,
                            obj.object_id,
                            &obj.properties,
                            obj.payload,
                        )
                        .unwrap(),
                );
            }
        }

        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Vp8(c) if c.width == Some(1280) && c.height == Some(720))
        )));
        let vids: Vec<_> = out_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        assert_eq!(vids.len(), 2);
        assert!(vids[0].is_video_key_frame());
        assert!(!vids[1].is_video_key_frame());
        assert_eq!(vids[0].video_codec_id(), Some(VideoCodecCommon::VP8));
    }

    #[test]
    fn test_moq_vp9_egress_and_ingest_roundtrip() {
        use std::num::NonZeroU32;

        use codec_vp9::header::{
            Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
            Vp9IntraFrameInfo, Vp9Profile,
        };

        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();

        let kf_hdr = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: codec_vp8::vpcc::VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Bt709,
                        color_range: Vp9ColorRange::StudioSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(1920).unwrap(),
                    height: NonZeroU32::new(1080).unwrap(),
                    render_width: NonZeroU32::new(1920).unwrap(),
                    render_height: NonZeroU32::new(1080).unwrap(),
                },
            },
        };
        let vp9_kf = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x11, 0x22]).unwrap());

        let events = egress
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP9,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Vp9 { frame: vp9_kf },
            })
            .unwrap();

        let mut out_frames = Vec::new();
        for ev in events {
            if let MoqEgressEvent::Object(obj) = ev {
                out_frames.extend(
                    ingest
                        .on_media_object(
                            obj.track.track_name(),
                            obj.group_id,
                            obj.object_id,
                            &obj.properties,
                            obj.payload,
                        )
                        .unwrap(),
                );
            }
        }

        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Vp9(_))
        )));
        let vids: Vec<_> = out_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        assert_eq!(vids.len(), 1);
        assert!(vids[0].is_video_key_frame());
        assert_eq!(vids[0].video_codec_id(), Some(VideoCodecCommon::VP9));
    }

    #[test]
    fn test_hevc_hvc1_egress_to_ingest_roundtrip() {
        use std::num::NonZeroU32;

        use codec_common::video::HevcVideoConfig;
        use codec_hevc::{
            nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
            params::{HevcChromaFormatIdc, HevcPps, HevcSps, HevcVps},
            ptl::{HevcProfileTierLevel, HevcTier},
        };

        let ptl = HevcProfileTierLevel {
            general_profile_space: 0,
            general_tier_flag: HevcTier::Main,
            general_profile_idc: 1,
            general_profile_compatibility_flags: 0x6000_0000,
            general_constraint_indicator_flags: 0xB000_0000_0000,
            general_level_idc: 120,
        };
        let vps = HevcVps {
            vps_id: 0,
            base_layer_internal_flag: true,
            base_layer_available_flag: true,
            max_layers_minus1: 0,
            max_sub_layers_minus1: 0,
            temporal_id_nesting_flag: true,
            profile_tier_level: ptl.clone(),
        };
        let sps = HevcSps {
            vps_id: 0,
            max_sub_layers_minus1: 0,
            temporal_id_nesting_flag: true,
            profile_tier_level: ptl,
            sps_id: 0,
            chroma_format_idc: HevcChromaFormatIdc::Chroma420,
            separate_colour_plane_flag: false,
            pic_width_in_luma_samples: NonZeroU32::new(1920).unwrap(),
            pic_height_in_luma_samples: NonZeroU32::new(1080).unwrap(),
            conformance_window: None,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
        };
        let pps = HevcPps {
            pps_id: 0,
            sps_id: 0,
            dependent_slice_segments_enabled_flag: false,
            output_flag_present_flag: false,
            num_extra_slice_header_bits: 0,
        };
        let vcfg = VideoConfig::from(HevcVideoConfig {
            vps: Some(vps),
            sps: Some(sps),
            pps: Some(pps),
            hvcc: None,
        });
        let idr = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
            Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]),
        );

        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();
        let mut out_frames = Vec::new();
        for in_frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![idr],
                },
            },
        ] {
            for ev in egress.push_frame(&in_frame).unwrap() {
                if let MoqEgressEvent::Object(obj) = ev {
                    out_frames.extend(
                        ingest
                            .on_media_object(
                                obj.track.track_name(),
                                obj.group_id,
                                obj.object_id,
                                &obj.properties,
                                obj.payload,
                            )
                            .unwrap(),
                    );
                }
            }
        }
        let cat_json =
            std::str::from_utf8(&egress.latest_catalog_object().unwrap().payload).unwrap();
        assert!(cat_json.contains("hvc1.1.6.L120.B0"));
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. } if config.dimensions() == Some((1920, 1080))
        )));
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::Video { frame_info, .. }
                if frame_info.codec_id == VideoCodecCommon::HEVC && frame_info.frame_type == FrameType::KeyFrame
        )));
    }

    #[test]
    fn test_av1_av01_egress_to_ingest_roundtrip() {
        use std::num::NonZeroU32;

        use codec_av1::{
            obu::{Av1Obu, Av1ObuType, encode_av1_obus},
            seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
        };
        use codec_common::video::Av1VideoConfig;

        let seq = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(1920).unwrap(),
            max_frame_height: NonZeroU32::new(1080).unwrap(),
            color_config: Av1ColorConfig::default(),
            film_grain_params_present: false,
        };
        let vcfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None));
        let kf_sample = encode_av1_obus(&[
            seq.to_obu().unwrap(),
            Av1Obu::new(
                Av1ObuType::Frame,
                Bytes::from_static(&[0x00, 0xCA, 0xFE, 0xBA, 0xBE]),
            ),
        ]);

        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();
        let mut out_frames = Vec::new();
        for in_frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Av1 { frame: kf_sample },
            },
        ] {
            for ev in egress.push_frame(&in_frame).unwrap() {
                if let MoqEgressEvent::Object(obj) = ev {
                    out_frames.extend(
                        ingest
                            .on_media_object(
                                obj.track.track_name(),
                                obj.group_id,
                                obj.object_id,
                                &obj.properties,
                                obj.payload,
                            )
                            .unwrap(),
                    );
                }
            }
        }
        let cat_json =
            std::str::from_utf8(&egress.latest_catalog_object().unwrap().payload).unwrap();
        assert!(cat_json.contains("av01.0.08M.08"));
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. } if config.dimensions() == Some((1920, 1080))
        )));
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::Video { frame_info, .. }
                if frame_info.codec_id == VideoCodecCommon::AV1 && frame_info.frame_type == FrameType::KeyFrame
        )));
    }
}
