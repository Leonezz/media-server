use std::{fmt, str::FromStr};

#[cfg(feature = "media-types")]
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use iana_formats::media_types::{
    AUDIO_AC3, AUDIO_G722, AUDIO_MPA, AUDIO_MPEG4_GENERIC, AUDIO_OPUS, AUDIO_PCMA, AUDIO_PCMU,
    MediaTypeInfo, MediaTypeStatic, SUBTYPE_AC3, SUBTYPE_AV1, SUBTYPE_FLEXFEC, SUBTYPE_G722,
    SUBTYPE_H264, SUBTYPE_H265, SUBTYPE_H266, SUBTYPE_MPA, SUBTYPE_MPEG4_GENERIC, SUBTYPE_OPUS,
    SUBTYPE_PCMA, SUBTYPE_PCMU, SUBTYPE_RED, SUBTYPE_RTX, SUBTYPE_ULPFEC, SUBTYPE_VP8, SUBTYPE_VP9,
    VIDEO_AV1, VIDEO_H264, VIDEO_H265, VIDEO_H266, VIDEO_VP8, VIDEO_VP9,
};

use crate::{errors::RtpError, rtcp::payload_types::RtcpPayloadType};

/// RFC 6184 H.264 / AVC IANA RTP media subtype (`"H264"`).
pub const RTP_ENCODING_H264: &str = SUBTYPE_H264;
/// RFC 7798 H.265 / HEVC canonical IANA RTP media subtype (`"H265"`).
pub const RTP_ENCODING_H265: &str = SUBTYPE_H265;
/// RFC 9328 §7.1 VVC IANA RTP media subtype.
pub const RTP_ENCODING_H266: &str = SUBTYPE_H266;
/// Non-IANA legacy HEVC SDP alias (`"HEVC"`) accepted from non-conformant endpoints.
pub const RTP_ENCODING_HEVC_ALIAS: &str = "HEVC";
/// RFC 7741 VP8 IANA RTP media subtype (`"VP8"`).
pub const RTP_ENCODING_VP8: &str = SUBTYPE_VP8;
/// RFC 9628 VP9 IANA RTP media subtype (`"VP9"`).
pub const RTP_ENCODING_VP9: &str = SUBTYPE_VP9;
/// AOMedia AV1 IANA RTP media subtype (`"AV1"`).
pub const RTP_ENCODING_AV1: &str = SUBTYPE_AV1;
/// RFC 7587 Opus IANA RTP media subtype (`"opus"`).
pub const RTP_ENCODING_OPUS: &str = SUBTYPE_OPUS;
pub const RTP_ENCODING_MPA: &str = SUBTYPE_MPA;
pub const RTP_ENCODING_AC3: &str = SUBTYPE_AC3;
/// RFC 3640 MPEG-4 Elementary Streams IANA RTP media subtype (`"mpeg4-generic"`).
pub const RTP_ENCODING_MPEG4_GENERIC: &str = SUBTYPE_MPEG4_GENERIC;
/// Non-IANA short AAC encoding alias (`"aac"`).
pub const RTP_ENCODING_AAC_ALIAS: &str = "aac";
/// RFC 3551 G.711 mu-law (`"PCMU"`).
pub const RTP_ENCODING_PCMU: &str = SUBTYPE_PCMU;
/// RFC 3551 G.711 A-law (`"PCMA"`).
pub const RTP_ENCODING_PCMA: &str = SUBTYPE_PCMA;
/// RFC 3551 G.722 (`"G722"`).
pub const RTP_ENCODING_G722: &str = SUBTYPE_G722;
/// RFC 4588 RTP Retransmission Payload Format IANA media subtype (`"rtx"`).
pub const RTP_ENCODING_RTX: &str = SUBTYPE_RTX;
/// RFC 2198 redundant encoding media subtype (`"red"`).
pub const RTP_ENCODING_RED: &str = SUBTYPE_RED;
/// RFC 5109 ULPFEC media subtype (`"ulpfec"`).
pub const RTP_ENCODING_ULPFEC: &str = SUBTYPE_ULPFEC;
/// RFC 8627 FlexFEC-03 media subtype (`"flexfec-03"`).
pub const RTP_ENCODING_FLEXFEC: &str = SUBTYPE_FLEXFEC;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadType {
    Rtcp(RtcpPayloadType),
    Unspecified(u8),
}

/// Normative IANA RTP video media subtypes supported across RTSP and WebRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RtpVideoCodec {
    H264,
    H265,
    H266,
    Vp8,
    Vp9,
    Av1,
}

impl RtpVideoCodec {
    pub const fn iana_media_type(self) -> &'static MediaTypeInfo {
        match self {
            Self::H264 => &VIDEO_H264::INFO,
            Self::H265 => &VIDEO_H265::INFO,
            Self::H266 => &VIDEO_H266::INFO,
            Self::Vp8 => &VIDEO_VP8::INFO,
            Self::Vp9 => &VIDEO_VP9::INFO,
            Self::Av1 => &VIDEO_AV1::INFO,
        }
    }

    pub const fn as_sdp_name(self) -> &'static str {
        self.iana_media_type().subtype
    }

    pub const fn default_payload_type(self) -> u8 {
        match self {
            Self::H264 => rtp_payload_type::H264_VIDEO,
            Self::H265 => rtp_payload_type::HEVC_VIDEO,
            Self::H266 => rtp_payload_type::VVC_VIDEO,
            Self::Vp8 => rtp_payload_type::VP8_VIDEO,
            Self::Vp9 => rtp_payload_type::VP9_VIDEO,
            Self::Av1 => rtp_payload_type::AV1_VIDEO,
        }
    }

    pub const fn default_rtx_payload_type(self) -> u8 {
        self.default_payload_type() + 1
    }

    pub const fn clock_rate(self) -> u32 {
        match self.iana_media_type().rtp_clock_rate {
            Some(hz) => hz,
            None => 90_000,
        }
    }

    #[inline]
    pub fn matches_encoding_name(self, encoding_name: &str) -> bool {
        Self::parse_str(encoding_name) == Some(self)
    }

    #[inline]
    const fn parse_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case(SUBTYPE_H264) {
            Some(Self::H264)
        } else if s.eq_ignore_ascii_case(SUBTYPE_H265)
            || s.eq_ignore_ascii_case(RTP_ENCODING_HEVC_ALIAS)
        {
            Some(Self::H265)
        } else if s.eq_ignore_ascii_case(SUBTYPE_H266) {
            Some(Self::H266)
        } else if s.eq_ignore_ascii_case(SUBTYPE_VP8) {
            Some(Self::Vp8)
        } else if s.eq_ignore_ascii_case(SUBTYPE_VP9) {
            Some(Self::Vp9)
        } else if s.eq_ignore_ascii_case(SUBTYPE_AV1) {
            Some(Self::Av1)
        } else {
            None
        }
    }
}

impl fmt::Display for RtpVideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_sdp_name())
    }
}

impl FromStr for RtpVideoCodec {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s.trim()).ok_or(RtpError::UnsupportedEncodingName { bytes: s.len() })
    }
}

#[cfg(feature = "media-types")]
impl From<RtpVideoCodec> for VideoCodecCommon {
    fn from(codec: RtpVideoCodec) -> Self {
        match codec {
            RtpVideoCodec::H264 => Self::AVC,
            RtpVideoCodec::H265 => Self::HEVC,
            RtpVideoCodec::H266 => Self::VVC,
            RtpVideoCodec::Vp8 => Self::VP8,
            RtpVideoCodec::Vp9 => Self::VP9,
            RtpVideoCodec::Av1 => Self::AV1,
        }
    }
}

#[cfg(feature = "media-types")]
impl TryFrom<VideoCodecCommon> for RtpVideoCodec {
    type Error = RtpError;

    fn try_from(codec: VideoCodecCommon) -> Result<Self, Self::Error> {
        match codec {
            VideoCodecCommon::AVC => Ok(Self::H264),
            VideoCodecCommon::HEVC => Ok(Self::H265),
            VideoCodecCommon::VVC => Ok(Self::H266),
            VideoCodecCommon::VP8 => Ok(Self::Vp8),
            VideoCodecCommon::VP9 => Ok(Self::Vp9),
            VideoCodecCommon::AV1 => Ok(Self::Av1),
            other => Err(RtpError::UnsupportedVideoCodec(other)),
        }
    }
}

/// Normative IANA RTP audio media subtypes supported across RTSP and WebRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RtpAudioCodec {
    Mpeg4Generic,
    Opus,
    /// RFC 2250. This workspace supports Layer III only.
    Mpa,
    Ac3,
    Pcmu,
    Pcma,
    G722,
}

impl RtpAudioCodec {
    pub const fn iana_media_type(self) -> &'static MediaTypeInfo {
        match self {
            Self::Mpeg4Generic => &AUDIO_MPEG4_GENERIC::INFO,
            Self::Opus => &AUDIO_OPUS::INFO,
            Self::Mpa => &AUDIO_MPA::INFO,
            Self::Ac3 => &AUDIO_AC3::INFO,
            Self::Pcmu => &AUDIO_PCMU::INFO,
            Self::Pcma => &AUDIO_PCMA::INFO,
            Self::G722 => &AUDIO_G722::INFO,
        }
    }

    pub const fn as_sdp_name(self) -> &'static str {
        self.iana_media_type().subtype
    }

    pub const fn default_payload_type(self) -> u8 {
        match self {
            Self::Mpeg4Generic => rtp_payload_type::MGEP4_AUDIO,
            Self::Opus => rtp_payload_type::OPUS_AUDIO,
            Self::Mpa => rtp_payload_type::MPA_AUDIO,
            Self::Ac3 => rtp_payload_type::AC3_AUDIO,
            Self::Pcmu => rtp_payload_type::PCMU_AUDIO,
            Self::Pcma => rtp_payload_type::PCMA_AUDIO,
            Self::G722 => rtp_payload_type::G722_AUDIO,
        }
    }

    pub const fn default_clock_rate(self) -> u32 {
        match self.iana_media_type().rtp_clock_rate {
            Some(hz) => hz,
            None if matches!(self, Self::Ac3) => 48_000,
            None => 1_000,
        }
    }

    pub const fn rtp_channels(self) -> Option<u8> {
        self.iana_media_type().rtp_channels
    }

    #[inline]
    pub fn matches_encoding_name(self, encoding_name: &str) -> bool {
        Self::parse_str(encoding_name) == Some(self)
    }

    #[inline]
    const fn parse_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case(SUBTYPE_MPEG4_GENERIC)
            || s.eq_ignore_ascii_case(RTP_ENCODING_AAC_ALIAS)
        {
            Some(Self::Mpeg4Generic)
        } else if s.eq_ignore_ascii_case(SUBTYPE_OPUS) {
            Some(Self::Opus)
        } else if s.eq_ignore_ascii_case(SUBTYPE_MPA) {
            Some(Self::Mpa)
        } else if s.eq_ignore_ascii_case(SUBTYPE_AC3) {
            Some(Self::Ac3)
        } else if s.eq_ignore_ascii_case(SUBTYPE_PCMU) {
            Some(Self::Pcmu)
        } else if s.eq_ignore_ascii_case(SUBTYPE_PCMA) {
            Some(Self::Pcma)
        } else if s.eq_ignore_ascii_case(SUBTYPE_G722) {
            Some(Self::G722)
        } else {
            None
        }
    }
}

impl fmt::Display for RtpAudioCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_sdp_name())
    }
}

impl FromStr for RtpAudioCodec {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s.trim()).ok_or(RtpError::UnsupportedEncodingName { bytes: s.len() })
    }
}

#[cfg(feature = "media-types")]
impl From<RtpAudioCodec> for AudioCodecCommon {
    fn from(codec: RtpAudioCodec) -> Self {
        match codec {
            RtpAudioCodec::Mpeg4Generic => Self::AAC,
            RtpAudioCodec::Opus => Self::OPUS,
            RtpAudioCodec::Mpa => Self::MP3,
            RtpAudioCodec::Ac3 => Self::AC3,
            RtpAudioCodec::Pcmu => Self::G711MULawLogarithmicPCM,
            RtpAudioCodec::Pcma => Self::G711ALawLogarithmicPCM,
            RtpAudioCodec::G722 => Self::G722,
        }
    }
}

#[cfg(feature = "media-types")]
impl TryFrom<AudioCodecCommon> for RtpAudioCodec {
    type Error = RtpError;

    fn try_from(codec: AudioCodecCommon) -> Result<Self, Self::Error> {
        match codec {
            AudioCodecCommon::AAC => Ok(Self::Mpeg4Generic),
            AudioCodecCommon::OPUS => Ok(Self::Opus),
            AudioCodecCommon::MP3 => Ok(Self::Mpa),
            AudioCodecCommon::AC3 => Ok(Self::Ac3),
            AudioCodecCommon::G711MULawLogarithmicPCM => Ok(Self::Pcmu),
            AudioCodecCommon::G711ALawLogarithmicPCM => Ok(Self::Pcma),
            AudioCodecCommon::G722 => Ok(Self::G722),
            other => Err(RtpError::UnsupportedAudioCodec(other)),
        }
    }
}

/// Unified RTP media codec (`Video` or `Audio`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RtpCodec {
    Video(RtpVideoCodec),
    Audio(RtpAudioCodec),
}

impl RtpCodec {
    pub const fn iana_media_type(self) -> &'static MediaTypeInfo {
        match self {
            Self::Video(v) => v.iana_media_type(),
            Self::Audio(a) => a.iana_media_type(),
        }
    }

    pub const fn as_sdp_name(self) -> &'static str {
        self.iana_media_type().subtype
    }

    pub const fn default_payload_type(self) -> u8 {
        match self {
            Self::Video(v) => v.default_payload_type(),
            Self::Audio(a) => a.default_payload_type(),
        }
    }

    pub const fn default_clock_rate(self) -> u32 {
        match self {
            Self::Video(v) => v.clock_rate(),
            Self::Audio(a) => a.default_clock_rate(),
        }
    }
}

impl From<RtpVideoCodec> for RtpCodec {
    fn from(codec: RtpVideoCodec) -> Self {
        Self::Video(codec)
    }
}

impl From<RtpAudioCodec> for RtpCodec {
    fn from(codec: RtpAudioCodec) -> Self {
        Self::Audio(codec)
    }
}

impl fmt::Display for RtpCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_sdp_name())
    }
}

impl FromStr for RtpCodec {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if let Some(v) = RtpVideoCodec::parse_str(trimmed) {
            return Ok(Self::Video(v));
        }
        if let Some(a) = RtpAudioCodec::parse_str(trimmed) {
            return Ok(Self::Audio(a));
        }
        Err(RtpError::UnsupportedEncodingName { bytes: s.len() })
    }
}

pub mod rtp_payload_type {
    #[cfg(feature = "media-types")]
    use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};

    use super::RtpCodec;
    #[cfg(feature = "media-types")]
    use super::{RtpAudioCodec, RtpVideoCodec};

    pub const PCMU_AUDIO: u8 = 0;
    pub const PCMA_AUDIO: u8 = 8;
    pub const G722_AUDIO: u8 = 9;
    pub const MGEP4_AUDIO: u8 = 97;
    pub const H264_VIDEO: u8 = 96;
    pub const VP8_VIDEO: u8 = 98;
    pub const VP9_VIDEO: u8 = 100;
    pub const HEVC_VIDEO: u8 = 104;
    pub const AV1_VIDEO: u8 = 106;
    /// Local dynamic preference only. RFC 9328 §4.1 leaves PT assignment to signalling.
    pub const VVC_VIDEO: u8 = 108;
    pub const OPUS_AUDIO: u8 = 111;
    pub const MPA_AUDIO: u8 = 14;
    pub const AC3_AUDIO: u8 = 112;
    pub const TELEPHONE_EVENT_AUDIO: u8 = 126;

    pub fn get_rtp_payload_type(encoding_name: &str) -> Option<u8> {
        encoding_name
            .parse::<RtpCodec>()
            .ok()
            .map(RtpCodec::default_payload_type)
    }

    pub fn get_rtp_clockrate(encoding_name: &str) -> Option<u64> {
        encoding_name
            .parse::<RtpCodec>()
            .ok()
            .map(|c| u64::from(c.default_clock_rate()))
    }

    #[cfg(feature = "media-types")]
    pub fn audio_get_rtp_encoding_name(codec: AudioCodecCommon) -> Option<&'static str> {
        RtpAudioCodec::try_from(codec)
            .ok()
            .map(RtpAudioCodec::as_sdp_name)
    }

    #[cfg(feature = "media-types")]
    pub fn get_audio_rtp_payload_type(codec: AudioCodecCommon) -> Option<u8> {
        RtpAudioCodec::try_from(codec)
            .ok()
            .map(RtpAudioCodec::default_payload_type)
    }

    #[cfg(feature = "media-types")]
    pub fn audio_get_rtp_clockrate(codec: AudioCodecCommon) -> Option<u64> {
        RtpAudioCodec::try_from(codec)
            .ok()
            .map(|c| u64::from(c.default_clock_rate()))
    }

    #[cfg(feature = "media-types")]
    pub fn video_get_rtp_encoding_name(codec: VideoCodecCommon) -> Option<&'static str> {
        RtpVideoCodec::try_from(codec)
            .ok()
            .map(RtpVideoCodec::as_sdp_name)
    }

    #[cfg(feature = "media-types")]
    pub fn get_video_rtp_payload_type(codec: VideoCodecCommon) -> Option<u8> {
        RtpVideoCodec::try_from(codec)
            .ok()
            .map(RtpVideoCodec::default_payload_type)
    }

    #[cfg(feature = "media-types")]
    pub fn video_get_rtp_clockrate(codec: VideoCodecCommon) -> Option<u64> {
        RtpVideoCodec::try_from(codec)
            .ok()
            .map(|c| u64::from(c.clock_rate()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtp_codec_parsing_and_conversions() {
        assert_eq!(
            "h264".parse::<RtpVideoCodec>().unwrap(),
            RtpVideoCodec::H264
        );
        assert_eq!(
            "H265".parse::<RtpVideoCodec>().unwrap(),
            RtpVideoCodec::H265
        );
        assert_eq!(
            "hevc".parse::<RtpVideoCodec>().unwrap(),
            RtpVideoCodec::H265
        );
        assert_eq!("VP8".parse::<RtpVideoCodec>().unwrap(), RtpVideoCodec::Vp8);
        assert_eq!("vp9".parse::<RtpVideoCodec>().unwrap(), RtpVideoCodec::Vp9);
        assert_eq!("AV1".parse::<RtpVideoCodec>().unwrap(), RtpVideoCodec::Av1);
        assert!("unknown".parse::<RtpVideoCodec>().is_err());
        for error in [
            "PRIVATE".parse::<RtpCodec>().unwrap_err(),
            "PRIVATE".parse::<RtpVideoCodec>().unwrap_err(),
            "PRIVATE".parse::<RtpAudioCodec>().unwrap_err(),
        ] {
            assert!(matches!(
                error,
                RtpError::UnsupportedEncodingName { bytes: 7 }
            ));
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        }

        assert_eq!(
            "mpeg4-generic".parse::<RtpAudioCodec>().unwrap(),
            RtpAudioCodec::Mpeg4Generic
        );
        assert_eq!(
            "AAC".parse::<RtpAudioCodec>().unwrap(),
            RtpAudioCodec::Mpeg4Generic
        );
        assert_eq!(
            "Opus".parse::<RtpAudioCodec>().unwrap(),
            RtpAudioCodec::Opus
        );

        for vc in [
            RtpVideoCodec::H264,
            RtpVideoCodec::H265,
            RtpVideoCodec::H266,
            RtpVideoCodec::Vp8,
            RtpVideoCodec::Vp9,
            RtpVideoCodec::Av1,
        ] {
            #[cfg(feature = "media-types")]
            {
                let common = VideoCodecCommon::from(vc);
                assert_eq!(RtpVideoCodec::try_from(common).unwrap(), vc);
            }
            assert_eq!(
                vc.as_sdp_name().parse::<RtpCodec>().unwrap(),
                RtpCodec::Video(vc)
            );
        }

        for ac in [
            RtpAudioCodec::Mpeg4Generic,
            RtpAudioCodec::Opus,
            RtpAudioCodec::Mpa,
            RtpAudioCodec::Ac3,
            RtpAudioCodec::Pcmu,
            RtpAudioCodec::Pcma,
            RtpAudioCodec::G722,
        ] {
            #[cfg(feature = "media-types")]
            {
                let common = AudioCodecCommon::from(ac);
                assert_eq!(RtpAudioCodec::try_from(common).unwrap(), ac);
            }
            assert_eq!(
                ac.as_sdp_name().parse::<RtpCodec>().unwrap(),
                RtpCodec::Audio(ac)
            );
        }
    }
}
