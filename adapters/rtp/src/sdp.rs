//! Codec-derived RTP attributes shared by publishers and players.

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    audio::{AudioConfig, AudioFormat, OpusConfig},
    video::{VideoCodecCommon, VideoConfig},
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use rtp_formats::{
    codec::{
        av1::RtpAv1Fmtp,
        h264::paramters::{
            builder::RtpH264FmtpBuilder, packetization_mode::PacketizationMode,
            rfc6184::RtpH264Fmtp,
        },
        hevc::RtpHevcFmtp,
        mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp,
        opus::RtpOpusFmtp,
        vp8::RtpVp8Fmtp,
        vp9::RtpVp9Fmtp,
    },
    errors::RtpError,
    payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec},
};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    builder::SdpMediaBuilder,
    session::{SDPMediaDescription, SDPMediaProtocol, SDPMediaType},
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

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
                    return Err(RtpAdapterError::InvalidAacRate);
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
            VideoConfig::H264(h264) => RtpH264FmtpBuilder::try_from(h264.as_ref())?
                .packetization_mode(PacketizationMode::NonInterleaved)
                .build()
                .to_string(),
            VideoConfig::Hevc(hevc) => RtpHevcFmtp::try_from(hevc.as_ref())?.to_string(),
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
    /// Skip unknown encodings and prefer the first usable offer. When all
    /// recognized offers fail, keep the first failure in m= preference order.
    pub fn select(media: &SDPMediaDescription) -> RtpAdapterResult<Option<Self>> {
        let mut first_error = None;
        for candidate in media.rtp_payloads()? {
            let map = candidate.map;
            match Self::validate(Some(&media.media_line.media_type), map, candidate.fmtp) {
                Ok(_) => {
                    return Ok(Some(Self {
                        map: map.clone(),
                        fmtp: candidate.fmtp.cloned(),
                    }));
                }
                Err(RtpAdapterError::Rtp(RtpError::UnsupportedEncodingName { .. })) => continue,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(None), Err)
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
    ) -> RtpAdapterResult<PreparedPayload> {
        let codec = map.encoding_name.parse::<RtpCodec>()?;
        PreparedPayload::parse(codec, kind, map, fmtp).ctx(RtpAdapterError::InvalidPayload, |e| {
            frame!(
                "rtp.validate_payload",
                codec = codec.as_sdp_name(),
                pt = map.payload_type,
                clock_rate = map.clock_rate
            )
            .with_reason(e.diagnostic())
        })
    }
}

/// Validated inputs for a single engine. Consume them without parsing or
/// re-interpreting fmtp a second time in the packetizer or depacketizer.
pub(crate) enum PreparedPayload {
    H264 {
        params: Box<RtpH264Fmtp>,
        config: Option<Box<VideoConfig>>,
    },
    Hevc(Option<Box<VideoConfig>>),
    Vp8,
    Vp9,
    Av1,
    Aac {
        params: Box<RtpMpeg4Fmtp>,
        asc: Box<AudioSpecificConfig>,
        format: AudioFormat,
    },
    Opus(OpusConfig),
}

impl PreparedPayload {
    fn parse(
        codec: RtpCodec,
        kind: Option<&SDPMediaType>,
        map: &RtpMap,
        fmtp: Option<&FormatParameters>,
    ) -> RtpAdapterResult<Self> {
        let invalid = |field| RtpAdapterError::InvalidMapping {
            field,
            payload_type: map.payload_type,
            clock_rate: map.clock_rate,
        };
        if map.payload_type > 127 || fmtp.is_some_and(|f| f.fmt != map.payload_type) {
            return Err(invalid("payload_type"));
        }
        if map.clock_rate == 0 || map.clock_rate > u64::from(u32::MAX) {
            return Err(invalid("clock_rate"));
        }
        match codec {
            RtpCodec::Video(video) => {
                if kind.is_some_and(|k| !matches!(k, SDPMediaType::Video)) {
                    return Err(invalid("media_type"));
                }
                if map.clock_rate != u64::from(video.clock_rate()) {
                    return Err(invalid("clock_rate"));
                }
                if map.encoding_params.is_some() {
                    return Err(invalid("encoding_params"));
                }
                Self::video(video, fmtp)
            }
            RtpCodec::Audio(audio) => {
                if kind.is_some_and(|k| !matches!(k, SDPMediaType::Audio)) {
                    return Err(invalid("media_type"));
                }
                if matches!(map.encoding_params, Some(0 | 256..)) {
                    return Err(invalid("channels"));
                }
                match audio {
                    RtpAudioCodec::Opus => {
                        if map.clock_rate != 48_000 {
                            return Err(invalid("clock_rate"));
                        }
                        if map.encoding_params != Some(2) {
                            return Err(invalid("channels"));
                        }
                        let config = match fmtp {
                            Some(f) => RtpOpusFmtp::try_from(f)?.to_opus_config(),
                            None => OpusConfig::default(),
                        };
                        Ok(Self::Opus(config))
                    }
                    RtpAudioCodec::Mpeg4Generic => {
                        let f = fmtp.ok_or_else(|| invalid("fmtp"))?;
                        let params = f.params.parse::<RtpMpeg4Fmtp>()?;
                        let asc = AudioSpecificConfig::try_from(&params)?;
                        let format = AudioFormat::try_from(&asc)?;
                        if u64::from(format.sample_rate.as_hz()) != map.clock_rate {
                            return Err(invalid("clock_rate"));
                        }
                        if map
                            .encoding_params
                            .is_some_and(|n| n != u64::from(format.channels.count()))
                        {
                            return Err(invalid("channels"));
                        }
                        Ok(Self::Aac {
                            params: Box::new(params),
                            asc: Box::new(asc),
                            format,
                        })
                    }
                }
            }
        }
    }

    fn video(codec: RtpVideoCodec, fmtp: Option<&FormatParameters>) -> RtpAdapterResult<Self> {
        Ok(match codec {
            RtpVideoCodec::H264 => {
                let params = fmtp
                    .map(RtpH264Fmtp::try_from)
                    .transpose()?
                    .unwrap_or_default();
                if params.packetization_mode == Some(PacketizationMode::Interleaved) {
                    return Err(RtpAdapterError::InterleavedH264);
                }
                // In-band discovery is valid for missing sets, never for a broken pair.
                let config = if params
                    .sprop_parameter_sets
                    .as_ref()
                    .is_some_and(|sets| !sets.sps.is_empty() && !sets.pps.is_empty())
                {
                    let config =
                        VideoConfig::from(AvcDecoderConfigurationRecord::try_from(&params)?);
                    config.validate_parameter_sets()?;
                    Some(Box::new(config))
                } else {
                    None
                };
                Self::H264 {
                    params: Box::new(params),
                    config,
                }
            }
            RtpVideoCodec::H265 => {
                let config = match fmtp {
                    Some(f) => f.params.parse::<RtpHevcFmtp>()?.to_video_config()?,
                    None => None,
                };
                Self::Hevc(config.map(|c| Box::new(c.into())))
            }
            RtpVideoCodec::Vp8 => {
                if let Some(f) = fmtp {
                    f.params.parse::<RtpVp8Fmtp>()?;
                }
                Self::Vp8
            }
            RtpVideoCodec::Vp9 => {
                if let Some(f) = fmtp {
                    f.params.parse::<RtpVp9Fmtp>()?;
                }
                Self::Vp9
            }
            RtpVideoCodec::Av1 => {
                if let Some(f) = fmtp {
                    f.params.parse::<RtpAv1Fmtp>()?;
                }
                Self::Av1
            }
        })
    }
}
