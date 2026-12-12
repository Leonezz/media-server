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
    },
    payload_types::{RtpAudioCodec, RtpVideoCodec},
};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    builder::SdpMediaBuilder,
    session::{SDPMediaProtocol, SDPMediaType},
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
        let codec = RtpVideoCodec::try_from(VideoCodecCommon::from(config))?;
        let payload_type = codec.default_payload_type();
        let params = match config {
            VideoConfig::H264(h264) => RtpH264FmtpBuilder::from(h264.as_ref())
                .packetization_mode(PacketizationMode::NonInterleaved)
                .build()
                .to_string(),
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
        let media = SdpMediaBuilder::new()
            .media_type(self.media_type)
            .port(0.into())
            .protocol(SDPMediaProtocol::RtpAvp)
            .media_format(self.rtpmap.payload_type.to_string())
            .rtpmap(self.rtpmap);
        match self.fmtp {
            Some(fmtp) => media.fmtp(fmtp),
            None => media,
        }
    }
}
