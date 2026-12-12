pub mod errors;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::av1c::Av1CodecConfigurationRecord;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use codec_hevc::hvcc::HevcDecoderConfigurationRecord;
use codec_opus::{head::OpusHead, toc::OpusToc};
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use errors::{FlvAdapterError, FlvAdapterResult};
use flv_formats::tag::{
    FLVTag,
    audio_tag_header::{AudioTagHeader, LegacyAudioTagHeader},
    audio_tag_header_info::AudioTagHeaderWithoutMultiTrack,
    enhanced::{
        ex_audio::ex_audio_header::{AudioFourCC, AudioPacketType, ExAudioTagHeader},
        ex_video::ex_video_header::{ExVideoTagHeader, VideoFourCC, VideoPacketType},
    },
    flv_tag_body::FLVTagBody,
    flv_tag_header::FLVTagType,
    on_meta_data::OnMetaData,
    video_tag_header::{FrameTypeFLV, LegacyVideoTagHeader, VideoTagHeader},
    video_tag_header_info::VideoTagHeaderWithoutMultiTrack,
};
use num::ToPrimitive;
use smallvec::{SmallVec, smallvec};
use std::collections::HashMap;
use stream_center::{gop::MediaFrame, metadata::StreamMetadata};
use tokio_util::bytes::Bytes;
use tracing::debug_span;
use wire_codec::{NaluPackaging, WireDecode, WireEncode, WireEncodeWith};

/// Per-stream stateful codec configuration cache across FLV tags (supporting Enhanced FLV
/// single-track and `Multitrack` streams where each `track_id` may carry distinct NALU length sizes
/// or audio formats).
#[derive(Debug, Clone)]
pub struct FlvDemuxState {
    pub default_nalu_size_length: u8,
    video_nalu_lengths: HashMap<u8, u8>,
    audio_formats: HashMap<u8, AudioFormat>,
}

impl Default for FlvDemuxState {
    fn default() -> Self {
        Self::new(4)
    }
}

impl FlvDemuxState {
    pub fn new(default_nalu_size_length: u8) -> Self {
        assert!(
            default_nalu_size_length == 1
                || default_nalu_size_length == 2
                || default_nalu_size_length == 4
        );
        Self {
            default_nalu_size_length,
            video_nalu_lengths: HashMap::new(),
            audio_formats: HashMap::new(),
        }
    }

    #[inline]
    pub fn video_nalu_length_for(&self, track_id: u8) -> u8 {
        self.video_nalu_lengths
            .get(&track_id)
            .copied()
            .unwrap_or(self.default_nalu_size_length)
    }
}

pub fn stream_metadata_to_on_meta_data(meta: &StreamMetadata) -> OnMetaData {
    OnMetaData {
        audio_codec_id: meta.audio_codec,
        audio_data_rate: meta.audio_data_rate,
        audio_delay: None,
        audio_sample_rate: meta.audio_sample_rate.map(f64::from),
        audio_sample_size: meta.audio_sample_size.map(f64::from),
        can_seek_to_end: None,
        creation_date: None,
        duration: meta.duration,
        file_size: None,
        frame_rate: meta.frame_rate,
        height: meta.height.map(f64::from),
        stereo: meta.audio_channels.map(|ch| ch > 1),
        video_codec_id: meta.video_codec,
        video_data_rate: meta.video_data_rate,
        width: meta.width.map(f64::from),
        audio_track_id_info_map: None,
        video_track_id_info_map: None,
        keyframes: None,
    }
}

pub fn on_meta_data_to_stream_metadata(meta: &OnMetaData) -> StreamMetadata {
    StreamMetadata {
        video_codec: meta.video_codec_id,
        audio_codec: meta.audio_codec_id,
        width: meta.width.and_then(|v| v.to_u32()),
        height: meta.height.and_then(|v| v.to_u32()),
        frame_rate: meta.frame_rate,
        video_data_rate: meta.video_data_rate,
        audio_data_rate: meta.audio_data_rate,
        audio_sample_rate: meta.audio_sample_rate.and_then(|v| v.to_u32()),
        audio_sample_size: meta.audio_sample_size.and_then(|v| v.to_u8()),
        audio_channels: meta.stereo.map(|s| if s { 2 } else { 1 }),
        duration: meta.duration,
    }
}

pub fn media_frame_to_flv_tag(
    frame: &MediaFrame,
    nalu_size_length: u8,
) -> FlvAdapterResult<FLVTag> {
    media_frame_to_flv_tag_with_options(frame, nalu_size_length, true)
}

pub fn media_frame_to_flv_tag_with_options(
    frame: &MediaFrame,
    nalu_size_length: u8,
    emit_mod_ex: bool,
) -> FlvAdapterResult<FLVTag> {
    assert!(nalu_size_length == 1 || nalu_size_length == 2 || nalu_size_length == 4);
    let mod_ex_nano = |ts_nano: u64| -> Option<u32> {
        if !emit_mod_ex {
            return None;
        }
        let sub = (ts_nano % 1_000_000) as u32;
        (sub > 0).then_some(sub)
    };

    let flv_dts_ms = frame.get_decode_timestamp_ms().to_u32().unwrap();
    match frame {
        MediaFrame::Audio {
            frame_info,
            payload,
        } => {
            let (audio_header, header_len) = match LegacyAudioTagHeader::try_from(frame_info) {
                Ok(legacy_header) => {
                    let len = legacy_header.encoded_len();
                    (AudioTagHeader::Legacy(legacy_header), len)
                }
                Err(_) => {
                    let ex_header = ExAudioTagHeader::single_track(
                        frame_info.frame_type.try_into()?,
                        frame_info.codec_id.try_into()?,
                        mod_ex_nano(frame_info.timestamp_nano),
                    );
                    let len = ex_header.encoded_len()?;
                    (AudioTagHeader::Enhanced(ex_header), len)
                }
            };
            Ok(FLVTag {
                tag_header: flv_formats::tag::flv_tag_header::FLVTagHeader {
                    tag_type: FLVTagType::Audio,
                    data_size: header_len
                        .checked_add(payload.len())
                        .and_then(|v| v.to_u32())
                        .unwrap(),
                    timestamp: flv_dts_ms,
                    filter_enabled: false,
                },
                body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                    filter: None,
                    body: flv_formats::tag::flv_tag_body::FLVTagBody::Audio {
                        header: audio_header,
                        body: payload.clone(),
                    },
                },
            })
        }
        MediaFrame::Metadata { metadata, .. } => {
            let on_meta_data = stream_metadata_to_on_meta_data(metadata);
            let value = vec![
                amf_formats::amf0::string("onMetaData"),
                amf_formats::amf0::Value::ECMAArray((&on_meta_data).into()),
            ];
            let data_size = value
                .iter()
                .map(amf_formats::amf0::Value::encoded_len)
                .sum::<usize>()
                .to_u32()
                .unwrap();
            Ok(FLVTag {
                tag_header: flv_formats::tag::flv_tag_header::FLVTagHeader {
                    tag_type: FLVTagType::Script,
                    data_size,
                    timestamp: flv_dts_ms,
                    filter_enabled: false,
                },
                body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                    filter: None,
                    body: flv_formats::tag::flv_tag_body::FLVTagBody::Script { value },
                },
            })
        }
        MediaFrame::Video {
            frame_info,
            payload,
        } => {
            let bytes = payload
                .encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                    len_bytes: nalu_size_length,
                })
                .map_err(|err| {
                    FlvAdapterError::RemuxFailed(format!(
                        "remux from video frame to flv video tag failed: {}",
                        err
                    ))
                })?;

            let (video_header, header_len) = if frame_info.codec_id == VideoCodecCommon::AVC {
                let legacy_header: LegacyVideoTagHeader = frame_info.try_into()?;
                let len = legacy_header.encoded_len();
                (VideoTagHeader::Legacy(legacy_header), len)
            } else {
                let fourcc: VideoFourCC = frame_info.codec_id.try_into()?;
                let cts_ms = frame_info
                    .timestamp
                    .pts_ms()
                    .saturating_sub(frame_info.timestamp.dts_ms())
                    as u32;
                let (packet_type, composition_time) = match fourcc {
                    VideoFourCC::AVC | VideoFourCC::HEVC if cts_ms == 0 => {
                        (VideoPacketType::CodedFramesX, None)
                    }
                    VideoFourCC::AVC | VideoFourCC::HEVC => {
                        (VideoPacketType::CodedFrames, Some(cts_ms))
                    }
                    VideoFourCC::VP8 | VideoFourCC::VP9 | VideoFourCC::AV1 => {
                        (VideoPacketType::CodedFrames, None)
                    }
                };
                let ex_header = ExVideoTagHeader::single_track(
                    frame_info.frame_type.into(),
                    packet_type,
                    fourcc,
                    composition_time,
                    mod_ex_nano(frame_info.timestamp.dts()),
                );
                let len = ex_header.encoded_len()?;
                (VideoTagHeader::Enhanced(ex_header), len)
            };

            let tag_header = flv_formats::tag::flv_tag_header::FLVTagHeader {
                tag_type: FLVTagType::Video,
                data_size: header_len
                    .checked_add(bytes.len())
                    .and_then(|v| v.to_u32())
                    .unwrap(),
                timestamp: flv_dts_ms,
                filter_enabled: false,
            };

            Ok(FLVTag {
                tag_header,
                body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                    filter: None,
                    body: flv_formats::tag::flv_tag_body::FLVTagBody::Video {
                        header: video_header,
                        body: bytes,
                    },
                },
            })
        }
        MediaFrame::VideoConfig {
            timestamp_nano,
            config,
            ..
        } => {
            let frame_info = VideoFrameInfo::new(
                config.as_ref().into(),
                FrameType::SequenceStart,
                MediaFrameTimestamp::with_timestamp_nano(*timestamp_nano),
            );
            let span = debug_span!("video_config", ?frame_info);
            let _enter = span.enter();
            match config.as_ref() {
                VideoConfig::H264(h264_cfg) => {
                    let legacy_header: LegacyVideoTagHeader = (&frame_info).try_into()?;
                    if let Some(record) = &h264_cfg.avc_decoder_configuration_record {
                        let bytes = record.encode_to_bytes()?;
                        let tag_header = flv_formats::tag::flv_tag_header::FLVTagHeader {
                            tag_type: FLVTagType::Video,
                            data_size: legacy_header
                                .encoded_len()
                                .checked_add(bytes.len())
                                .and_then(|v| v.to_u32())
                                .unwrap(),
                            timestamp: flv_dts_ms,
                            filter_enabled: false,
                        };
                        tracing::debug!("video sequence header tag header: {:?}", tag_header);
                        Ok(FLVTag {
                            tag_header,
                            body_with_filter:
                                flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                                    filter: None,
                                    body: flv_formats::tag::flv_tag_body::FLVTagBody::Video {
                                        header: VideoTagHeader::Legacy(legacy_header),
                                        body: bytes,
                                    },
                                },
                        })
                    } else {
                        Err(FlvAdapterError::RemuxFailed(
                            "missing avc decoder configuration record for flv video config"
                                .to_string(),
                        ))
                    }
                }
                VideoConfig::Hevc(hevc_cfg) => {
                    let hvcc = hevc_cfg.to_or_get_hvcc().ok_or_else(|| {
                        FlvAdapterError::RemuxFailed(
                            "missing hevc decoder configuration record for flv video config"
                                .to_string(),
                        )
                    })?;
                    let ex_header = ExVideoTagHeader::single_track(
                        FrameTypeFLV::KeyFrame,
                        VideoPacketType::SequenceStart,
                        VideoFourCC::HEVC,
                        None,
                        mod_ex_nano(*timestamp_nano),
                    );
                    let hvcc_bytes = hvcc.encode_to_bytes()?;
                    let tag_header = flv_formats::tag::flv_tag_header::FLVTagHeader {
                        tag_type: FLVTagType::Video,
                        data_size: ex_header
                            .encoded_len()?
                            .checked_add(hvcc_bytes.len())
                            .and_then(|v| v.to_u32())
                            .unwrap(),
                        timestamp: flv_dts_ms,
                        filter_enabled: false,
                    };
                    Ok(FLVTag {
                        tag_header,
                        body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                            filter: None,
                            body: flv_formats::tag::flv_tag_body::FLVTagBody::Video {
                                header: VideoTagHeader::Enhanced(ex_header),
                                body: hvcc_bytes,
                            },
                        },
                    })
                }
                VideoConfig::Av1(av1_cfg) => {
                    let ex_header = ExVideoTagHeader::single_track(
                        FrameTypeFLV::KeyFrame,
                        VideoPacketType::SequenceStart,
                        VideoFourCC::AV1,
                        None,
                        mod_ex_nano(*timestamp_nano),
                    );
                    let av1c_bytes = av1_cfg.av1c.encode_to_bytes()?;
                    let tag_header = flv_formats::tag::flv_tag_header::FLVTagHeader {
                        tag_type: FLVTagType::Video,
                        data_size: ex_header
                            .encoded_len()?
                            .checked_add(av1c_bytes.len())
                            .and_then(|v| v.to_u32())
                            .unwrap(),
                        timestamp: flv_dts_ms,
                        filter_enabled: false,
                    };
                    Ok(FLVTag {
                        tag_header,
                        body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                            filter: None,
                            body: flv_formats::tag::flv_tag_body::FLVTagBody::Video {
                                header: VideoTagHeader::Enhanced(ex_header),
                                body: av1c_bytes,
                            },
                        },
                    })
                }
                VideoConfig::Vp8(vp8_cfg) => {
                    let ex_header = ExVideoTagHeader::single_track(
                        FrameTypeFLV::KeyFrame,
                        VideoPacketType::SequenceStart,
                        VideoFourCC::VP8,
                        None,
                        mod_ex_nano(*timestamp_nano),
                    );
                    let vpcc_bytes = vp8_cfg.vpcc.into_full_box().encode_to_bytes()?;
                    let tag_header = flv_formats::tag::flv_tag_header::FLVTagHeader {
                        tag_type: FLVTagType::Video,
                        data_size: ex_header
                            .encoded_len()?
                            .checked_add(vpcc_bytes.len())
                            .and_then(|v| v.to_u32())
                            .unwrap(),
                        timestamp: flv_dts_ms,
                        filter_enabled: false,
                    };
                    Ok(FLVTag {
                        tag_header,
                        body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                            filter: None,
                            body: flv_formats::tag::flv_tag_body::FLVTagBody::Video {
                                header: VideoTagHeader::Enhanced(ex_header),
                                body: vpcc_bytes,
                            },
                        },
                    })
                }
                VideoConfig::Vp9(vp9_cfg) => {
                    let ex_header = ExVideoTagHeader::single_track(
                        FrameTypeFLV::KeyFrame,
                        VideoPacketType::SequenceStart,
                        VideoFourCC::VP9,
                        None,
                        mod_ex_nano(*timestamp_nano),
                    );
                    let vpcc_bytes = vp9_cfg.vpcc.into_full_box().encode_to_bytes()?;
                    let tag_header = flv_formats::tag::flv_tag_header::FLVTagHeader {
                        tag_type: FLVTagType::Video,
                        data_size: ex_header
                            .encoded_len()?
                            .checked_add(vpcc_bytes.len())
                            .and_then(|v| v.to_u32())
                            .unwrap(),
                        timestamp: flv_dts_ms,
                        filter_enabled: false,
                    };
                    Ok(FLVTag {
                        tag_header,
                        body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                            filter: None,
                            body: flv_formats::tag::flv_tag_body::FLVTagBody::Video {
                                header: VideoTagHeader::Enhanced(ex_header),
                                body: vpcc_bytes,
                            },
                        },
                    })
                }
            }
        }
        MediaFrame::AudioConfig {
            timestamp_nano,
            audio_format,
            config,
        } => {
            let frame_info = AudioFrameInfo::new(
                config.as_ref().into(),
                FrameType::SequenceStart,
                audio_format.sample_rate,
                audio_format.sample_format,
                audio_format.channels,
                *timestamp_nano,
            );
            let span = debug_span!("audio_config", ?frame_info);
            let _enter = span.enter();
            match config.as_ref() {
                AudioConfig::AAC(config) => {
                    let legacy_header: LegacyAudioTagHeader = (&frame_info).try_into()?;
                    let bytes = config.to_bytes()?;
                    Ok(FLVTag {
                        tag_header: flv_formats::tag::flv_tag_header::FLVTagHeader {
                            tag_type: FLVTagType::Audio,
                            data_size: legacy_header
                                .encoded_len()
                                .checked_add(bytes.len())
                                .and_then(|v| v.to_u32())
                                .unwrap(),
                            timestamp: flv_dts_ms,
                            filter_enabled: false,
                        },
                        body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                            filter: None,
                            body: flv_formats::tag::flv_tag_body::FLVTagBody::Audio {
                                header: AudioTagHeader::Legacy(legacy_header),
                                body: bytes,
                            },
                        },
                    })
                }
                AudioConfig::Opus(opus) => {
                    let ex_header = ExAudioTagHeader::single_track(
                        AudioPacketType::SequenceStart,
                        AudioFourCC::OPUS,
                        mod_ex_nano(*timestamp_nano),
                    );
                    let head_bytes = opus.to_opus_head()?.encode_to_bytes()?;
                    Ok(FLVTag {
                        tag_header: flv_formats::tag::flv_tag_header::FLVTagHeader {
                            tag_type: FLVTagType::Audio,
                            data_size: ex_header
                                .encoded_len()?
                                .checked_add(head_bytes.len())
                                .and_then(|v| v.to_u32())
                                .unwrap(),
                            timestamp: flv_dts_ms,
                            filter_enabled: false,
                        },
                        body_with_filter: flv_formats::tag::flv_tag_body::FLVTagBodyWithFilter {
                            filter: None,
                            body: flv_formats::tag::flv_tag_body::FLVTagBody::Audio {
                                header: AudioTagHeader::Enhanced(ex_header),
                                body: head_bytes,
                            },
                        },
                    })
                }
            }
        }
    }
}

fn decode_single_audio_track(
    dts_ms: u32,
    packet_type: AudioPacketType,
    codec_id: AudioCodecCommon,
    legacy_format: Option<(SampleRate, SampleFormat, ChannelLayout)>,
    timestamp_nano_offset: Option<u32>,
    body: Bytes,
    cached_format: Option<AudioFormat>,
) -> FlvAdapterResult<Option<MediaFrame>> {
    if packet_type == AudioPacketType::MultichannelConfig
        || (packet_type == AudioPacketType::SequenceEnd && body.is_empty())
    {
        return Ok(None);
    }
    let (sample_rate, sample_format, channels) = if let Some(fmt) = legacy_format {
        fmt
    } else if let Some(cached) = cached_format {
        let ch = if codec_id == AudioCodecCommon::OPUS {
            body.first().map_or(cached.channels, |&b| {
                ChannelLayout::from_count(OpusToc::from_byte(b).channels().get())
            })
        } else {
            cached.channels
        };
        (cached.sample_rate, cached.sample_format, ch)
    } else if codec_id == AudioCodecCommon::OPUS {
        let ch = body.first().map_or(ChannelLayout::Stereo, |&b| {
            ChannelLayout::from_count(OpusToc::from_byte(b).channels().get())
        });
        (SampleRate::Hz48000, SampleFormat::S16, ch)
    } else {
        (
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
        )
    };

    let ts_nano = u64::from(dts_ms)
        .checked_mul(1_000_000)
        .and_then(|v| v.checked_add(u64::from(timestamp_nano_offset.unwrap_or(0))))
        .unwrap();

    let frame_info = AudioFrameInfo::new(
        codec_id,
        packet_type.try_into()?,
        sample_rate,
        sample_format,
        channels,
        ts_nano,
    );
    if frame_info.frame_type == FrameType::SequenceStart {
        let (audio_format, audio_config) = match frame_info.codec_id {
            AudioCodecCommon::AAC => {
                let asc = AudioSpecificConfig::parse(&body)?;
                let fmt = AudioFormat::try_from(&asc).unwrap_or(frame_info.format);
                (fmt, AudioConfig::from(asc))
            }
            AudioCodecCommon::OPUS => {
                let head = OpusHead::decode_from_bytes(body)?;
                let cfg = AudioConfig::Opus(OpusConfig::from_opus_head(&head));
                let fmt = cfg.audio_format()?;
                (fmt, cfg)
            }
            other => {
                return Err(FlvAdapterError::RemuxFailed(format!(
                    "unsupported audio sequence start codec in flv: {:?}",
                    other
                )));
            }
        };
        tracing::debug!("got audio config: {:?}", audio_config);
        return Ok(Some(MediaFrame::AudioConfig {
            timestamp_nano: ts_nano,
            audio_format,
            config: Box::new(audio_config),
        }));
    }
    Ok(Some(MediaFrame::Audio {
        frame_info,
        payload: body,
    }))
}

#[allow(clippy::too_many_arguments)]
fn decode_single_video_track(
    dts_ms: u32,
    packet_type: VideoPacketType,
    frame_type_flv: FrameTypeFLV,
    codec_id: VideoCodecCommon,
    composition_time: Option<u32>,
    timestamp_nano_offset: Option<u32>,
    body: Bytes,
    nalu_size_length: u8,
    layer_id: Option<String>,
) -> FlvAdapterResult<Option<MediaFrame>> {
    if packet_type == VideoPacketType::Metadata || frame_type_flv == FrameTypeFLV::CommandFrame {
        return Ok(None);
    }
    match packet_type {
        VideoPacketType::SequenceStart => {
            let video_config = match codec_id {
                VideoCodecCommon::AVC => {
                    let config = AvcDecoderConfigurationRecord::decode_from_bytes(body)?;
                    VideoConfig::from(config)
                }
                VideoCodecCommon::HEVC => {
                    let config = HevcDecoderConfigurationRecord::decode_from_bytes(body)?;
                    VideoConfig::from(config)
                }
                VideoCodecCommon::AV1 => {
                    let config = Av1CodecConfigurationRecord::decode_from_bytes(body)?;
                    VideoConfig::from(config)
                }
                VideoCodecCommon::VP8 => {
                    let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body)?;
                    VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc))
                }
                VideoCodecCommon::VP9 => {
                    let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body)?;
                    VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(vpcc))
                }
                other => {
                    return Err(FlvAdapterError::RemuxFailed(format!(
                        "unsupported video sequence start codec in flv: {:?}",
                        other
                    )));
                }
            };
            tracing::debug!("got video config: {:#?}", video_config);
            let ts_nano = u64::from(dts_ms)
                .checked_mul(1_000_000)
                .and_then(|v| v.checked_add(u64::from(timestamp_nano_offset.unwrap_or(0))))
                .unwrap();
            Ok(Some(MediaFrame::VideoConfig {
                timestamp_nano: ts_nano,
                config: Box::new(video_config),
                layer_id,
            }))
        }
        VideoPacketType::MPEG2TSSequenceStart => Err(FlvAdapterError::RemuxFailed(
            "mpeg2ts sequence start in flv is not supported".to_string(),
        )),
        VideoPacketType::SequenceEnd if body.is_empty() => Ok(None),
        _ => {
            let nalus = codec_common::video::reader::parse_nal_units_zero_copy(
                body,
                codec_id,
                NaluPackaging::LengthPrefixed {
                    len_bytes: nalu_size_length,
                },
            )
            .map_err(|err| {
                FlvAdapterError::RemuxFailed(format!(
                    "demux video nalus for codec id: {:?} failed: {}",
                    codec_id, err
                ))
            })?;
            let frame_type = if packet_type == VideoPacketType::SequenceEnd {
                FrameType::SequenceEnd
            } else if frame_type_flv == FrameTypeFLV::KeyFrame || nalus.has_idr() {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            let base_dts_nano = u64::from(dts_ms)
                .checked_mul(1_000_000)
                .and_then(|v| v.checked_add(u64::from(timestamp_nano_offset.unwrap_or(0))))
                .unwrap();
            let mut timestamp = MediaFrameTimestamp::with_timestamp_nano(base_dts_nano);
            timestamp.apply_offset_ms(u64::from(composition_time.unwrap_or(0)));
            let mut info = VideoFrameInfo::new(codec_id, frame_type, timestamp);
            info.layer_id = layer_id;
            Ok(Some(MediaFrame::Video {
                frame_info: info,
                payload: nalus,
            }))
        }
    }
}

/// Demux an [`FLVTag`] (including Enhanced FLV `ModEx` and `Multitrack` `OneTrack` / `ManyTracks` /
/// `ManyTracksManyCodecs`) into zero, one, or multiple [`MediaFrame`]s while updating per-track
/// codec parameters in [`FlvDemuxState`].
pub fn flv_tag_to_media_frames(
    tag: FLVTag,
    state: &mut FlvDemuxState,
) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
    let dts_ms = tag.tag_header.timestamp;
    match tag.body_with_filter.body {
        FLVTagBody::Script { ref value } => {
            let mut map = HashMap::new();
            for v in value {
                if let Ok(pairs) = v.clone().try_into_pairs() {
                    for (k, val) in pairs {
                        map.insert(k, val);
                    }
                }
            }
            let on_meta_data = OnMetaData::from(map);
            let metadata = on_meta_data_to_stream_metadata(&on_meta_data);
            Ok(smallvec![MediaFrame::Metadata {
                timestamp_nano: u64::from(dts_ms).checked_mul(1_000_000).unwrap(),
                metadata: Box::new(metadata),
            }])
        }
        FLVTagBody::Audio { header, body } => match header {
            AudioTagHeader::Legacy(legacy) => {
                // FFmpeg can emit AF 00 before the ADTS filter supplies the ASC.
                // Keep the raw tag on the tap without replacing the current config.
                if legacy.is_aac() && legacy.is_aac_sequence_header() && body.is_empty() {
                    return Ok(SmallVec::new());
                }
                let info: AudioTagHeaderWithoutMultiTrack = (&legacy).into();
                let legacy_fmt = info.legacy_info.map(|l| {
                    (
                        l.sound_rate.into(),
                        l.sound_size.into(),
                        l.sound_type.into(),
                    )
                });
                let mut out = SmallVec::new();
                if let Some(frame) = decode_single_audio_track(
                    dts_ms,
                    info.packet_type,
                    info.codec_id,
                    legacy_fmt,
                    None,
                    body,
                    state.audio_formats.get(&0).copied(),
                )? {
                    if let MediaFrame::AudioConfig { audio_format, .. } = &frame {
                        state.audio_formats.insert(0, *audio_format);
                    }
                    out.push(frame);
                }
                Ok(out)
            }
            AudioTagHeader::Enhanced(ex) => {
                let mut track_ids: SmallVec<[u8; 4]> = ex.tracks.keys().copied().collect();
                track_ids.sort_unstable();
                let mut out = SmallVec::with_capacity(track_ids.len());
                for track_id in track_ids {
                    let track = &ex.tracks[&track_id];
                    let payload = track.payload.clone().unwrap_or_else(|| body.clone());
                    if let Some(frame) = decode_single_audio_track(
                        dts_ms,
                        ex.packet_type,
                        track.codec.into(),
                        None,
                        ex.packet_mod_ex.timestamp_nano,
                        payload,
                        state.audio_formats.get(&track_id).copied(),
                    )? {
                        if let MediaFrame::AudioConfig { audio_format, .. } = &frame {
                            state.audio_formats.insert(track_id, *audio_format);
                        }
                        out.push(frame);
                    }
                }
                Ok(out)
            }
        },
        FLVTagBody::Video { header, body } => match header {
            VideoTagHeader::Legacy(legacy) => {
                let info: VideoTagHeaderWithoutMultiTrack = (&legacy).into();
                let nalu_len = state.video_nalu_length_for(0);
                let mut out = SmallVec::new();
                if let Some(frame) = decode_single_video_track(
                    dts_ms,
                    info.packet_type,
                    info.frame_type,
                    info.codec_id,
                    info.composition_time,
                    None,
                    body,
                    nalu_len,
                    None,
                )? {
                    if let MediaFrame::VideoConfig { config, .. } = &frame
                        && let Some(len) = config.nalu_length_size()
                    {
                        state.video_nalu_lengths.insert(0, len);
                    }
                    out.push(frame);
                }
                Ok(out)
            }
            VideoTagHeader::Enhanced(ex) => {
                if ex.packet_type == VideoPacketType::Metadata
                    || ex.frame_type == FrameTypeFLV::CommandFrame
                {
                    return Ok(SmallVec::new());
                }
                let is_multitrack = ex.track_type.is_some();
                let mut track_ids: SmallVec<[u8; 4]> = ex.tracks.keys().copied().collect();
                track_ids.sort_unstable();
                let mut out = SmallVec::with_capacity(track_ids.len());
                for track_id in track_ids {
                    let track = &ex.tracks[&track_id];
                    let payload = track.payload.clone().unwrap_or_else(|| body.clone());
                    let nalu_len = state.video_nalu_length_for(track_id);
                    let layer_id = is_multitrack.then(|| track_id.to_string());
                    if let Some(frame) = decode_single_video_track(
                        dts_ms,
                        ex.packet_type,
                        ex.frame_type,
                        track.codec.into(),
                        track.composition_time,
                        ex.packet_mod_ex.timestamp_nano,
                        payload,
                        nalu_len,
                        layer_id,
                    )? {
                        if let MediaFrame::VideoConfig { config, .. } = &frame
                            && let Some(len) = config.nalu_length_size()
                        {
                            state.video_nalu_lengths.insert(track_id, len);
                        }
                        out.push(frame);
                    }
                }
                Ok(out)
            }
        },
    }
}

pub fn flv_tag_to_media_frame(tag: FLVTag, nalu_size_length: u8) -> FlvAdapterResult<MediaFrame> {
    let span = tracing::debug_span!(
        "flv tag to media frame",
        packet_type=?tag.tag_header.tag_type,
        data_size=tag.tag_header.data_size,
        timestamp=tag.tag_header.timestamp,
    );
    let _enter = span.enter();
    match tag.body_with_filter.body {
        FLVTagBody::Audio { header, body } => {
            let tag_header_info: AudioTagHeaderWithoutMultiTrack = (&header).try_into()?;
            let span = tracing::debug_span!(
                "audio",
                packet_type=?tag_header_info.packet_type,
                codec=?tag_header_info.codec_id,
                timestamp_nano=tag_header_info.timestamp_nano.unwrap_or(0),
            );
            let _ = span.enter();
            let (sample_rate, sample_format, channels) = match tag_header_info.legacy_info {
                Some(legacy) => (
                    legacy.sound_rate.into(),
                    legacy.sound_size.into(),
                    legacy.sound_type.into(),
                ),
                None if tag_header_info.codec_id == AudioCodecCommon::OPUS => {
                    let ch = body.first().map_or(ChannelLayout::Stereo, |&b| {
                        ChannelLayout::from_count(OpusToc::from_byte(b).channels().get())
                    });
                    (SampleRate::Hz48000, SampleFormat::S16, ch)
                }
                None => (
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                ),
            };
            let ts_nano = tag
                .tag_header
                .timestamp
                .to_u64()
                .and_then(|v| v.checked_mul(1_000_000))
                .and_then(|v| {
                    v.checked_add(
                        tag_header_info
                            .timestamp_nano
                            .unwrap_or(0)
                            .to_u64()
                            .unwrap(),
                    )
                })
                .unwrap();
            let frame_info = AudioFrameInfo::new(
                tag_header_info.codec_id,
                tag_header_info.packet_type.try_into()?,
                sample_rate,
                sample_format,
                channels,
                ts_nano,
            );
            if frame_info.frame_type == FrameType::SequenceStart {
                let (audio_format, audio_config) = match frame_info.codec_id {
                    AudioCodecCommon::AAC => {
                        let asc = AudioSpecificConfig::parse(&body)?;
                        let fmt = AudioFormat::try_from(&asc).unwrap_or(frame_info.format);
                        (fmt, AudioConfig::from(asc))
                    }
                    AudioCodecCommon::OPUS => {
                        let head = OpusHead::decode_from_bytes(body)?;
                        let cfg = AudioConfig::Opus(OpusConfig::from_opus_head(&head));
                        let fmt = cfg.audio_format()?;
                        (fmt, cfg)
                    }
                    other => {
                        return Err(FlvAdapterError::RemuxFailed(format!(
                            "unsupported audio sequence start codec in flv: {:?}",
                            other
                        )));
                    }
                };
                tracing::debug!("got audio config: {:?}", audio_config);
                return Ok(MediaFrame::AudioConfig {
                    timestamp_nano: ts_nano,
                    audio_format,
                    config: Box::new(audio_config),
                });
            }
            Ok(MediaFrame::Audio {
                frame_info,
                payload: body,
            })
        }
        FLVTagBody::Script { ref value } => {
            let mut map = HashMap::new();
            for v in value {
                let pairs = v.clone().try_into_pairs();
                if let Ok(pairs) = pairs {
                    for (k, v) in pairs {
                        map.insert(k, v);
                    }
                }
            }
            let on_meta_data = OnMetaData::from(map);
            let metadata = on_meta_data_to_stream_metadata(&on_meta_data);

            Ok(MediaFrame::Metadata {
                timestamp_nano: tag
                    .tag_header
                    .timestamp
                    .to_u64()
                    .and_then(|v| v.checked_mul(1_000_000))
                    .unwrap(),
                metadata: Box::new(metadata),
            })
        }
        FLVTagBody::Video { header, body } => {
            let tag_header_info: VideoTagHeaderWithoutMultiTrack = (&header).try_into()?;
            let span = tracing::debug_span!(
                "video",
                packet_type=?tag_header_info.packet_type,
                codec=?tag_header_info.codec_id,
                frame_type=?tag_header_info.frame_type,
                cts=tag_header_info.composition_time.unwrap_or(0),
                timestamp_nano=tag_header_info.timestamp_nano.unwrap_or(0),
            );
            let _enter = span.enter();
            match tag_header_info.packet_type {
                VideoPacketType::SequenceStart => {
                    let video_config = match tag_header_info.codec_id {
                        VideoCodecCommon::AVC => {
                            let config = AvcDecoderConfigurationRecord::decode_from_bytes(body)?;
                            VideoConfig::from(config)
                        }
                        VideoCodecCommon::HEVC => {
                            let config = HevcDecoderConfigurationRecord::decode_from_bytes(body)?;
                            VideoConfig::from(config)
                        }
                        VideoCodecCommon::AV1 => {
                            let config = Av1CodecConfigurationRecord::decode_from_bytes(body)?;
                            VideoConfig::from(config)
                        }
                        VideoCodecCommon::VP8 => {
                            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body)?;
                            VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc))
                        }
                        VideoCodecCommon::VP9 => {
                            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body)?;
                            VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(vpcc))
                        }
                        other => {
                            return Err(FlvAdapterError::RemuxFailed(format!(
                                "unsupported video sequence start codec in flv: {:?}",
                                other
                            )));
                        }
                    };
                    tracing::debug!("got video config: {:#?}", video_config);
                    let ts_nano = tag
                        .tag_header
                        .timestamp
                        .to_u64()
                        .and_then(|v| v.checked_mul(1_000_000))
                        .and_then(|v| {
                            v.checked_add(u64::from(tag_header_info.timestamp_nano.unwrap_or(0)))
                        })
                        .unwrap();
                    Ok(MediaFrame::VideoConfig {
                        timestamp_nano: ts_nano,
                        config: Box::new(video_config),
                        layer_id: None,
                    })
                }
                VideoPacketType::MPEG2TSSequenceStart => Err(FlvAdapterError::RemuxFailed(
                    "mpeg2ts sequence start in flv is not supported".to_string(),
                )),
                _ => {
                    let nalus = codec_common::video::reader::parse_nal_units_zero_copy(
                        body,
                        tag_header_info.codec_id,
                        NaluPackaging::LengthPrefixed {
                            len_bytes: nalu_size_length,
                        },
                    )
                    .map_err(|err| {
                        FlvAdapterError::RemuxFailed(format!(
                            "demux video nalus for codec id: {:?} failed: {}",
                            tag_header_info.codec_id, err
                        ))
                    })?;
                    let frame_type = if tag_header_info.packet_type == VideoPacketType::SequenceEnd
                    {
                        FrameType::SequenceEnd
                    } else if tag_header_info.frame_type == FrameTypeFLV::KeyFrame
                        || nalus.has_idr()
                    {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    };
                    let base_dts_nano = tag
                        .tag_header
                        .timestamp
                        .to_u64()
                        .and_then(|v| v.checked_mul(1_000_000))
                        .and_then(|v| {
                            v.checked_add(u64::from(tag_header_info.timestamp_nano.unwrap_or(0)))
                        })
                        .unwrap();
                    let mut timestamp = MediaFrameTimestamp::with_timestamp_nano(base_dts_nano);
                    timestamp
                        .apply_offset_ms(u64::from(tag_header_info.composition_time.unwrap_or(0)));
                    Ok(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            tag_header_info.codec_id,
                            frame_type,
                            timestamp,
                        ),
                        payload: nalus,
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;

    use super::*;

    #[test]
    fn test_enhanced_flv_opus_sequence_header_and_coded_frame_wire_roundtrip() {
        let opus_cfg = OpusConfig {
            sample_rate: SampleRate::Hz48000,
            channels: ChannelLayout::Channels(6),
            pre_skip: 312,
            output_gain: codec_opus::head::Q7_8Db::from_raw(-128),
            channel_mapping: None,
            inband_fec: true,
            dtx: false,
        };
        let cfg_frame = MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Channels(6),
            },
            config: Box::new(AudioConfig::Opus(opus_cfg)),
        };

        let flv_cfg_tag = media_frame_to_flv_tag(&cfg_frame, 4).unwrap();
        let cfg_wire = flv_cfg_tag.encode_to_bytes().unwrap();
        assert_eq!(
            cfg_wire.len(),
            11 + flv_cfg_tag.tag_header.data_size as usize
        );

        let parsed_cfg_tag = FLVTag::decode_from_bytes(cfg_wire).unwrap();
        let MediaFrame::AudioConfig {
            audio_format,
            config,
            ..
        } = flv_tag_to_media_frame(parsed_cfg_tag, 4).unwrap()
        else {
            panic!("expected AudioConfig");
        };
        assert_eq!(audio_format.sample_rate, SampleRate::Hz48000);
        assert_eq!(audio_format.channels, ChannelLayout::Channels(6));
        match *config {
            AudioConfig::Opus(ref c) => {
                assert_eq!(c.pre_skip, 312);
                assert_eq!(c.output_gain, codec_opus::head::Q7_8Db::from_raw(-128));
                assert_eq!(c.channels, ChannelLayout::Channels(6));
                assert!(c.channel_mapping.is_some());
            }
            _ => panic!("expected Opus config"),
        }

        // Coded Opus frame with sub-millisecond timestamp (`22_500_000` ns = 22ms + 500_000ns ModEx)
        let audio_frame = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                22_500_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0x11, 0x22, 0x33]),
        };
        let flv_aud_tag = media_frame_to_flv_tag(&audio_frame, 4).unwrap();
        let aud_wire = flv_aud_tag.encode_to_bytes().unwrap();
        assert_eq!(
            aud_wire.len(),
            11 + flv_aud_tag.tag_header.data_size as usize
        );

        let parsed_aud_tag = FLVTag::decode_from_bytes(aud_wire).unwrap();
        let MediaFrame::Audio {
            frame_info,
            payload,
        } = flv_tag_to_media_frame(parsed_aud_tag, 4).unwrap()
        else {
            panic!("expected Audio frame");
        };
        assert_eq!(frame_info.codec_id, AudioCodecCommon::OPUS);
        assert_eq!(frame_info.format.sample_rate, SampleRate::Hz48000);
        assert_eq!(frame_info.format.channels, ChannelLayout::Stereo);
        assert_eq!(frame_info.timestamp_nano, 22_500_000);
        assert_eq!(&payload[..], &[0xFC, 0x11, 0x22, 0x33]);
    }

    #[test]
    fn test_enhanced_flv_vp8_sequence_header_and_coded_frame_wire_roundtrip() {
        let mut vpcc = VpCodecConfigurationRecord::vp8_default();
        vpcc.video_full_range_flag = true;
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc))),
            layer_id: None,
        };
        let flv_cfg_tag = media_frame_to_flv_tag(&cfg_frame, 4).unwrap();
        let cfg_wire = flv_cfg_tag.encode_to_bytes().unwrap();
        assert_eq!(
            cfg_wire.len(),
            11 + flv_cfg_tag.tag_header.data_size as usize
        );

        let parsed_cfg_tag = FLVTag::decode_from_bytes(cfg_wire).unwrap();
        let MediaFrame::VideoConfig { config, .. } =
            flv_tag_to_media_frame(parsed_cfg_tag, 4).unwrap()
        else {
            panic!("expected VideoConfig");
        };
        assert!(matches!(*config, VideoConfig::Vp8(ref c) if c.vpcc == vpcc));

        // Keyframe 640x360 VP8 bitstream: tag (frame_type=0, ver=0, show=1, part0=2 -> 0x000050 LE = [0x50, 0x00, 0x00])
        // + sync [0x9D, 0x01, 0x2A] + 640 LE [0x80, 0x02] + 360 LE [0x68, 0x01] + 2B part0
        let raw_vp8_kf = Bytes::from_static(&[
            0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x11, 0x22,
        ]);
        let video_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(33_250_000),
            ),
            payload: codec_common::video::VideoFrameUnit::Vp8 {
                frame: raw_vp8_kf.clone(),
            },
        };
        let flv_vid_tag = media_frame_to_flv_tag(&video_frame, 4).unwrap();
        let vid_wire = flv_vid_tag.encode_to_bytes().unwrap();
        assert_eq!(
            vid_wire.len(),
            11 + flv_vid_tag.tag_header.data_size as usize
        );

        let parsed_vid_tag = FLVTag::decode_from_bytes(vid_wire).unwrap();
        let MediaFrame::Video {
            frame_info,
            payload,
        } = flv_tag_to_media_frame(parsed_vid_tag, 4).unwrap()
        else {
            panic!("expected Video frame");
        };
        assert_eq!(frame_info.codec_id, VideoCodecCommon::VP8);
        assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
        assert_eq!(frame_info.timestamp.pts(), 33_250_000);
        assert!(matches!(
            payload,
            codec_common::video::VideoFrameUnit::Vp8 { ref frame } if frame == &raw_vp8_kf
        ));
    }

    #[test]
    fn test_enhanced_flv_vp9_sequence_header_and_coded_frame_wire_roundtrip() {
        use std::num::NonZeroU32;

        use codec_vp9::header::{
            Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
            Vp9IntraFrameInfo, Vp9Profile,
        };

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
        let vp9_cfg = Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap());
        let expected_vpcc = vp9_cfg.vpcc;
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp9(vp9_cfg)),
            layer_id: None,
        };
        let flv_cfg = media_frame_to_flv_tag(&cfg_frame, 4).unwrap();
        let cfg_wire = flv_cfg.encode_to_bytes().unwrap();
        let parsed_cfg = FLVTag::decode_from_bytes(cfg_wire).unwrap();
        let MediaFrame::VideoConfig { config, .. } = flv_tag_to_media_frame(parsed_cfg, 4).unwrap()
        else {
            panic!("expected VP9 VideoConfig");
        };
        assert!(matches!(*config, VideoConfig::Vp9(ref c) if c.vpcc == expected_vpcc));

        let raw_vp9_kf = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x33, 0x44]).unwrap());
        let vid_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP9,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(40_000_000),
            ),
            payload: codec_common::video::VideoFrameUnit::Vp9 {
                frame: raw_vp9_kf.clone(),
            },
        };
        let flv_vid = media_frame_to_flv_tag(&vid_frame, 4).unwrap();
        let vid_wire = flv_vid.encode_to_bytes().unwrap();
        let parsed_vid = FLVTag::decode_from_bytes(vid_wire).unwrap();
        let MediaFrame::Video {
            frame_info,
            payload,
        } = flv_tag_to_media_frame(parsed_vid, 4).unwrap()
        else {
            panic!("expected VP9 Video");
        };
        assert_eq!(frame_info.codec_id, VideoCodecCommon::VP9);
        assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
        assert!(matches!(
            payload,
            codec_common::video::VideoFrameUnit::Vp9 { ref frame } if frame == &raw_vp9_kf
        ));
    }

    #[test]
    fn test_enhanced_flv_hevc_sequence_header_and_coded_frame_wire_roundtrip() {
        use std::num::NonZeroU32;

        use codec_common::video::{HevcVideoConfig, VideoFrameUnit};
        use codec_hevc::{
            nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
            params::{HevcPps, HevcSps, HevcVps},
            ptl::HevcProfileTierLevel,
        };

        let vps = HevcVps::default();
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(1920).unwrap(),
            NonZeroU32::new(1080).unwrap(),
            HevcProfileTierLevel::default(),
        );
        let pps = HevcPps::default();
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(HevcVideoConfig {
                vps: Some(vps),
                sps: Some(sps),
                pps: Some(pps),
                hvcc: None,
            })),
            layer_id: None,
        };
        let flv_cfg = media_frame_to_flv_tag(&cfg_frame, 4).unwrap();
        let cfg_wire = flv_cfg.encode_to_bytes().unwrap();
        let parsed_cfg = FLVTag::decode_from_bytes(cfg_wire).unwrap();
        let MediaFrame::VideoConfig { config, .. } = flv_tag_to_media_frame(parsed_cfg, 4).unwrap()
        else {
            panic!("expected HEVC VideoConfig");
        };
        assert_eq!(config.dimensions(), Some((1920, 1080)));
        assert_eq!(config.nalu_length_size(), Some(4));

        // 1. CodedFramesX (CTS == 0) + IDR_W_RADL
        let idr_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
            Bytes::from_static(&[0xAA, 0xBB, 0xCC]),
        );
        let kf_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::HEVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(33_000_000),
            ),
            payload: VideoFrameUnit::Hevc {
                nal_units: vec![idr_nalu.clone()],
            },
        };
        let kf_wire = media_frame_to_flv_tag(&kf_frame, 4)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let MediaFrame::Video {
            frame_info: kf_info,
            payload: kf_payload,
        } = flv_tag_to_media_frame(FLVTag::decode_from_bytes(kf_wire).unwrap(), 4).unwrap()
        else {
            panic!("expected HEVC KeyFrame");
        };
        assert_eq!(kf_info.codec_id, VideoCodecCommon::HEVC);
        assert_eq!(kf_info.frame_type, FrameType::KeyFrame);
        assert_eq!(kf_info.timestamp.dts_ms(), 33);
        assert_eq!(kf_info.timestamp.pts_ms(), 33);
        assert!(
            matches!(kf_payload, VideoFrameUnit::Hevc { ref nal_units } if nal_units == &[idr_nalu])
        );

        // 2. CodedFrames (CTS == 66ms B-frame offset)
        let trail_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::TrailR),
            Bytes::from_static(&[0x11, 0x22]),
        );
        let mut ts_b = MediaFrameTimestamp::with_timestamp_ms(66);
        ts_b.apply_offset_ms(66); // DTS = 66ms, PTS = 132ms (CTS = 66ms)
        let b_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, FrameType::CodedFrames, ts_b),
            payload: VideoFrameUnit::Hevc {
                nal_units: vec![trail_nalu.clone()],
            },
        };
        let b_wire = media_frame_to_flv_tag(&b_frame, 4)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let MediaFrame::Video {
            frame_info: b_info,
            payload: b_payload,
        } = flv_tag_to_media_frame(FLVTag::decode_from_bytes(b_wire).unwrap(), 4).unwrap()
        else {
            panic!("expected HEVC B-frame");
        };
        assert_eq!(b_info.timestamp.dts_ms(), 66);
        assert_eq!(b_info.timestamp.pts_ms(), 132);
        assert!(
            matches!(b_payload, VideoFrameUnit::Hevc { ref nal_units } if nal_units == &[trail_nalu])
        );
    }

    #[test]
    fn test_enhanced_flv_av1_sequence_header_and_coded_frame_wire_roundtrip() {
        use std::num::NonZeroU32;

        use codec_av1::{
            obu::{Av1Obu, Av1ObuType, encode_av1_obus},
            seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
        };
        use codec_common::video::{Av1VideoConfig, VideoFrameUnit};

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
        let av1_cfg = Av1VideoConfig::from_sequence_header(&seq, None);
        let cfg_wire = media_frame_to_flv_tag(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(av1_cfg)),
                layer_id: None,
            },
            4,
        )
        .unwrap()
        .encode_to_bytes()
        .unwrap();
        let MediaFrame::VideoConfig { config, .. } =
            flv_tag_to_media_frame(FLVTag::decode_from_bytes(cfg_wire).unwrap(), 4).unwrap()
        else {
            panic!("expected AV1 VideoConfig");
        };
        assert_eq!(config.dimensions(), Some((1920, 1080)));
        assert_eq!(config.nalu_length_size(), None);

        let kf_obus = encode_av1_obus(&[
            seq.to_obu().unwrap(),
            Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x00, 0xDE, 0xAD])),
        ]);
        let kf_wire = media_frame_to_flv_tag(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(41_500_000),
                ),
                payload: VideoFrameUnit::Av1 {
                    frame: kf_obus.clone(),
                },
            },
            4,
        )
        .unwrap()
        .encode_to_bytes()
        .unwrap();
        let MediaFrame::Video {
            frame_info,
            payload,
        } = flv_tag_to_media_frame(FLVTag::decode_from_bytes(kf_wire).unwrap(), 4).unwrap()
        else {
            panic!("expected AV1 Video");
        };
        assert_eq!(frame_info.codec_id, VideoCodecCommon::AV1);
        assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
        assert_eq!(frame_info.timestamp.pts(), 41_500_000);
        assert!(matches!(payload, VideoFrameUnit::Av1 { ref frame } if frame == &kf_obus));
    }

    #[test]
    fn test_enhanced_flv_without_mod_ex_writes_direct_fourcc_header_for_mpegts_js() {
        // Sub-millisecond timestamp (22.5ms) with emit_mod_ex = false MUST omit ModEx (PacketType 7)
        // so browser HTTP-FLV demuxers (mpegts.js 1.8.0) see FourCC directly at tag body bytes [1..5].
        let opus_frame = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                22_500_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0xAA, 0xBB]),
        };
        let no_modex_wire = media_frame_to_flv_tag_with_options(&opus_frame, 4, false)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        // 11-byte FLVTagHeader, then body[0] = 0x91 (SoundFormat=9 ExHeader, PacketType=1 CodedFrames),
        // body[1..5] = b"Opus", body[5..] = payload
        assert_eq!(no_modex_wire[11], 0x91);
        assert_eq!(&no_modex_wire[12..16], b"Opus");
        assert_eq!(&no_modex_wire[16..], &[0xFC, 0xAA, 0xBB]);
    }
}
