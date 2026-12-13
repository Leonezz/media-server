//! Codec-derived RTP attributes shared by publishers and players.

use codec_common::{
    audio::AudioConfig,
    video::{VideoCodecCommon, VideoConfig},
};
use rtp_formats::{
    codec::{
        av1::RtpAv1Fmtp,
        h264::paramters::{builder::RtpH264FmtpBuilder, packetization_mode::PacketizationMode},
        hevc::RtpHevcFmtp,
        mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp,
        opus::RtpOpusFmtp,
        vp8::RtpVp8Fmtp,
        vp9::RtpVp9Fmtp,
    },
    payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec},
};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    builder::SdpMediaBuilder,
    session::{SDPMediaDescription, SDPMediaProtocol, SDPMediaType},
};

use crate::errors::{RtpAdapterError, RtpAdapterResult};

#[derive(Debug, Clone)]
pub struct RtpMediaParameters {
    pub rtpmap: RtpMap,
    pub fmtp: Option<FormatParameters>,
    media_type: SDPMediaType,
}

impl RtpMediaParameters {
    pub fn from_audio_config(config: &AudioConfig) -> RtpAdapterResult<Self> {
        let (codec, clock_rate, channels, params) = match config {
            AudioConfig::AAC(asc) => {
                let format = config.audio_format()?;
                let hz = format.sample_rate.as_hz();
                if hz == 0 {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(
                        "AAC sampling frequency must be positive".into(),
                    ));
                }
                (
                    RtpAudioCodec::Mpeg4Generic,
                    hz,
                    Some(format.channels.count()),
                    RtpMpeg4Fmtp::try_from(asc.as_ref())?.to_string(),
                )
            }
            AudioConfig::Opus(opus) => {
                // RFC 7587 always signals opus/48000/2, including mono sources.
                let codec = RtpAudioCodec::Opus;
                (
                    codec,
                    codec.default_clock_rate(),
                    codec.rtp_channels(),
                    RtpOpusFmtp::from(opus).to_string(),
                )
            }
        };
        let payload_type = codec.default_payload_type();
        Ok(Self {
            media_type: SDPMediaType::Audio,
            rtpmap: RtpMap {
                payload_type,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: clock_rate.into(),
                encoding_params: channels.map(u64::from),
            },
            fmtp: Some(FormatParameters {
                fmt: payload_type,
                params,
            }),
        })
    }

    pub fn from_video_config(config: &VideoConfig) -> RtpAdapterResult<Self> {
        config.validate_parameter_sets()?;
        let codec = RtpVideoCodec::try_from(VideoCodecCommon::from(config))?;
        let payload_type = codec.default_payload_type();
        let params = match config {
            VideoConfig::H264(h264) => {
                let builder = if let Some(record) = &h264.avc_decoder_configuration_record {
                    let mut builder = RtpH264FmtpBuilder::new();
                    for set in &record.sequence_parameter_sets {
                        builder = builder.sps(set.parameter_set.clone());
                    }
                    for set in &record.picture_parameter_sets {
                        builder = builder.pps(set.parameter_set.clone());
                    }
                    builder
                } else {
                    RtpH264FmtpBuilder::from(h264.as_ref())
                };
                builder
                    .packetization_mode(PacketizationMode::NonInterleaved)
                    .build()
                    .to_string()
            }
            VideoConfig::Hevc(hevc) => RtpHevcFmtp::from(hevc.as_ref()).to_string(),
            VideoConfig::Av1(av1) => RtpAv1Fmtp::from(&av1.av1c).to_string(),
            VideoConfig::Vp8(_) => String::new(),
            VideoConfig::Vp9(vp9) => format!("profile-id={}", vp9.vpcc.profile.as_u8()),
        };
        Ok(Self {
            media_type: SDPMediaType::Video,
            rtpmap: RtpMap {
                payload_type,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: codec.clock_rate().into(),
                encoding_params: None,
            },
            fmtp: (!params.is_empty()).then_some(FormatParameters {
                fmt: payload_type,
                params,
            }),
        })
    }

    /// Build a transport-neutral track description for RTP/AVP. The caller supplies control URLs.
    pub fn into_rtp_avp_media(self) -> SdpMediaBuilder {
        let media = SdpMediaBuilder::new(
            self.media_type,
            0.into(),
            SDPMediaProtocol::RtpAvp,
            self.rtpmap.payload_type.to_string(),
        )
        .rtpmap(self.rtpmap);
        match self.fmtp {
            Some(fmtp) => media.fmtp(fmtp),
            None => media,
        }
    }
}

/// A media payload selected independently of RTP control and transport policy.
#[derive(Debug, Clone)]
pub struct RtpTrackSpec {
    pub map: RtpMap,
    pub fmtp: Option<FormatParameters>,
}

impl RtpTrackSpec {
    pub fn select(media: &SDPMediaDescription) -> RtpAdapterResult<Option<Self>> {
        for candidate in media.rtp_payloads()? {
            let map = candidate.map;
            if Self::validate(Some(&media.media_line.media_type), map, candidate.fmtp).is_ok() {
                return Ok(Some(Self {
                    map: map.clone(),
                    fmtp: candidate.fmtp.cloned(),
                }));
            }
        }
        Ok(None)
    }

    pub fn negotiated(
        codec: impl Into<RtpCodec>,
        payload_type: u8,
        clock_rate: u32,
        fmtp: Option<&str>,
    ) -> RtpAdapterResult<Self> {
        let codec = codec.into();
        let map = RtpMap {
            payload_type,
            encoding_name: codec.as_sdp_name().to_owned(),
            clock_rate: u64::from(clock_rate),
            encoding_params: match codec {
                RtpCodec::Audio(a) => a.rtp_channels().map(u64::from),
                RtpCodec::Video(_) => None,
            },
        };
        let fmtp = fmtp.map(|params| FormatParameters {
            fmt: payload_type,
            params: params.to_owned(),
        });
        Self::validate(None, &map, fmtp.as_ref())?;
        Ok(Self { map, fmtp })
    }

    pub fn packetizer(
        &self,
        ssrc: u32,
        mtu: usize,
    ) -> RtpAdapterResult<crate::RtpEgressTrackEngine> {
        crate::RtpEgressTrackEngine::from_sdp(ssrc, &self.map, self.fmtp.as_ref(), mtu)
    }

    pub(crate) fn validate(
        kind: Option<&SDPMediaType>,
        map: &RtpMap,
        fmtp: Option<&FormatParameters>,
    ) -> RtpAdapterResult<RtpCodec> {
        let invalid = || {
            RtpAdapterError::InvalidMediaConfiguration(format!(
                "invalid RTP payload mapping for PT {} ({})",
                map.payload_type, map.encoding_name
            ))
        };
        let codec = map
            .encoding_name
            .parse::<RtpCodec>()
            .map_err(|_| RtpAdapterError::UnsupportedEncoding(map.encoding_name.clone()))?;
        if map.payload_type > 127
            || map.clock_rate == 0
            || map.clock_rate > u64::from(u32::MAX)
            || fmtp.is_some_and(|f| f.fmt != map.payload_type)
        {
            return Err(invalid());
        }
        match codec {
            RtpCodec::Video(codec) => {
                if kind.is_some_and(|kind| !matches!(kind, SDPMediaType::Video))
                    || map.clock_rate != u64::from(codec.clock_rate())
                    || map.encoding_params.is_some()
                {
                    return Err(invalid());
                }
                if let Some(f) = fmtp {
                    match codec {
                        RtpVideoCodec::H264 => {
                            if rtp_formats::codec::h264::paramters::rfc6184::RtpH264Fmtp::try_from(
                                f,
                            )?
                            .packetization_mode
                                == Some(PacketizationMode::Interleaved)
                            {
                                return Err(invalid());
                            }
                        }
                        RtpVideoCodec::H265 => {
                            f.params.parse::<RtpHevcFmtp>()?;
                        }
                        RtpVideoCodec::Vp8 => {
                            f.params.parse::<RtpVp8Fmtp>()?;
                        }
                        RtpVideoCodec::Vp9 => {
                            f.params.parse::<RtpVp9Fmtp>()?;
                        }
                        RtpVideoCodec::Av1 => {
                            f.params.parse::<RtpAv1Fmtp>()?;
                        }
                    }
                }
            }
            RtpCodec::Audio(codec) => {
                if kind.is_some_and(|kind| !matches!(kind, SDPMediaType::Audio))
                    || matches!(map.encoding_params, Some(0 | 256..))
                {
                    return Err(invalid());
                }
                if codec == RtpAudioCodec::Opus
                    && (map.clock_rate != 48_000 || map.encoding_params != Some(2))
                {
                    return Err(invalid());
                }
                if codec == RtpAudioCodec::Opus
                    && let Some(f) = fmtp
                {
                    f.params.parse::<RtpOpusFmtp>()?;
                }
                if codec == RtpAudioCodec::Mpeg4Generic {
                    let params = fmtp.ok_or_else(invalid)?.params.parse::<RtpMpeg4Fmtp>()?;
                    let asc = codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig::try_from(&params)?;
                    let format = codec_common::audio::AudioFormat::try_from(&asc)?;
                    if u64::from(format.sample_rate.as_hz()) != map.clock_rate
                        || map
                            .encoding_params
                            .is_some_and(|channels| channels != u64::from(format.channels.count()))
                    {
                        return Err(invalid());
                    }
                }
            }
        }
        Ok(codec)
    }
}
