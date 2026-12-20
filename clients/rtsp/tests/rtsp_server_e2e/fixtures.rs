//! Encoded test frames shared by the RTSP transport scenarios.
use std::num::NonZeroU32;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::{
    obu::{Av1Obu, Av1ObuType, encode_av1_obus},
    seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{
        Av1VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo,
        VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig,
    },
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
    ptl::HevcProfileTierLevel,
};
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use codec_vp9::header::{
    Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
    Vp9IntraFrameInfo, Vp9Profile,
};
use stream_center::{gop::MediaFrame, metadata::StreamMetadata};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

pub(super) fn build_h264_aac_fua_sequence() -> Vec<MediaFrame> {
    let sps_nalu = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps_nalu =
        NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let sps = Sps::try_from(&sps_nalu).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();

    // 9,000-byte IDR NALU (> 6 * 1400 MTU -> spans 7 RTP FU-A fragments!)
    let mut big_idr_bytes = vec![0x65u8; 9_000];
    big_idr_bytes[1] = 0x88;
    big_idr_bytes[2] = 0x84;
    let big_idr = NalUnit::decode_exact(Bytes::from(big_idr_bytes)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(&[0x41, 0x9A, 0x24, 0x6C])).unwrap();

    vec![
        MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata {
                video_codec: Some(VideoCodecCommon::AVC),
                audio_codec: Some(AudioCodecCommon::AAC),
                width: Some(320),
                height: Some(240),
                frame_rate: Some(30.0),
                ..Default::default()
            }),
        },
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::from(asc)),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(40),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![big_idr],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                45_000_000,
            ),
            payload: Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(80),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                85_000_000,
            ),
            payload: Bytes::from_static(&[0xCA, 0xFE]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(120),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                125_000_000,
            ),
            payload: Bytes::from_static(&[0xBE, 0xEF]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(160),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                165_000_000,
            ),
            payload: Bytes::from_static(&[0x12, 0x34]),
        },
    ]
}

pub(super) fn build_codec_opus_sequence(video_codec: VideoCodecCommon) -> Vec<MediaFrame> {
    let (vcfg, vkf) = match video_codec {
        VideoCodecCommon::HEVC => {
            let cfg = VideoConfig::from(HevcVideoConfig {
                vps: Some(HevcVps::default()),
                sps: Some(HevcSps::minimal_main(
                    NonZeroU32::new(1920).unwrap(),
                    NonZeroU32::new(1080).unwrap(),
                    HevcProfileTierLevel::default(),
                )),
                pps: Some(HevcPps::default()),
                hvcc: None,
            });
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![HevcNalUnit::new(
                        HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                        Bytes::from_static(&[0x99, 0x88, 0x77, 0x66]),
                    )],
                },
            };
            (cfg, kf)
        }
        VideoCodecCommon::AV1 => {
            let seq = Av1SequenceHeader {
                seq_profile: Av1Profile::Main,
                still_picture: false,
                reduced_still_picture_header: false,
                seq_level_idx_0: Av1Level::LEVEL_4_0,
                seq_tier_0: Av1Tier::Main,
                initial_display_delay_minus_1_0: None,
                max_frame_width: NonZeroU32::new(1280).unwrap(),
                max_frame_height: NonZeroU32::new(720).unwrap(),
                color_config: Av1ColorConfig::default(),
                film_grain_params_present: false,
                tools: Default::default(),
            };
            let cfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None).unwrap());
            let obus = encode_av1_obus(&[
                seq.to_obu().unwrap(),
                Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x10, 0x12, 0x34])),
            ]);
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Av1 { frame: obus },
            };
            (cfg, kf)
        }
        VideoCodecCommon::VP9 => {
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
                        width: NonZeroU32::new(1280).unwrap(),
                        height: NonZeroU32::new(720).unwrap(),
                        render_width: NonZeroU32::new(1280).unwrap(),
                        render_height: NonZeroU32::new(720).unwrap(),
                    },
                },
            };
            let vp9_cfg =
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap())
                    .unwrap();
            let raw_vp9 = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x55, 0x66]).unwrap());
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP9,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Vp9 { frame: raw_vp9 },
            };
            (VideoConfig::Vp9(vp9_cfg), kf)
        }
        VideoCodecCommon::VP8 => {
            let cfg = VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(
                VpCodecConfigurationRecord::vp8_default(),
            ));
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[
                        0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x11, 0x22,
                    ]),
                },
            };
            (cfg, kf)
        }
        other => unreachable!("{other:?}"),
    };

    let mut first_kf = vkf.clone();
    first_kf.set_decode_timestamp_ms(0);
    first_kf.set_presentation_timestamp_ms(0);

    let mut second_kf = vkf;
    second_kf.set_decode_timestamp_ms(40);
    second_kf.set_presentation_timestamp_ms(40);

    vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        },
        first_kf,
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0xFC, 0x10, 0x20, 0x30]),
        },
        second_kf,
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                40_000_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0x40, 0x50, 0x60]),
        },
    ]
}
