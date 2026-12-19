pub mod engine;
pub mod errors;
pub mod sdp;

pub use engine::{RtpEgressTrackEngine, RtpIngestOutput, RtpIngestTrackEngine};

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
        RtpTrivialPacketizerVp9Item,
    },
    sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferVideoItem},
};
use wire_codec::{WireDecode, WireEncode};
use yams_diagnostics::ResultExt;

pub fn media_frame_to_rtp_packetizer_item(
    frame: MediaFrame,
) -> errors::RtpAdapterResult<Option<RtpPacketizerItem>> {
    if let MediaFrame::VideoConfig { config, .. } = &frame {
        config.validate_parameter_sets()?;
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
                                .at(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                    for set in record.picture_parameter_sets {
                        nal_units.push(
                            set.parameter_set
                                .try_to_nalu()
                                .at(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                } else {
                    if let Some(sps) = h264_cfg.sps {
                        nal_units.push(
                            sps.try_to_nalu()
                                .at(CodecCommonError::EncodeH264ParameterSet)?,
                        );
                    }
                    if let Some(pps) = h264_cfg.pps {
                        nal_units.push(
                            pps.try_to_nalu()
                                .at(CodecCommonError::EncodeH264ParameterSet)?,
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
                                        .at(CodecCommonError::HevcCodec)?,
                                );
                            }
                        }
                    }
                }
                (!nal_units.is_empty()).then_some(RtpPacketizerItem::Video(
                    RtpPacketizerVideoItem::Hevc(RtpTrivialPacketizerHevcItem { nalus: nal_units }),
                ))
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
                        .at(CodecCommonError::Av1Codec)?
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

    fn presentation_ns(&mut self, timestamp: u32, rate: u64) -> Option<u64> {
        let delta = timestamp.wrapping_sub(self.previous) as i32;
        let ticks = self.ticks.checked_add(i128::from(delta))?;
        let elapsed = ticks
            .checked_mul(1_000_000_000)?
            .checked_div(i128::from(rate))?;
        // Advance the extended clock even for a leading picture before the
        // media origin. A negative delta alone is not a source discontinuity.
        self.previous = timestamp;
        self.ticks = ticks;
        u64::try_from(i128::from(self.origin_ns).checked_add(elapsed)?).ok()
    }

    pub fn frame(&mut self, value: RtpBufferItem, clock_rate: u64) -> Option<MediaFrame> {
        let pts = self.presentation_ns(value.rtp_timestamp(), clock_rate)?;
        Some(frame_from_rtp(
            value,
            pts,
            clock_rate,
            ChannelLayout::Stereo,
        ))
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
        },
        RtpBufferItem::Video(video) => match video {
            RtpBufferVideoItem::H264(h264) => {
                let is_idr = h264.is_idr;
                let mut nal_units = vec![];
                if is_idr {
                    if let Some(sps) = h264.sps {
                        nal_units.push(sps);
                    }
                    if let Some(pps) = h264.pps {
                        nal_units.push(pps);
                    }
                }
                nal_units.extend(h264.nal_units);
                MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if is_idr {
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
                let mut nal_units = Vec::with_capacity(hevc.nal_units.len() + 3);
                if is_irap {
                    if let Some(vps) = hevc.vps {
                        nal_units.push(vps);
                    }
                    if let Some(sps) = hevc.sps {
                        nal_units.push(sps);
                    }
                    if let Some(pps) = hevc.pps {
                        nal_units.push(pps);
                    }
                }
                nal_units.extend(hevc.nal_units);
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

/// Return the signature and decoder config when the access unit carries one.
/// Missing configuration is expected. A malformed set rejects this access unit,
/// so the driver can continue with other completed units in the same batch.
pub fn extract_inband_video_config(
    item: &RtpBufferItem,
) -> CodecCommonResult<Option<(Vec<u8>, MediaFrame)>> {
    let (sig, config) = match item {
        RtpBufferItem::Video(RtpBufferVideoItem::H264(h264)) => {
            let (Some(sps_nalu), Some(pps_nalu)) = (&h264.sps, &h264.pps) else {
                return Ok(None);
            };
            let sps = codec_h264::sps::Sps::try_from(sps_nalu)?;
            let chroma = sps
                .get_chroma_format_idc()
                .unwrap_or(codec_h264::sps::chroma_format_idc::ChromaFormatIdc::Chroma420);
            let pps = codec_h264::pps::Pps::try_from((chroma, pps_nalu))?;
            let record = codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord::try_from((&sps, &pps))?;
            let sps_bytes = sps_nalu.encode_to_vec()?;
            let pps_bytes = pps_nalu.encode_to_vec()?;
            let mut sig = Vec::with_capacity(4 + sps_bytes.len() + pps_bytes.len());
            sig.extend_from_slice(&(sps_bytes.len() as u32).to_be_bytes());
            sig.extend_from_slice(&sps_bytes);
            sig.extend_from_slice(&pps_bytes);
            (sig, VideoConfig::from(record))
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Hevc(hevc)) => {
            let (Some(sps_nalu), Some(pps_nalu)) = (&hevc.sps, &hevc.pps) else {
                return Ok(None);
            };
            let sps = codec_hevc::params::HevcSps::try_from(sps_nalu)?;
            let sps_bytes = sps_nalu.encode_to_bytes()?;
            let pps_bytes = pps_nalu.encode_to_bytes()?;
            let vps_bytes = hevc
                .vps
                .as_ref()
                .map(WireEncode::encode_to_bytes)
                .transpose()?;
            let mut sig = Vec::with_capacity(12 + sps_bytes.len() + pps_bytes.len());
            if let Some(ref vb) = vps_bytes {
                sig.extend_from_slice(&(vb.len() as u32).to_be_bytes());
                sig.extend_from_slice(vb);
            }
            sig.extend_from_slice(&(sps_bytes.len() as u32).to_be_bytes());
            sig.extend_from_slice(&sps_bytes);
            sig.extend_from_slice(&pps_bytes);
            let hvcc = codec_hevc::hvcc::HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vps_bytes.into_iter().collect(),
                vec![sps_bytes],
                vec![pps_bytes],
                &sps,
            )?;
            (sig, VideoConfig::try_from(hvcc)?)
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
            (cfg.av1c.encode_to_vec()?, VideoConfig::from(cfg))
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Vp8(vp8)) => {
            let Some(kf) = vp8.keyframe_header.as_ref() else {
                return Ok(None);
            };
            let cfg = Vp8VideoConfig::from_keyframe_header(kf);
            let sig = vp_signature(cfg.width, cfg.height, &cfg.vpcc)?;
            (sig, VideoConfig::Vp8(cfg))
        }
        RtpBufferItem::Video(RtpBufferVideoItem::Vp9(vp9)) => {
            let Some(info) = vp9.intra_info.as_ref() else {
                return Ok(None);
            };
            let cfg = Vp9VideoConfig::from_intra_info(vp9.profile, info);
            let sig = vp_signature(cfg.width, cfg.height, &cfg.vpcc)?;
            (sig, VideoConfig::Vp9(cfg))
        }
        RtpBufferItem::Audio(_) => return Ok(None),
    };
    if let VideoConfig::H264(avc) = &config {
        avc.validate_parameter_sets()?;
    }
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
