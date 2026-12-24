use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    errors::CodecCommonError,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo},
};
use flv_formats::tag::{
    FLVTag,
    audio_tag_header::{AudioTagHeader, LegacyAudioTagHeader, SoundFormat},
    enhanced::{
        ex_audio::ex_audio_header::{AudioFourCC, ExAudioTagHeader},
        ex_video::ex_video_header::{ExVideoTagHeader, VideoFourCC, VideoPacketType},
    },
    flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
    flv_tag_header::{FLVTagHeader, FLVTagType},
    on_meta_data::AudioCodecId,
    video_tag_header::{AVCPacketType, CodecID, LegacyVideoTagHeader, VideoTagHeader},
};
use media_core::MediaFrame;
use wire_codec::{NaluPackaging, WireCodecError, WireEncode, WireEncodeWith};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{FlvAdapterError, FlvAdapterResult, MAX_TAG_DATA_BYTES},
    metadata,
};

/// Output choices made once per delivery. A legacy MP3 viewer can coexist
/// with a FourCC viewer on the same publication.
#[derive(Clone, Copy, Debug)]
pub struct FlvMuxOptions {
    emit_mod_ex: bool,
    aac_fourcc: bool,
    avc_fourcc: bool,
    enhanced: bool,
    mp3_fourcc: bool,
    ac3: bool,
}

impl FlvMuxOptions {
    pub const STANDARD: Self = Self {
        emit_mod_ex: false,
        aac_fourcc: false,
        avc_fourcc: false,
        enhanced: false,
        mp3_fourcc: false,
        ac3: false,
    };

    pub const fn enhanced(emit_mod_ex: bool) -> Self {
        Self::negotiated(emit_mod_ex, true, true)
    }

    pub const fn negotiated(emit_mod_ex: bool, mp3_fourcc: bool, ac3: bool) -> Self {
        Self {
            emit_mod_ex,
            aac_fourcc: true,
            avc_fourcc: true,
            enhanced: true,
            mp3_fourcc,
            ac3,
        }
    }

    /// AAC and AVC need a FourCC header to carry ModEx. A viewer may
    /// advertise nano offsets while accepting only a subset of FourCCs.
    pub const fn restrict_fourcc(mut self, aac: bool, avc: bool) -> Self {
        self.aac_fourcc &= aac;
        self.avc_fourcc &= avc;
        self
    }

    pub fn mp3_fourcc(self) -> bool {
        self.mp3_fourcc
    }

    pub fn supports_audio(self, codec: AudioCodecCommon) -> bool {
        match codec {
            AudioCodecCommon::OPUS => self.enhanced,
            AudioCodecCommon::AC3 => self.ac3,
            // SoundFormat 14 is selected from a validated MP3 frame at 8 kHz.
            AudioCodecCommon::MP38KHZ => false,
            _ => TryInto::<SoundFormat>::try_into(codec).is_ok(),
        }
    }

    pub(super) fn check_audio(self, codec: AudioCodecCommon) -> FlvAdapterResult<()> {
        if self.supports_audio(codec) {
            Ok(())
        } else {
            Err(FlvAdapterError::UnsupportedAudioCodec(codec))
        }
    }
}

/// One output stream has a single active video sequence header. A failed
/// reconfiguration preserves the last committed plan but fences subsequent
/// samples until the publisher identifies their configuration again.
#[derive(Debug, Default, Clone)]
pub struct FlvMuxState {
    video: Option<(VideoCodecCommon, Option<u8>)>,
    awaiting_config: bool,
    inband_audio: Option<AudioConfig>,
}

#[derive(Clone, Copy)]
enum OutputClock {
    Flv,
    Rtmp,
}

impl OutputClock {
    fn wire_ms(self, dts_ns: u64) -> FlvAdapterResult<u32> {
        let ms = dts_ns / 1_000_000;
        match self {
            Self::Flv => i32::try_from(ms)
                .map(|ms| ms as u32)
                .map_err(|source| FlvAdapterError::TimestampOutOfRange { dts_ns, source }),
            // RTMP §4 specifies unsigned 32-bit milliseconds with rollover.
            Self::Rtmp => Ok(ms as u32),
        }
    }
}

impl FlvMuxState {
    /// A valid configuration for a self-describing codec updates the track
    /// without creating a tag, a timestamp or a delivery receipt.
    pub fn mux(
        &mut self,
        frame: &MediaFrame,
        options: FlvMuxOptions,
    ) -> FlvAdapterResult<Option<FLVTag>> {
        self.mux_with_clock(frame, options, OutputClock::Flv)
    }

    /// Package the body for an RTMP message. Its header uses a wrapping
    /// millisecond clock even when the same body also appears in FLV files.
    pub fn mux_rtmp(
        &mut self,
        frame: &MediaFrame,
        options: FlvMuxOptions,
    ) -> FlvAdapterResult<Option<FLVTag>> {
        self.mux_with_clock(frame, options, OutputClock::Rtmp)
    }

    fn mux_with_clock(
        &mut self,
        frame: &MediaFrame,
        options: FlvMuxOptions,
        clock: OutputClock,
    ) -> FlvAdapterResult<Option<FLVTag>> {
        let width = match frame {
            MediaFrame::AudioConfig {
                config,
                audio_format,
                ..
            } => {
                let codec = AudioCodecCommon::from(config.as_ref());
                options.check_audio(codec)?;
                if config.audio_format()? != *audio_format {
                    return Err(FlvAdapterError::AudioConfigMismatch(codec));
                }
                if matches!(config.as_ref(), AudioConfig::Mp3(_) | AudioConfig::Ac3(_)) {
                    self.inband_audio = Some(config.as_ref().clone());
                    return Ok(None);
                }
                let (tag, _) = encode_frame(frame, 4, options, None, clock)?;
                self.inband_audio = None;
                return Ok(Some(tag));
            }
            MediaFrame::Audio { frame_info, .. }
                if matches!(
                    frame_info.codec_id,
                    AudioCodecCommon::MP3 | AudioCodecCommon::AC3
                ) =>
            {
                options.check_audio(frame_info.codec_id)?;
                let Some(config) = &self.inband_audio else {
                    return Err(FlvAdapterError::AudioConfigMismatch(frame_info.codec_id));
                };
                return encode_frame(frame, 4, options, Some(config), clock)
                    .map(|(tag, _)| Some(tag));
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.awaiting_config = true;
                let (tag, width) = encode_frame(frame, 4, options, None, clock)?;
                self.video = Some((config.as_ref().into(), width));
                self.awaiting_config = false;
                return Ok(Some(tag));
            }
            MediaFrame::Video { frame_info, .. } => {
                let codec = frame_info.codec_id;
                if self.awaiting_config || self.video.is_some_and(|(active, _)| active != codec) {
                    return Err(FlvAdapterError::VideoConfigRequired {
                        codec,
                        configured: self.video.map(|(active, _)| active),
                        track_id: None,
                    });
                }
                match codec {
                    VideoCodecCommon::AVC | VideoCodecCommon::HEVC => self
                        .video
                        .and_then(|(_, width)| width)
                        .ok_or(FlvAdapterError::MissingNaluLength(codec))?,
                    _ => 4,
                }
            }
            _ => 4,
        };
        encode_frame(frame, width, options, None, clock).map(|(tag, _)| Some(tag))
    }
}

pub fn media_frame_to_flv_tag(
    frame: &MediaFrame,
    nalu_size_length: u8,
) -> FlvAdapterResult<FLVTag> {
    media_frame_to_flv_tag_with_options(frame, nalu_size_length, FlvMuxOptions::enhanced(true))
}

pub fn media_frame_to_flv_tag_with_options(
    frame: &MediaFrame,
    nalu_size_length: u8,
    options: FlvMuxOptions,
) -> FlvAdapterResult<FLVTag> {
    encode_frame(frame, nalu_size_length, options, None, OutputClock::Flv).map(|(tag, _)| tag)
}

// The new width is returned by the exact record serialized into the tag.
fn encode_frame(
    frame: &MediaFrame,
    nalu_size_length: u8,
    options: FlvMuxOptions,
    active_audio: Option<&AudioConfig>,
    clock: OutputClock,
) -> FlvAdapterResult<(FLVTag, Option<u8>)> {
    if !matches!(nalu_size_length, 1 | 2 | 4) {
        return Err(FlvAdapterError::InvalidNaluWidth(nalu_size_length));
    }
    let dts_ns = frame.get_decode_timestamp_ns();
    let timestamp = clock.wire_ms(dts_ns)?;
    let fraction = (dts_ns % 1_000_000) as u32;
    let mod_ex = (options.emit_mod_ex && fraction > 0).then_some(fraction);

    let mut declared_width = None;
    let body = match frame {
        MediaFrame::Audio {
            frame_info,
            payload,
        } => {
            let codec = frame_info.codec_id;
            let header = audio_header(frame_info, mod_ex, options)?;
            if matches!(codec, AudioCodecCommon::MP3 | AudioCodecCommon::AC3) {
                let actual = AudioConfig::from_inband_frame(codec, payload.clone()).ctx(
                    FlvAdapterError::DecodeAudioConfig,
                    |err| {
                        frame!(
                            "flv.validate_audio_sample",
                            dts_ns,
                            codec = codec.get_codec_name(),
                            bytes = payload.len()
                        )
                        .with_reason(err.diagnostic())
                    },
                )?;
                if frame_info.frame_type != FrameType::CodedFrames
                    || actual.audio_format()? != frame_info.format
                    || active_audio.is_some_and(|active| !active.same_stream_config(&actual))
                {
                    return Err(FlvAdapterError::AudioConfigMismatch(codec));
                }
            }
            FLVTagBody::Audio {
                header,
                body: payload.clone(),
            }
        }
        MediaFrame::AudioConfig {
            audio_format,
            config,
            ..
        } => {
            let frame_info = AudioFrameInfo::new(
                config.as_ref().into(),
                FrameType::SequenceStart,
                audio_format.sample_rate,
                audio_format.sample_format,
                audio_format.channels,
                dts_ns,
            );
            FLVTagBody::Audio {
                header: audio_header(&frame_info, mod_ex, options)?,
                body: match config.as_ref() {
                    AudioConfig::AAC(asc) if asc.audio_object_type.is_aac_core() => {
                        asc.to_bytes()?
                    }
                    AudioConfig::AAC(_) | AudioConfig::Mp3(_) | AudioConfig::Ac3(_) => {
                        return Err(FlvAdapterError::UnsupportedAudioConfig(frame_info.codec_id));
                    }
                    AudioConfig::Opus(opus) => opus.to_opus_head()?.encode_to_bytes()?,
                },
            }
        }
        MediaFrame::Video {
            frame_info,
            payload,
        } => {
            if payload.codec_id() != frame_info.codec_id {
                return Err(FlvAdapterError::VideoCodecMismatch {
                    declared: frame_info.codec_id,
                    actual: payload.codec_id(),
                });
            }
            let header = video_header(frame_info, mod_ex, options)?;
            let bytes = payload.bytes_cnt(nalu_size_length as usize);
            if bytes > MAX_TAG_DATA_BYTES {
                return Err(FlvAdapterError::TagTooLarge {
                    tag_type: FLVTagType::Video,
                    bytes,
                });
            }
            let encoded = payload.encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                len_bytes: nalu_size_length,
            });
            // Only the length-prefix preflight can reject a NAL without
            // invalidating the active plan. Nested codec errors stay fatal.
            let operation = match &encoded {
                Err(CodecCommonError::Wire(WireCodecError::LengthOverflow { .. })) => {
                    FlvAdapterError::NaluTooLarge
                }
                _ => FlvAdapterError::EncodeVideo,
            };
            let body = encoded.ctx(operation, |err| {
                frame!(
                    "flv.encode_video",
                    dts_ns,
                    len_bytes = nalu_size_length,
                    codec = frame_info.codec_id.get_codec_name()
                )
                .with_reason(err.diagnostic())
            })?;
            FLVTagBody::Video { header, body }
        }
        MediaFrame::VideoConfig { config, .. } => {
            let (body, width) = video_config(config, dts_ns, mod_ex, options).ctx(
                FlvAdapterError::EncodeVideoConfig,
                |error| {
                    frame!(
                        "flv.encode_video_config",
                        dts_ns,
                        codec = VideoCodecCommon::from(config.as_ref()).get_codec_name()
                    )
                    .with_reason(error.diagnostic())
                },
            )?;
            declared_width = width;
            body
        }
        MediaFrame::Metadata { metadata, .. } => FLVTagBody::Script {
            value: metadata::encode_script(metadata, options)?,
        },
    };
    Ok((build_tag(timestamp, body)?, declared_width))
}

fn audio_header(
    info: &AudioFrameInfo,
    mod_ex: Option<u32>,
    options: FlvMuxOptions,
) -> FlvAdapterResult<AudioTagHeader> {
    options.check_audio(info.codec_id)?;
    // Legacy AAC/AVC headers cannot carry the negotiated ModEx fraction.
    if info.codec_id == AudioCodecCommon::AAC && options.aac_fourcc && mod_ex.is_some() {
        return Ok(AudioTagHeader::Enhanced(ExAudioTagHeader::single_track(
            info.frame_type.try_into()?,
            AudioFourCC::AAC,
            mod_ex,
        )));
    }
    match metadata::audio_id(
        info.codec_id,
        Some(info.format.sample_rate.as_hz()),
        options.mp3_fourcc,
    )? {
        AudioCodecId::Legacy(sound_format) => {
            let mut header = LegacyAudioTagHeader::try_from(info)?;
            header.sound_format = sound_format;
            Ok(AudioTagHeader::Legacy(header))
        }
        AudioCodecId::FourCC(codec) => Ok(AudioTagHeader::Enhanced(
            ExAudioTagHeader::single_track(info.frame_type.try_into()?, codec, mod_ex),
        )),
    }
}

fn video_header(
    info: &VideoFrameInfo,
    mod_ex: Option<u32>,
    options: FlvMuxOptions,
) -> FlvAdapterResult<VideoTagHeader> {
    // Both values are u64 nanoseconds divided by 1_000_000, so even
    // the largest possible signed difference fits in i64 milliseconds.
    let cts_ms = info.timestamp.pts_ms() as i64 - info.timestamp.dts_ms() as i64;
    if !(-8_388_608..=8_388_607).contains(&cts_ms) {
        return Err(FlvAdapterError::CompositionTimeOutOfRange { cts_ms });
    }
    let cts_ms = cts_ms as i32;
    if info.codec_id == VideoCodecCommon::AVC && (mod_ex.is_none() || !options.avc_fourcc) {
        return Ok(VideoTagHeader::Legacy(LegacyVideoTagHeader {
            codec_id: CodecID::AVC,
            frame_type: info.frame_type.into(),
            video_command: None,
            avc_packet_type: Some(match info.frame_type {
                FrameType::SequenceStart => AVCPacketType::SequenceHeader,
                FrameType::SequenceEnd => AVCPacketType::EndOfSequence,
                FrameType::KeyFrame | FrameType::CodedFrames => AVCPacketType::NALU,
            }),
            composition_time: Some(cts_ms),
        }));
    }
    let fourcc = info.codec_id.try_into()?;
    let (packet_type, composition_time) = match info.frame_type {
        FrameType::SequenceStart => (VideoPacketType::SequenceStart, None),
        FrameType::SequenceEnd => (VideoPacketType::SequenceEnd, None),
        FrameType::CodedFrames | FrameType::KeyFrame => match fourcc {
            VideoFourCC::AVC | VideoFourCC::HEVC if cts_ms == 0 => {
                (VideoPacketType::CodedFramesX, None)
            }
            VideoFourCC::AVC | VideoFourCC::HEVC => (VideoPacketType::CodedFrames, Some(cts_ms)),
            VideoFourCC::VP8 | VideoFourCC::VP9 | VideoFourCC::AV1 => {
                (VideoPacketType::CodedFrames, None)
            }
        },
    };
    Ok(VideoTagHeader::Enhanced(ExVideoTagHeader::single_track(
        info.frame_type.into(),
        packet_type,
        fourcc,
        composition_time,
        mod_ex,
    )))
}

fn video_config(
    config: &VideoConfig,
    dts_ns: u64,
    mod_ex: Option<u32>,
    options: FlvMuxOptions,
) -> FlvAdapterResult<(FLVTagBody, Option<u8>)> {
    config.validate_parameter_sets()?;
    let frame_info = VideoFrameInfo::new(
        config.into(),
        FrameType::SequenceStart,
        MediaFrameTimestamp::with_timestamp_nano(dts_ns),
    );
    let header = video_header(&frame_info, mod_ex, options)?;
    let missing = || FlvAdapterError::MissingDecoderRecord(frame_info.codec_id);
    let (body, width) = match config {
        VideoConfig::H264(cfg) => {
            let record = cfg
                .avc_decoder_configuration_record
                .as_ref()
                .ok_or_else(missing)?;
            (
                record.encode_to_bytes()?,
                Some(record.length_size_minus_one + 1),
            )
        }
        VideoConfig::Hevc(cfg) => {
            let record = cfg.to_or_get_hvcc()?.ok_or_else(missing)?;
            (
                record.encode_to_bytes()?,
                Some(record.length_size.byte_len()),
            )
        }
        VideoConfig::Av1(cfg) => (cfg.av1c.encode_to_bytes()?, None),
        VideoConfig::Vp8(cfg) => (cfg.vpcc.into_full_box().encode_to_bytes()?, None),
        VideoConfig::Vp9(cfg) => (cfg.vpcc.into_full_box().encode_to_bytes()?, None),
    };
    Ok((FLVTagBody::Video { header, body }, width))
}

fn build_tag(timestamp: u32, body: FLVTagBody) -> FlvAdapterResult<FLVTag> {
    let (tag_type, size) = match &body {
        FLVTagBody::Audio { header, body } => {
            let len = match header {
                AudioTagHeader::Legacy(h) => h.encoded_len(),
                AudioTagHeader::Enhanced(h) => h.encoded_len()?,
            };
            (FLVTagType::Audio, len + body.len())
        }
        FLVTagBody::Video { header, body } => {
            let len = match header {
                VideoTagHeader::Legacy(h) => h.encoded_len(),
                VideoTagHeader::Enhanced(h) => h.encoded_len()?,
            };
            (FLVTagType::Video, len + body.len())
        }
        FLVTagBody::Script { value } => (
            FLVTagType::Script,
            value
                .iter()
                .map(amf_formats::amf0::Value::encoded_len)
                .sum(),
        ),
    };
    if size > MAX_TAG_DATA_BYTES {
        return Err(FlvAdapterError::TagTooLarge {
            tag_type,
            bytes: size,
        });
    }
    let data_size = size as u32;
    Ok(FLVTag {
        tag_header: FLVTagHeader {
            tag_type,
            data_size,
            timestamp,
            filter_enabled: false,
        },
        body_with_filter: FLVTagBodyWithFilter { filter: None, body },
    })
}
