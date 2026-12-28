//! Protocol-neutral encoded media. Shared payloads can be cloned without copying their bytes.

pub mod delivery;
pub mod sample;

use std::time::Instant;

use bytes::Bytes;
use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};

/// The timing facts an asynchronous frame receipt can keep without retaining
/// its payload. Sequence markers and configuration changes are not samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodedVideoTiming {
    pub dts_ns: u64,
    pub keyframe: bool,
}

#[derive(Debug, Clone)]
pub enum MediaFrame {
    VideoConfig {
        timestamp_nano: u64,
        config: Box<VideoConfig>,
        layer_id: Option<String>,
    },
    Video {
        frame_info: VideoFrameInfo,
        payload: VideoFrameUnit,
    },
    AudioConfig {
        timestamp_nano: u64,
        audio_format: AudioFormat,
        config: Box<AudioConfig>,
    },
    Audio {
        frame_info: AudioFrameInfo,
        payload: Bytes,
    },
    Metadata {
        timestamp_nano: u64,
        metadata: Box<StreamMetadata>,
    },
}

impl AsRef<MediaFrame> for MediaFrame {
    fn as_ref(&self) -> &MediaFrame {
        self
    }
}

fn sps_heap(sps: &codec_h264::sps::Sps) -> usize {
    let offsets = sps.pic_order_cnt_type_1.as_ref().map_or(0, |order| {
        size_of_val(order.offset_for_ref_frame.as_slice())
    });
    offsets
        + sps.vui_parameters.as_ref().map_or(0, |vui| {
            [
                vui.nal_hrd_parameters.as_ref(),
                vui.vcl_hrd_parameters.as_ref(),
            ]
            .into_iter()
            .flatten()
            .map(|hrd| size_of_val(hrd.sched_sels.as_slice()))
            .sum::<usize>()
        })
}

fn pps_heap(pps: &codec_h264::pps::Pps) -> usize {
    use codec_h264::pps::SliceGroupMapTypeRelated::*;
    pps.num_slice_groups_minus1_positive
        .as_ref()
        .map_or(0, |groups| match &groups.slice_group_map_type_related {
            Type0(map) => size_of_val(map.run_length_minus1.as_slice()),
            Type2(map) => size_of_val(map.items.as_slice()),
            Type1 | Type345(_) => 0,
            Type6(map) => size_of_val(map.slice_group_id.as_slice()),
        })
}

impl MediaFrame {
    /// Derive the effective format from the checked codec configuration. Container
    /// placeholders must never override the sample rate or speaker layout.
    pub fn audio_config(
        timestamp_nano: u64,
        config: AudioConfig,
    ) -> codec_common::errors::CodecCommonResult<Self> {
        Ok(Self::AudioConfig {
            timestamp_nano,
            audio_format: config.audio_format()?,
            config: Box::new(config),
        })
    }

    /// Logical memory retained by one consumer. Count shared payloads once per
    /// holder, including the descriptor storage of fragmented access units.
    pub fn retained_bytes(&self) -> usize {
        let heap = match self {
            Self::VideoConfig { config, .. } => {
                size_of::<VideoConfig>()
                    + match config.as_ref() {
                        VideoConfig::H264(c) => {
                            size_of_val(c.as_ref())
                                + c.sps.as_ref().map_or(0, sps_heap)
                                + c.pps.as_ref().map_or(0, pps_heap)
                                + c.avc_decoder_configuration_record.as_ref().map_or(0, |r| {
                                    size_of_val(r.sequence_parameter_sets.as_slice())
                                        + r.sequence_parameter_sets
                                            .iter()
                                            .map(|s| sps_heap(&s.parameter_set))
                                            .sum::<usize>()
                                        + size_of_val(r.picture_parameter_sets.as_slice())
                                        + r.picture_parameter_sets
                                            .iter()
                                            .map(|p| pps_heap(&p.parameter_set))
                                            .sum::<usize>()
                                        + r.sps_ext_related
                                            .as_ref()
                                            .map_or(0, |ext| size_of_val(ext.extensions()))
                                })
                        }
                        VideoConfig::Hevc(c) => {
                            size_of_val(c.as_ref())
                                + c.vps
                                    .as_ref()
                                    .map_or(0, |v| size_of_val(v.profile_tier_level.sub_layers()))
                                + c.sps
                                    .as_ref()
                                    .map_or(0, |s| size_of_val(s.profile_tier_level.sub_layers()))
                                + c.hvcc.as_ref().map_or(0, |h| {
                                    h.arrays
                                        .iter()
                                        .map(|a| {
                                            size_of_val(a)
                                                + a.nalus
                                                    .iter()
                                                    .map(|b| size_of_val(b) + b.len())
                                                    .sum::<usize>()
                                        })
                                        .sum()
                                })
                        }
                        VideoConfig::Av1(c) => size_of_val(c.as_ref()) + c.av1c.config_obus.len(),
                        VideoConfig::Vvc(c) => size_of_val(c.as_ref()) + c.retained_heap_bytes(),
                        VideoConfig::Av2(c) => size_of_val(c.as_ref()) + c.retained_heap_bytes(),
                        VideoConfig::Vp8(_) | VideoConfig::Vp9(_) => 0,
                    }
            }
            Self::AudioConfig { config, .. } => {
                size_of::<AudioConfig>()
                    + match config.as_ref() {
                        AudioConfig::AAC(c) => size_of_val(c.as_ref()) + c.retained_heap_bytes(),
                        AudioConfig::Mp3(_)
                        | AudioConfig::Ac3(_)
                        | AudioConfig::G711(_)
                        | AudioConfig::G722(_) => 0,
                        AudioConfig::Opus(c) => c.channel_mapping.as_ref().map_or(0, |mapping| {
                            use codec_opus::head::OpusChannelMapping::*;
                            match mapping {
                                Family0 => 0,
                                Family1Vorbis { mapping, .. }
                                | Family2Ambisonics { mapping, .. }
                                | Family255Discrete { mapping, .. } => {
                                    size_of_val(mapping.as_slice())
                                }
                                Family3ProjectionAmbisonics {
                                    demixing_matrix_q15,
                                    ..
                                } => size_of_val(demixing_matrix_q15.as_slice()),
                                Unknown { raw_mapping, .. } => raw_mapping.len(),
                            }
                        }),
                    }
            }
            Self::Metadata { metadata, .. } => {
                size_of_val(metadata.as_ref())
                    + metadata.timed_event.as_ref().map_or(0, |e| {
                        e.scheme_id_uri.len() + e.value.len() + e.message_data.len()
                    })
                    + metadata.subtitle.as_ref().map_or(0, |s| {
                        s.cue_id.as_ref().map_or(0, String::len)
                            + s.settings.as_ref().map_or(0, String::len)
                            + s.language.as_ref().map_or(0, String::len)
                            + s.payload.len()
                    })
            }
            Self::Audio { payload, .. } => payload.len(),
            Self::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } => size_of_val(unit.as_ref()) + unit.retained_heap_bytes(),
            Self::Video {
                payload: VideoFrameUnit::Av2 { unit },
                ..
            } => size_of_val(unit.as_ref()) + unit.retained_heap_bytes(),
            Self::Video { payload, .. } => {
                payload.bytes_cnt(0)
                    + match payload {
                        VideoFrameUnit::H264 { nal_units } => size_of_val(nal_units.as_slice()),
                        VideoFrameUnit::Hevc { nal_units } => size_of_val(nal_units.as_slice()),
                        _ => 0,
                    }
            }
        };
        size_of::<Self>()
            .saturating_add(self.video_layer().map_or(0, str::len))
            .saturating_add(heap)
    }

    #[inline]
    pub fn is_video(&self) -> bool {
        matches!(self, Self::Video { .. } | Self::VideoConfig { .. })
    }

    #[inline]
    pub fn get_codec_name(&self) -> &'static str {
        match self {
            Self::Video { frame_info, .. } => frame_info.codec_id.get_codec_name(),
            Self::Audio { frame_info, .. } => frame_info.codec_id.get_codec_name(),
            Self::VideoConfig { config, .. } => {
                VideoCodecCommon::from(config.as_ref()).get_codec_name()
            }
            Self::AudioConfig { config, .. } => {
                AudioCodecCommon::from(config.as_ref()).get_codec_name()
            }
            Self::Metadata { .. } => "metadata",
        }
    }

    #[inline]
    pub fn is_audio(&self) -> bool {
        matches!(self, Self::Audio { .. } | Self::AudioConfig { .. })
    }

    #[inline]
    pub fn is_metadata(&self) -> bool {
        matches!(self, MediaFrame::Metadata { .. })
    }

    #[inline]
    pub fn is_timed_metadata(&self) -> bool {
        matches!(
            self,
            MediaFrame::Metadata { metadata, .. }
                if metadata.timed_event.is_some() || metadata.subtitle.is_some()
        )
    }

    pub fn get_presentation_timestamp_ns(&self) -> u64 {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => timestamp.pts(),
        }
    }

    pub fn get_presentation_timestamp_ms(&self) -> u64 {
        self.get_presentation_timestamp_ns() / 1_000_000
    }

    pub fn get_decode_timestamp_ns(&self) -> u64 {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => timestamp.dts(),
        }
    }

    pub fn get_decode_timestamp_ms(&self) -> u64 {
        self.get_decode_timestamp_ns() / 1_000_000
    }

    pub fn set_presentation_timestamp_ns(&mut self, pts_nano: u64) {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano = pts_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => {
                timestamp.set_pts(pts_nano);
            }
        }
    }

    /// Try to set the presentation timestamp from milliseconds, returning `None` on `u64` overflow.
    pub fn try_set_presentation_timestamp_ms(&mut self, pts_ms: u64) -> Option<()> {
        let ts = pts_ms.checked_mul(1_000_000)?;
        self.set_presentation_timestamp_ns(ts);
        Some(())
    }

    pub fn set_presentation_timestamp_ms(&mut self, pts_ms: u64) {
        self.set_presentation_timestamp_ns(pts_ms.saturating_mul(1_000_000));
    }

    pub fn set_decode_timestamp_ns(&mut self, dts_nano: u64) {
        match self {
            Self::Audio {
                frame_info: AudioFrameInfo { timestamp_nano, .. },
                ..
            }
            | Self::AudioConfig { timestamp_nano, .. }
            | Self::VideoConfig { timestamp_nano, .. }
            | Self::Metadata { timestamp_nano, .. } => *timestamp_nano = dts_nano,
            Self::Video {
                frame_info: VideoFrameInfo { timestamp, .. },
                ..
            } => {
                timestamp.set_dts(dts_nano);
            }
        }
    }

    /// Try to set the decode timestamp from milliseconds, returning `None` on `u64` overflow.
    pub fn try_set_decode_timestamp_ms(&mut self, dts_ms: u64) -> Option<()> {
        let ts = dts_ms.checked_mul(1_000_000)?;
        self.set_decode_timestamp_ns(ts);
        Some(())
    }

    pub fn set_decode_timestamp_ms(&mut self, dts_ms: u64) {
        self.set_decode_timestamp_ns(dts_ms.saturating_mul(1_000_000));
    }

    #[inline]
    pub fn is_sequence_header(&self) -> bool {
        matches!(
            self,
            MediaFrame::AudioConfig { .. } | MediaFrame::VideoConfig { .. }
        )
    }

    pub fn coded_video_timing(&self) -> Option<CodedVideoTiming> {
        let Self::Video { frame_info, .. } = self else {
            return None;
        };
        match frame_info.frame_type {
            FrameType::KeyFrame | FrameType::CodedFrames => Some(CodedVideoTiming {
                dts_ns: frame_info.timestamp.dts(),
                keyframe: self.is_video_key_frame(),
            }),
            FrameType::SequenceStart | FrameType::SequenceEnd => None,
        }
    }

    #[inline]
    pub fn is_video_key_frame(&self) -> bool {
        let Self::Video {
            frame_info,
            payload,
        } = self
        else {
            return false;
        };
        if frame_info.frame_type != FrameType::KeyFrame {
            return false;
        }
        // A sync flag cannot turn a dependent picture into a replay boundary.
        match (frame_info.codec_id, payload) {
            (VideoCodecCommon::VVC | VideoCodecCommon::AV2, _)
            | (_, VideoFrameUnit::Vvc { .. } | VideoFrameUnit::Av2 { .. }) => {
                payload.codec_id() == frame_info.codec_id && payload.is_random_access()
            }
            _ => true,
        }
    }

    pub fn video_codec_id(&self) -> Option<VideoCodecCommon> {
        match self {
            Self::Video {
                frame_info,
                payload: _,
            } => Some(frame_info.codec_id),
            _ => None,
        }
    }

    pub fn audio_codec_id(&self) -> Option<AudioCodecCommon> {
        match self {
            Self::Audio {
                frame_info,
                payload: _,
            } => Some(frame_info.codec_id),
            _ => None,
        }
    }

    #[inline]
    pub fn ingested_at(&self) -> Option<Instant> {
        match self {
            Self::Video { frame_info, .. } => Some(frame_info.ingested_at),
            Self::Audio { frame_info, .. } => Some(frame_info.ingested_at),
            _ => None,
        }
    }

    #[inline]
    pub fn set_ingested_at(&mut self, ts: Instant) {
        match self {
            Self::Video { frame_info, .. } => frame_info.ingested_at = ts,
            Self::Audio { frame_info, .. } => frame_info.ingested_at = ts,
            _ => {}
        }
    }

    #[inline]
    pub fn payload_bytes_len(&self) -> usize {
        match self {
            Self::Video { payload, .. } => payload.bytes_cnt(4),
            Self::Audio { payload, .. } => payload.len(),
            _ => 0,
        }
    }

    #[inline]
    pub fn video_layer(&self) -> Option<&str> {
        match self {
            Self::Video { frame_info, .. } => frame_info.layer_id.as_deref(),
            Self::VideoConfig { layer_id, .. } => layer_id.as_deref(),
            _ => None,
        }
    }

    #[inline]
    pub fn with_video_layer(mut self, layer: Option<String>) -> Self {
        match &mut self {
            Self::Video { frame_info, .. } => frame_info.layer_id = layer,
            Self::VideoConfig { layer_id, .. } => *layer_id = layer,
            _ => {}
        }
        self
    }
}

/// Subtitle wire encoding carried inside [`TimedSubtitleSample`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    WebVtt,
    TtmlImsc1,
}

/// Single timed subtitle cue or empty gap sample aligned to presentation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedSubtitleSample {
    pub format: SubtitleFormat,
    pub duration_ns: u64,
    pub cue_id: Option<String>,
    pub settings: Option<String>,
    pub language: Option<String>,
    pub payload: Bytes,
}

/// Timed in-band or manifest event (e.g. SCTE-35 `urn:scte:scte35:2013:bin` / `emsg`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedStreamEvent {
    pub scheme_id_uri: String,
    pub value: String,
    pub id: u32,
    pub duration_ns: Option<u64>,
    pub message_data: Bytes,
}

/// RFC 4733 DTMF telephone-event metadata carried on [`StreamMetadata`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfEventInfo {
    pub event: u8,
    pub volume_dbm0: u8,
    pub duration_ticks: u32,
    pub clock_rate: u32,
    pub end: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamMetadata {
    pub video_codec: Option<VideoCodecCommon>,
    pub audio_codec: Option<AudioCodecCommon>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub video_data_rate: Option<f64>,
    pub audio_data_rate: Option<f64>,
    pub audio_sample_rate: Option<u32>,
    pub audio_sample_size: Option<u8>,
    pub audio_channels: Option<u8>,
    pub duration: Option<f64>,
    pub timed_event: Option<TimedStreamEvent>,
    pub subtitle: Option<TimedSubtitleSample>,
    pub dtmf: Option<DtmfEventInfo>,
}

#[cfg(test)]
mod retained_tests {
    use super::*;
    use codec_common::audio::OpusConfig;
    use codec_opus::head::OpusChannelMapping;

    fn retained_aac(raw: &[u8]) -> usize {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        let cfg = AudioConfig::AAC(Box::new(AudioSpecificConfig::parse(raw).unwrap()));
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: cfg.audio_format().unwrap(),
            config: Box::new(cfg),
        }
        .retained_bytes()
    }

    #[test]
    fn aac_eld_charges_one_header_and_one_spatial_record_in_addition_to_the_asc() {
        use codec_aac::mpeg4_configuration::{
            eld_specific_config::EldExtData, sbr_header::SbrHeader,
        };
        let eld = [
            0xf8, 0xec, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0x6f, 0x2e, 0x10, 0, 0,
        ];
        let lc = [0x11, 0x90];
        assert_eq!(
            retained_aac(&eld) - retained_aac(&lc),
            size_of::<SbrHeader>() + size_of::<EldExtData>()
        );
    }

    #[test]
    fn assembled_video_charges_saved_parameters_and_checks_replay_boundaries() {
        use codec_common::{MediaFrameTimestamp, video::reader::parse_to_nal_units};
        use codec_vvc::{VvcAccessUnitAssembler, VvcAnnexB};
        use wire_codec::WireDecode;

        let sample = |payload: VideoFrameUnit| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                payload.codec_id(),
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload,
        };
        let check = |payload: VideoFrameUnit, config: VideoConfig, charge: usize| {
            let bytes = payload.bytes_cnt(0);
            let mut frame = sample(payload);
            assert!(frame.is_video_key_frame());
            assert!(frame.retained_bytes() > size_of::<MediaFrame>() + bytes);
            let MediaFrame::Video { frame_info, .. } = &mut frame else {
                unreachable!()
            };
            frame_info.codec_id = VideoCodecCommon::AVC;
            assert!(!frame.is_video_key_frame());
            let init = MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config),
                layer_id: None,
            };
            assert!(charge > 0);
            assert_eq!(
                init.retained_bytes(),
                size_of::<MediaFrame>() + size_of::<VideoConfig>() + charge
            );
        };

        let data = include_bytes!("../../analyzer/inputs/tests/svt-av2.ivf");
        let av2 = parse_to_nal_units(&data[44..286], VideoCodecCommon::AV2, None).unwrap();
        let VideoFrameUnit::Av2 { unit } = &av2 else {
            unreachable!()
        };
        let cfg = unit.config().unwrap().clone();
        let charge = size_of_val(&cfg) + cfg.retained_heap_bytes();
        check(av2, cfg.into(), charge);

        let raw = Bytes::from_static(include_bytes!("../../analyzer/inputs/tests/vtm.vvc"));
        let stream = VvcAnnexB::decode_exact(raw).unwrap();
        let mut assembler = VvcAccessUnitAssembler::default();
        let mut pictures = stream
            .units()
            .iter()
            .filter_map(|u| assembler.push(u.nal.clone(), ()).unwrap());
        let first = pictures.next().unwrap();
        let cfg = first.config().clone();
        let charge = size_of_val(&cfg) + cfg.retained_heap_bytes();
        check(
            VideoFrameUnit::Vvc {
                unit: Box::new(first),
            },
            cfg.into(),
            charge,
        );
        let trail = sample(VideoFrameUnit::Vvc {
            unit: Box::new(pictures.next().unwrap()),
        });
        assert!(!trail.is_video_key_frame());
        assert!(!trail.coded_video_timing().unwrap().keyframe);
    }

    #[test]
    fn aac_structured_audio_charges_symbol_names_in_addition_to_the_asc() {
        let retained = |len: u8| {
            // AOT 15, one symbol table, one name consisting of repeated ASCII 'A'.
            let mut raw = vec![0x7a, 0x15, 0, 1, (len << 4) | 4];
            raw.extend(std::iter::repeat_n(0x14, usize::from(len - 1)));
            raw.push(0x10);
            retained_aac(&raw)
        };
        assert_eq!(retained(15) - retained(1), 14);
    }

    #[test]
    fn reserved_opus_mapping_is_charged_by_payload_length() {
        let config = |len| {
            let cfg = AudioConfig::Opus(OpusConfig {
                channel_mapping: Some(OpusChannelMapping::Unknown {
                    family: 42,
                    stream_count: 1.try_into().unwrap(),
                    coupled_count: 0,
                    raw_mapping: vec![0; len],
                }),
                ..Default::default()
            });
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: cfg.audio_format().unwrap(),
                config: Box::new(cfg),
            }
        };
        assert_eq!(
            config(1024).retained_bytes() - config(0).retained_bytes(),
            1024
        );
    }

    #[test]
    fn timestamp_ms_setters_saturate_and_try_setters_report_overflow() {
        let mut frame = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                codec_common::audio::SampleRate::Hz48000,
                codec_common::audio::SampleFormat::S16,
                codec_common::audio::ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::new(),
        };
        assert_eq!(frame.try_set_presentation_timestamp_ms(u64::MAX), None);
        assert_eq!(frame.try_set_decode_timestamp_ms(u64::MAX), None);
        frame.set_presentation_timestamp_ms(u64::MAX);
        assert_eq!(frame.get_presentation_timestamp_ns(), u64::MAX);
        frame.set_decode_timestamp_ms(u64::MAX);
        assert_eq!(frame.get_decode_timestamp_ns(), u64::MAX);
    }
}
