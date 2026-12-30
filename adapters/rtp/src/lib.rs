pub mod engine;
pub mod errors;
mod framed_audio;
pub mod mp2t;
#[cfg(feature = "opus-red")]
pub mod opus_red;
pub mod sdp;

pub use engine::{RtpEgressTrackEngine, RtpIngestOutput, RtpIngestTrackEngine};

use std::borrow::Cow;

use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    errors::{CodecCommonError, CodecCommonResult},
    video::{
        Av1VideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit,
        Vp8VideoConfig, Vp9VideoConfig,
    },
};
use media_core::MediaFrame;
use rtp_formats::packet::{
    packetizer::{
        RtpPacketizerAudioItem, RtpPacketizerItem, RtpPacketizerVideoItem,
        RtpTrivialPacketizerAACItem, RtpTrivialPacketizerAv1Item, RtpTrivialPacketizerH264Item,
        RtpTrivialPacketizerHevcItem, RtpTrivialPacketizerOpusItem, RtpTrivialPacketizerVp8Item,
        RtpTrivialPacketizerVp9Item, RtpTrivialPacketizerVvcItem,
    },
    sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferVideoItem},
};
use rtp_formats::{errors::RtpError, payload_types::RtpVideoCodec};
use wire_codec::{WireDecode, WireEncode};
use yams_diagnostics::ResultExt;

/// Both the publication probe and later samples must agree with the actual payload.
pub fn video_payload_codec(
    declared: VideoCodecCommon,
    payload: &VideoFrameUnit,
) -> Result<RtpVideoCodec, RtpError> {
    let codec = RtpVideoCodec::try_from(declared)?;
    if codec != RtpVideoCodec::try_from(payload.codec_id())? {
        return Err(RtpError::WrongPacketizer {
            expected: codec.as_sdp_name(),
        });
    }
    Ok(codec)
}

pub fn media_frame_to_rtp_packetizer_item(
    frame: MediaFrame,
) -> errors::RtpAdapterResult<Option<RtpPacketizerItem>> {
    match &frame {
        MediaFrame::VideoConfig { config, .. } => config.validate_parameter_sets()?,
        MediaFrame::Video {
            frame_info,
            payload,
        } => {
            video_payload_codec(frame_info.codec_id, payload)?;
        }
        _ => {}
    }
    Ok(match frame {
        MediaFrame::Video {
            frame_info: _,
            payload,
        } => match payload {
            VideoFrameUnit::H264 { nal_units } => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::H264(RtpTrivialPacketizerH264Item { nalus: nal_units }),
            )),
            VideoFrameUnit::Hevc { nal_units } => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::Hevc(RtpTrivialPacketizerHevcItem { nalus: nal_units }),
            )),
            VideoFrameUnit::Vvc { unit } => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::Vvc(RtpTrivialPacketizerVvcItem::AccessUnit(unit)),
            )),
            VideoFrameUnit::Av2 { .. } => {
                return Err(RtpError::UnsupportedVideoCodec(VideoCodecCommon::AV2).into());
            }
            VideoFrameUnit::Av1 { frame } => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::Av1(RtpTrivialPacketizerAv1Item {
                    frames: vec![frame],
                }),
            )),
            VideoFrameUnit::Vp8 { frame } => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::Vp8(RtpTrivialPacketizerVp8Item {
                    frames: vec![frame],
                }),
            )),
            VideoFrameUnit::Vp9 { frame } => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::Vp9(RtpTrivialPacketizerVp9Item {
                    frames: vec![frame],
                }),
            )),
        },
        MediaFrame::Audio {
            frame_info,
            payload,
        } => match frame_info.codec_id {
            AudioCodecCommon::AAC => Some(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::AAC(
                RtpTrivialPacketizerAACItem {
                    access_units: vec![payload],
                },
            ))),
            AudioCodecCommon::OPUS => Some(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Opus(
                RtpTrivialPacketizerOpusItem {
                    frames: vec![payload],
                },
            ))),
            AudioCodecCommon::MP3 => {
                Some(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Mpa(vec![
                    payload,
                ])))
            }
            AudioCodecCommon::AC3 => {
                Some(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Ac3(vec![
                    payload,
                ])))
            }
            AudioCodecCommon::G711MULawLogarithmicPCM => Some(RtpPacketizerItem::Audio(
                RtpPacketizerAudioItem::Pcmu(vec![payload]),
            )),
            AudioCodecCommon::G711ALawLogarithmicPCM => Some(RtpPacketizerItem::Audio(
                RtpPacketizerAudioItem::Pcma(vec![payload]),
            )),
            AudioCodecCommon::G722 => Some(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::G722(
                vec![payload],
            ))),
            _ => None,
        },
        MediaFrame::VideoConfig {
            timestamp_nano: _,
            config,
            ..
        } => match *config {
            VideoConfig::H264(h264_cfg) => {
                let mut nal_units = Vec::new();
                if let Some(record) = h264_cfg.avc_decoder_configuration_record {
                    for set in record.sequence_parameter_sets {
                        nal_units.push(
                            set.parameter_set
                                .try_to_nalu()
                                .diagnose(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                    for set in record.picture_parameter_sets {
                        nal_units.push(
                            set.parameter_set
                                .try_to_nalu()
                                .diagnose(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                } else {
                    if let Some(sps) = h264_cfg.sps {
                        nal_units.push(
                            sps.try_to_nalu()
                                .diagnose(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                    if let Some(pps) = h264_cfg.pps {
                        nal_units.push(
                            pps.try_to_nalu()
                                .diagnose(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                }
                Some(RtpPacketizerItem::Video(RtpPacketizerVideoItem::H264(
                    RtpTrivialPacketizerH264Item { nalus: nal_units },
                )))
            }
            VideoConfig::Hevc(hevc_cfg) => {
                let mut nal_units = Vec::new();
                if let Some(hvcc) = hevc_cfg.to_or_get_hvcc()? {
                    use codec_hevc::nalu::{HevcNalUnit, HevcNaluType};
                    for kind in [
                        HevcNaluType::VpsNut,
                        HevcNaluType::SpsNut,
                        HevcNaluType::PpsNut,
                    ] {
                        for array in hvcc.arrays.iter().filter(|a| a.nal_unit_type == kind) {
                            for raw in &array.nalus {
                                nal_units.push(
                                    HevcNalUnit::decode_exact(raw.clone())
                                        .diagnose(CodecCommonError::HevcCodec)?,
                                );
                            }
                        }
                    }
                }
                (!nal_units.is_empty()).then_some(RtpPacketizerItem::Video(
                    RtpPacketizerVideoItem::Hevc(RtpTrivialPacketizerHevcItem { nalus: nal_units }),
                ))
            }
            VideoConfig::Vvc(config) => Some(RtpPacketizerItem::Video(
                RtpPacketizerVideoItem::Vvc(RtpTrivialPacketizerVvcItem::Config(config)),
            )),
            VideoConfig::Av2(_) => {
                return Err(RtpError::UnsupportedVideoCodec(VideoCodecCommon::AV2).into());
            }
            VideoConfig::Av1(av1_cfg) => {
                let config_obus = if !av1_cfg.av1c.config_obus.is_empty() {
                    Some(av1_cfg.av1c.config_obus)
                } else {
                    av1_cfg
                        .sequence_header
                        .as_ref()
                        .map(codec_av1::obu::Av1Obu::try_from)
                        .transpose()
                        .diagnose(CodecCommonError::Av1Codec)?
                        .map(|o| codec_av1::obu::encode_av1_obus(&[o]))
                };
                config_obus.map(|obus| {
                    RtpPacketizerItem::Video(RtpPacketizerVideoItem::Av1(
                        RtpTrivialPacketizerAv1Item { frames: vec![obus] },
                    ))
                })
            }
            VideoConfig::Vp8(_) | VideoConfig::Vp9(_) => {
                // VP8 & VP9 carry sequence dimensions in-band inside keyframe headers.
                None
            }
        },
        MediaFrame::AudioConfig { .. } | MediaFrame::Metadata { .. } => None,
    })
}

/// Extend timestamps in packet sequence order. A negative delta may be a
/// reordered video frame. It must not introduce an extra 2^32 ticks.
#[derive(Debug, Clone, Copy)]
pub struct RtpMediaClock {
    previous: u32,
    ticks: i128,
    origin_ns: u64,
}

impl RtpMediaClock {
    pub fn new(timestamp: u32, origin_ns: u64) -> Self {
        Self {
            previous: timestamp,
            ticks: 0,
            origin_ns,
        }
    }

    fn extend(&mut self, timestamp: u32) -> Option<i128> {
        let delta = timestamp.wrapping_sub(self.previous) as i32;
        let ticks = self.ticks.checked_add(i128::from(delta))?;
        // Advance even for a leading picture before the media origin.
        self.previous = timestamp;
        self.ticks = ticks;
        Some(ticks)
    }

    fn time_ns(&self, ticks: i128, rate: u64) -> Option<u64> {
        let elapsed = ticks
            .checked_mul(1_000_000_000)?
            .checked_div(i128::from(rate))?;
        u64::try_from(i128::from(self.origin_ns).checked_add(elapsed)?).ok()
    }

    fn presentation_ns(&mut self, timestamp: u32, rate: u64) -> Option<u64> {
        let ticks = self.extend(timestamp)?;
        self.time_ns(ticks, rate)
    }

    pub fn frame(&mut self, value: RtpBufferItem, clock_rate: u64) -> Option<MediaFrame> {
        self.frame_with_channels(value, clock_rate, ChannelLayout::Stereo)
    }

    pub fn frame_with_channels(
        &mut self,
        value: RtpBufferItem,
        clock_rate: u64,
        channels: ChannelLayout,
    ) -> Option<MediaFrame> {
        let pts = self.presentation_ns(value.rtp_timestamp(), clock_rate)?;
        Some(frame_from_rtp(value, pts, clock_rate, channels))
    }
}

#[test]
fn extended_clock_handles_multiple_wraps_and_reordering() {
    let mut clock = RtpMediaClock::new(u32::MAX - 89, 0);
    assert_eq!(clock.presentation_ns(90, 90_000), Some(2_000_000));
    assert_eq!(clock.presentation_ns(0, 90_000), Some(1_000_000));
    assert_eq!(clock.presentation_ns(u32::MAX - 90, 90_000), None);
    for i in 1..=8u64 {
        let position = i << 30;
        assert_eq!(
            clock.presentation_ns(position as u32, 90_000),
            Some((position + 90) * 1_000_000_000 / 90_000)
        );
    }
}

fn frame_from_rtp(
    value: RtpBufferItem,
    pts_nano: u64,
    clock_rate: u64,
    aac_channels: ChannelLayout,
) -> MediaFrame {
    match value {
        RtpBufferItem::Audio(audio) => match audio {
            RtpBufferAudioItem::Inband {
                config,
                format,
                payload,
                ..
            } => MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::from(&config),
                    FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    pts_nano,
                ),
                payload,
            },
            RtpBufferAudioItem::AAC(aac) => MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::CodedFrames,
                    SampleRate::from_hz(clock_rate as u32),
                    SampleFormat::S16,
                    aac_channels,
                    pts_nano,
                ),
                payload: aac.access_unit.body,
            },
            RtpBufferAudioItem::Opus(opus) => MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::from_hz(clock_rate as u32),
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    pts_nano,
                ),
                payload: opus.payload,
            },
            RtpBufferAudioItem::SampleAudio { kind, payload, .. } => {
                use rtp_formats::codec::sample_audio::SampleAudioKind;
                let (codec, sample_rate, channels) = match kind {
                    SampleAudioKind::Pcmu => (
                        AudioCodecCommon::G711MULawLogarithmicPCM,
                        SampleRate::from_hz(clock_rate as u32),
                        aac_channels,
                    ),
                    SampleAudioKind::Pcma => (
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        SampleRate::from_hz(clock_rate as u32),
                        aac_channels,
                    ),
                    SampleAudioKind::G722 => (
                        AudioCodecCommon::G722,
                        SampleRate::Hz16000,
                        ChannelLayout::Mono,
                    ),
                };
                MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        codec,
                        FrameType::CodedFrames,
                        sample_rate,
                        SampleFormat::S16,
                        channels,
                        pts_nano,
                    ),
                    payload,
                }
            }
        },
        RtpBufferItem::Video(video) => match video {
            RtpBufferVideoItem::H264(h264) => {
                let is_keyframe = h264.is_random_access();
                let nal_units = h264.nal_units;
                MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if is_keyframe {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                    ),
                    payload: VideoFrameUnit::H264 { nal_units },
                }
            }
            RtpBufferVideoItem::Hevc(hevc) => {
                let is_irap = hevc.is_irap;
                let nal_units = hevc.nal_units;
                MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::HEVC,
                        if is_irap {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                    ),
                    payload: VideoFrameUnit::Hevc { nal_units },
                }
            }
            RtpBufferVideoItem::Vvc(vvc) => MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VVC,
                    if vvc.unit.can_start_stream() {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                ),
                payload: VideoFrameUnit::Vvc { unit: vvc.unit },
            },
            RtpBufferVideoItem::Av1(av1) => MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    if av1.is_keyframe {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                ),
                payload: VideoFrameUnit::Av1 { frame: av1.frame },
            },
            RtpBufferVideoItem::Vp8(vp8) => MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    if vp8.is_keyframe {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                ),
                payload: VideoFrameUnit::Vp8 { frame: vp8.frame },
            },
            RtpBufferVideoItem::Vp9(vp9) => MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP9,
                    if vp9.is_keyframe {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                ),
                payload: VideoFrameUnit::Vp9 { frame: vp9.frame },
            },
        },
    }
}

/// Return a changed signature and decoder config, leaving the commit to the caller.
/// Missing configuration is expected. A malformed set rejects this access unit,
/// so the driver can continue with other completed units in the same batch.
pub fn extract_inband_video_config(
    item: &RtpBufferItem,
    previous: Option<&[u8]>,
) -> CodecCommonResult<Option<(Vec<u8>, MediaFrame)>> {
    // H.26x access units share immutable snapshots. Compare their signatures
    // before cloning a potentially large decoder record.
    let snapshot = match item {
        RtpBufferItem::Video(RtpBufferVideoItem::H264(h264)) => {
            h264.inband_config().map(Cow::Borrowed)
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Hevc(hevc)) => {
            hevc.inband_config().map(Cow::Borrowed)
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Vvc(vvc)) => {
            vvc.inband_config().map(Cow::Borrowed)
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Av1(av1)) => {
            let Some(seq) = av1.sequence_header.as_ref() else {
                return Ok(None);
            };
            let raw = av1
                .sequence_header_obu
                .as_ref()
                .map(|o| codec_av1::obu::encode_av1_obus(std::slice::from_ref(o)));
            let cfg = Av1VideoConfig::from_sequence_header(seq, raw)?;
            Some(Cow::Owned((
                cfg.av1c.encode_to_vec()?,
                VideoConfig::from(cfg),
            )))
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Vp8(vp8)) => {
            let Some(kf) = vp8.keyframe_header.as_ref() else {
                return Ok(None);
            };
            let cfg = Vp8VideoConfig::from_keyframe_header(kf);
            let sig = vp_signature(cfg.width, cfg.height, &cfg.vpcc)?;
            Some(Cow::Owned((sig, VideoConfig::Vp8(cfg))))
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Vp9(vp9)) => {
            let Some(info) = vp9.intra_info.as_ref() else {
                return Ok(None);
            };
            let cfg = Vp9VideoConfig::from_intra_info(vp9.profile, info)?;
            let sig = vp_signature(cfg.width, cfg.height, &cfg.vpcc)?;
            Some(Cow::Owned((sig, VideoConfig::Vp9(cfg))))
        }
        RtpBufferItem::Audio(_) => None,
    };
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    // An assembler reset breaks the old declaration's lifetime. A trusted
    // SDP restart supplies its own active snapshot, including only the APS
    // re-established by this access unit.
    if previous == Some(snapshot.0.as_slice())
        && !matches!(item, RtpBufferItem::Video(RtpBufferVideoItem::Vvc(vvc)) if vvc.sdp_restart)
    {
        return Ok(None);
    }
    let (sig, config) = snapshot.into_owned();
    Ok(Some((
        sig,
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(config),
            layer_id: None,
        },
    )))
}

fn vp_signature(
    width: Option<u32>,
    height: Option<u32>,
    vpcc: &codec_vp8::vpcc::VpCodecConfigurationRecord,
) -> CodecCommonResult<Vec<u8>> {
    let mut sig = Vec::with_capacity(16);
    sig.extend_from_slice(&width.unwrap_or(0).to_be_bytes());
    sig.extend_from_slice(&height.unwrap_or(0).to_be_bytes());
    sig.extend_from_slice(&vpcc.encode_to_vec()?);
    Ok(sig)
}
