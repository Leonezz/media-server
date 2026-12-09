use std::{fmt, str::FromStr};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};

use crate::{errors::RtpError, rtcp::payload_types::RtcpPayloadType};

/// RFC 6184 H.264 / AVC IANA RTP media subtype (`"H264"`).
pub const RTP_ENCODING_H264: &str = "H264";
/// RFC 7798 H.265 / HEVC canonical IANA RTP media subtype (`"H265"`).
pub const RTP_ENCODING_H265: &str = "H265";
/// Non-canonical HEVC SDP alias (`"HEVC"`) accepted from legacy endpoints.
pub const RTP_ENCODING_HEVC_ALIAS: &str = "HEVC";
/// RFC 7741 VP8 IANA RTP media subtype (`"VP8"`).
pub const RTP_ENCODING_VP8: &str = "VP8";
/// RFC 9628 VP9 IANA RTP media subtype (`"VP9"`).
pub const RTP_ENCODING_VP9: &str = "VP9";
/// AOMedia AV1 RTP media subtype (`"AV1"`).
pub const RTP_ENCODING_AV1: &str = "AV1";
/// RFC 7587 Opus IANA RTP media subtype (`"opus"`).
pub const RTP_ENCODING_OPUS: &str = "opus";
/// RFC 3640 MPEG-4 Elementary Streams IANA RTP media subtype (`"mpeg4-generic"`).
pub const RTP_ENCODING_MPEG4_GENERIC: &str = "mpeg4-generic";
/// Short AAC encoding alias (`"aac"`).
pub const RTP_ENCODING_AAC_ALIAS: &str = "aac";
/// RFC 4588 RTP Retransmission Payload Format IANA media subtype (`"rtx"`).
pub const RTP_ENCODING_RTX: &str = "rtx";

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
    Vp8,
    Vp9,
    Av1,
}

impl RtpVideoCodec {
    pub const fn as_sdp_name(self) -> &'static str {
        match self {
            Self::H264 => RTP_ENCODING_H264,
            Self::H265 => RTP_ENCODING_H265,
            Self::Vp8 => RTP_ENCODING_VP8,
            Self::Vp9 => RTP_ENCODING_VP9,
            Self::Av1 => RTP_ENCODING_AV1,
        }
    }

    pub const fn default_payload_type(self) -> u8 {
        match self {
            Self::H264 => rtp_payload_type::H264_VIDEO,
            Self::H265 => rtp_payload_type::HEVC_VIDEO,
            Self::Vp8 => rtp_payload_type::VP8_VIDEO,
            Self::Vp9 => rtp_payload_type::VP9_VIDEO,
            Self::Av1 => rtp_payload_type::AV1_VIDEO,
        }
    }

    pub const fn default_rtx_payload_type(self) -> u8 {
        self.default_payload_type() + 1
    }

    pub const fn clock_rate(self) -> u32 {
        90_000
    }

    #[inline]
    pub fn matches_encoding_name(self, encoding_name: &str) -> bool {
        Self::parse_str(encoding_name) == Some(self)
    }

    #[inline]
    const fn parse_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case(RTP_ENCODING_H264) {
            Some(Self::H264)
        } else if s.eq_ignore_ascii_case(RTP_ENCODING_H265)
            || s.eq_ignore_ascii_case(RTP_ENCODING_HEVC_ALIAS)
        {
            Some(Self::H265)
        } else if s.eq_ignore_ascii_case(RTP_ENCODING_VP8) {
            Some(Self::Vp8)
        } else if s.eq_ignore_ascii_case(RTP_ENCODING_VP9) {
            Some(Self::Vp9)
        } else if s.eq_ignore_ascii_case(RTP_ENCODING_AV1) {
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
        Self::parse_str(s.trim()).ok_or_else(|| RtpError::UnsupportedEncodingName(s.to_owned()))
    }
}

impl From<RtpVideoCodec> for VideoCodecCommon {
    fn from(codec: RtpVideoCodec) -> Self {
        match codec {
            RtpVideoCodec::H264 => Self::AVC,
            RtpVideoCodec::H265 => Self::HEVC,
            RtpVideoCodec::Vp8 => Self::VP8,
            RtpVideoCodec::Vp9 => Self::VP9,
            RtpVideoCodec::Av1 => Self::AV1,
        }
    }
}

impl TryFrom<VideoCodecCommon> for RtpVideoCodec {
    type Error = RtpError;

    fn try_from(codec: VideoCodecCommon) -> Result<Self, Self::Error> {
        match codec {
            VideoCodecCommon::AVC => Ok(Self::H264),
            VideoCodecCommon::HEVC => Ok(Self::H265),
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
}

impl RtpAudioCodec {
    pub const fn as_sdp_name(self) -> &'static str {
        match self {
            Self::Mpeg4Generic => RTP_ENCODING_MPEG4_GENERIC,
            Self::Opus => RTP_ENCODING_OPUS,
        }
    }

    pub const fn default_payload_type(self) -> u8 {
        match self {
            Self::Mpeg4Generic => rtp_payload_type::MGEP4_AUDIO,
            Self::Opus => rtp_payload_type::OPUS_AUDIO,
        }
    }

    pub const fn default_clock_rate(self) -> u32 {
        match self {
            Self::Mpeg4Generic => 1_000,
            Self::Opus => 48_000,
        }
    }

    #[inline]
    pub fn matches_encoding_name(self, encoding_name: &str) -> bool {
        Self::parse_str(encoding_name) == Some(self)
    }

    #[inline]
    const fn parse_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case(RTP_ENCODING_MPEG4_GENERIC)
            || s.eq_ignore_ascii_case(RTP_ENCODING_AAC_ALIAS)
        {
            Some(Self::Mpeg4Generic)
        } else if s.eq_ignore_ascii_case(RTP_ENCODING_OPUS) {
            Some(Self::Opus)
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
        Self::parse_str(s.trim()).ok_or_else(|| RtpError::UnsupportedEncodingName(s.to_owned()))
    }
}

impl From<RtpAudioCodec> for AudioCodecCommon {
    fn from(codec: RtpAudioCodec) -> Self {
        match codec {
            RtpAudioCodec::Mpeg4Generic => Self::AAC,
            RtpAudioCodec::Opus => Self::OPUS,
        }
    }
}

impl TryFrom<AudioCodecCommon> for RtpAudioCodec {
    type Error = RtpError;

    fn try_from(codec: AudioCodecCommon) -> Result<Self, Self::Error> {
        match codec {
            AudioCodecCommon::AAC => Ok(Self::Mpeg4Generic),
            AudioCodecCommon::OPUS => Ok(Self::Opus),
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
    pub const fn as_sdp_name(self) -> &'static str {
        match self {
            Self::Video(v) => v.as_sdp_name(),
            Self::Audio(a) => a.as_sdp_name(),
        }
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
        Err(RtpError::UnsupportedEncodingName(s.to_owned()))
    }
}

pub mod rtp_payload_type {
    use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};

    use super::{RtpAudioCodec, RtpCodec, RtpVideoCodec};

    pub const MGEP4_AUDIO: u8 = 97;
    pub const H264_VIDEO: u8 = 96;
    pub const VP8_VIDEO: u8 = 98;
    pub const VP9_VIDEO: u8 = 100;
    pub const HEVC_VIDEO: u8 = 104;
    pub const AV1_VIDEO: u8 = 106;
    pub const OPUS_AUDIO: u8 = 111;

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

    pub fn audio_get_rtp_encoding_name(codec: AudioCodecCommon) -> Option<&'static str> {
        RtpAudioCodec::try_from(codec)
            .ok()
            .map(RtpAudioCodec::as_sdp_name)
    }

    pub fn get_audio_rtp_payload_type(codec: AudioCodecCommon) -> Option<u8> {
        RtpAudioCodec::try_from(codec)
            .ok()
            .map(RtpAudioCodec::default_payload_type)
    }

    pub fn audio_get_rtp_clockrate(codec: AudioCodecCommon) -> Option<u64> {
        RtpAudioCodec::try_from(codec)
            .ok()
            .map(|c| u64::from(c.default_clock_rate()))
    }

    pub fn video_get_rtp_encoding_name(codec: VideoCodecCommon) -> Option<&'static str> {
        RtpVideoCodec::try_from(codec)
            .ok()
            .map(RtpVideoCodec::as_sdp_name)
    }

    pub fn get_video_rtp_payload_type(codec: VideoCodecCommon) -> Option<u8> {
        RtpVideoCodec::try_from(codec)
            .ok()
            .map(RtpVideoCodec::default_payload_type)
    }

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
            RtpVideoCodec::Vp8,
            RtpVideoCodec::Vp9,
            RtpVideoCodec::Av1,
        ] {
            let common = VideoCodecCommon::from(vc);
            assert_eq!(RtpVideoCodec::try_from(common).unwrap(), vc);
            assert_eq!(
                vc.as_sdp_name().parse::<RtpCodec>().unwrap(),
                RtpCodec::Video(vc)
            );
        }

        for ac in [RtpAudioCodec::Mpeg4Generic, RtpAudioCodec::Opus] {
            let common = AudioCodecCommon::from(ac);
            assert_eq!(RtpAudioCodec::try_from(common).unwrap(), ac);
            assert_eq!(
                ac.as_sdp_name().parse::<RtpCodec>().unwrap(),
                RtpCodec::Audio(ac)
            );
        }
    }
}
