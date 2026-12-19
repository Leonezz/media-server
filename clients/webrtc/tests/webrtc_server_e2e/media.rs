//! Encoded test frames for the supported video codecs, Opus and simulcast.
use std::num::NonZeroU32;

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
use media_core::MediaFrame;
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

fn build_h264_sps_pps_320x192() -> (NalUnit, NalUnit, AvcDecoderConfigurationRecord) {
    // Valid Baseline 320x192 SPS (`pic_width_in_mbs_minus1 = 19`, `pic_height_in_map_units_minus1 = 11`)
    let sps = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let parsed_sps = Sps::try_from(&sps).unwrap();
    let parsed_pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&parsed_sps, &parsed_pps)).unwrap();
    (sps, pps, avcc)
}

fn build_h264_sps_1280x720() -> NalUnit {
    // Valid Baseline 1280x720 SPS (`pic_width_in_mbs_minus1 = 79`, `pic_height_in_map_units_minus1 = 44`)
    NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x00, 0xA0, 0x2F, 0xF9, 0x61, 0x00, 0x00, 0x03, 0x00, 0x01,
        0x00, 0x00, 0x03, 0x00, 0x3C, 0x0F, 0x16, 0x2D, 0x96,
    ]))
    .unwrap()
}

fn make_opus_config_frame() -> MediaFrame {
    MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Stereo,
        },
        config: Box::new(AudioConfig::Opus(OpusConfig::default())),
    }
}

pub(super) fn make_opus_frame(ts_ms: u64, tag: u8) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from(vec![0xFC, tag, tag.wrapping_add(1), tag.wrapping_add(2)]),
    }
}

pub(super) fn build_video_opus_generator(
    video_codec: VideoCodecCommon,
) -> (Vec<MediaFrame>, Box<dyn Fn(u64) -> MediaFrame + Send>) {
    let (vcfg, make_kf): (VideoConfig, Box<dyn Fn(u64) -> MediaFrame + Send>) = match video_codec {
        VideoCodecCommon::AVC => {
            let (sps, pps, avcc) = build_h264_sps_pps_320x192();
            // Both the WHIP and WHEP drivers must resume an unfinished 32-packet batch.
            let mut big_idr_bytes = vec![0x65u8; 48 * 1024];
            big_idr_bytes[1] = 0x88;
            big_idr_bytes[2] = 0x84;
            let big_idr = NalUnit::decode_exact(Bytes::from(big_idr_bytes)).unwrap();
            (
                VideoConfig::from(avcc),
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![sps.clone(), pps.clone(), big_idr.clone()],
                    },
                }),
            )
        }
        VideoCodecCommon::HEVC => {
            let vps = HevcVps::default();
            let sps = HevcSps::minimal_main(
                NonZeroU32::new(640).unwrap(),
                NonZeroU32::new(360).unwrap(),
                HevcProfileTierLevel::default(),
            );
            let pps = HevcPps::default();
            let cfg = VideoConfig::from(HevcVideoConfig {
                vps: Some(vps),
                sps: Some(sps),
                pps: Some(pps),
                hvcc: None,
            });
            (
                cfg,
                Box::new(|ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::HEVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Hevc {
                        nal_units: vec![HevcNalUnit::new(
                            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                            Bytes::from(vec![0x77; 1800]),
                        )],
                    },
                }),
            )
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
            let mut keyframe = vec![0x33; 1600];
            // show_existing_frame = 0, frame_type = KEY_FRAME, show_frame = 1.
            keyframe[0] = 0x10;
            let obus = encode_av1_obus(&[
                seq.to_obu().unwrap(),
                Av1Obu::new(Av1ObuType::Frame, Bytes::from(keyframe)),
            ]);
            (
                cfg,
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AV1,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Av1 {
                        frame: obus.clone(),
                    },
                }),
            )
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
                        width: NonZeroU32::new(640).unwrap(),
                        height: NonZeroU32::new(360).unwrap(),
                        render_width: NonZeroU32::new(640).unwrap(),
                        render_height: NonZeroU32::new(360).unwrap(),
                    },
                },
            };
            let vp9_cfg =
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap())
                    .unwrap();
            let raw_vp9 = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x55; 1500]).unwrap());
            (
                VideoConfig::Vp9(vp9_cfg),
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP9,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Vp9 {
                        frame: raw_vp9.clone(),
                    },
                }),
            )
        }
        VideoCodecCommon::VP8 => {
            let cfg = VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(
                VpCodecConfigurationRecord::vp8_default(),
            ));
            let mut raw = vec![0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01];
            raw.resize(1500, 0x2A);
            let raw_bytes = Bytes::from(raw);
            (
                cfg,
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: raw_bytes.clone(),
                    },
                }),
            )
        }
        other => unreachable!("{other:?}"),
    };

    let init = vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        make_opus_config_frame(),
        make_kf(0),
        make_opus_frame(0, 1),
    ];
    (init, make_kf)
}

pub(super) fn simulcast_generator() -> impl Fn(&str, u64, bool, &[u8]) -> MediaFrame {
    let sps_h = build_h264_sps_1280x720();
    let (sps_l, pps, _) = build_h264_sps_pps_320x192();
    move |rid, ts_ms, is_idr, tag| {
        let sps = match rid {
            "h" => &sps_h,
            "l" => &sps_l,
            _ => panic!("no sample SPS for layer {rid}"),
        };
        let mut slice = vec![if is_idr { 0x65 } else { 0x41 }, 0x88, 0x84];
        slice.extend_from_slice(tag);
        let slice_nal = NalUnit::decode_exact(Bytes::from(slice)).unwrap();
        let nal_units = if is_idr {
            vec![sps.clone(), pps.clone(), slice_nal]
        } else {
            vec![slice_nal]
        };
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_idr {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::H264 { nal_units },
        }
        .with_video_layer(Some(rid.to_owned()))
    }
}
