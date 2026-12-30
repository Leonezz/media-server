//! IANA Media Types Registry (`https://www.iana.org/assignments/media-types/media-types.xhtml`).
//!
//! Per **RFC 4855** (*Media Type Registration of RTP Payload Formats*) and **RFC 9751**
//! (*Closing the RTP Payload Format Media Types IANA Registry*), the primary IANA Media Types
//! registry is also the sole authoritative registry for SDP `a=rtpmap` `<encoding-name>` media
//! subtypes (`audio/*`, `video/*`, `text/*`, `application/*`).

use std::{fmt, str::FromStr};

use wire_codec::{SpecRef, ValueInfo, ValueKey, ValueStatus};

use crate::errors::{IanaFormatError, IanaFormatResult};

/// Top-level media types registered in the IANA Media Types registry
/// (RFC 6838 §4.2, RFC 8081, RFC 9695).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaTopLevelType {
    Application,
    Audio,
    Font,
    Haptics,
    Image,
    Message,
    Model,
    Multipart,
    Text,
    Video,
}

impl MediaTopLevelType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Application => "application",
            Self::Audio => "audio",
            Self::Font => "font",
            Self::Haptics => "haptics",
            Self::Image => "image",
            Self::Message => "message",
            Self::Model => "model",
            Self::Multipart => "multipart",
            Self::Text => "text",
            Self::Video => "video",
        }
    }

    #[inline]
    pub const fn parse_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("application") {
            Some(Self::Application)
        } else if s.eq_ignore_ascii_case("audio") {
            Some(Self::Audio)
        } else if s.eq_ignore_ascii_case("font") {
            Some(Self::Font)
        } else if s.eq_ignore_ascii_case("haptics") {
            Some(Self::Haptics)
        } else if s.eq_ignore_ascii_case("image") {
            Some(Self::Image)
        } else if s.eq_ignore_ascii_case("message") {
            Some(Self::Message)
        } else if s.eq_ignore_ascii_case("model") {
            Some(Self::Model)
        } else if s.eq_ignore_ascii_case("multipart") {
            Some(Self::Multipart)
        } else if s.eq_ignore_ascii_case("text") {
            Some(Self::Text)
        } else if s.eq_ignore_ascii_case("video") {
            Some(Self::Video)
        } else {
            None
        }
    }
}

impl fmt::Display for MediaTopLevelType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MediaTopLevelType {
    type Err = IanaFormatError;

    fn from_str(s: &str) -> IanaFormatResult<Self> {
        Self::parse_str(s.trim()).ok_or_else(|| IanaFormatError::UnknownMediaTopLevelType(s.into()))
    }
}

/// Static registration descriptor for an IANA-registered media type (`type/subtype`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaTypeInfo {
    pub top_level: MediaTopLevelType,
    pub subtype: &'static str,
    pub mime_type: &'static str,
    /// Normative RTP timestamp clock rate (Hz) when fixed by the IANA RTP payload registration.
    pub rtp_clock_rate: Option<u32>,
    /// Normative RTP channel count (`<encoding-params>`) when fixed by the registration (e.g. `2` for `audio/opus`).
    pub rtp_channels: Option<u8>,
    pub refs: &'static [SpecRef],
}

pub trait MediaTypeStatic {
    const TOP_LEVEL: MediaTopLevelType;
    const SUBTYPE: &'static str;
    const MIME_TYPE: &'static str;
    const RTP_CLOCK_RATE: Option<u32>;
    const RTP_CHANNELS: Option<u8>;
    const REFS: &'static [SpecRef];
    const INFO: MediaTypeInfo;
}

macro_rules! define_media_types {
    ($(($ident:ident, $top_level:ident, $top_str:literal, $subtype:literal, $clock:expr, $channels:expr, $refs:expr)),* $(,)?) => {
        $(
            #[allow(non_camel_case_types)]
            pub struct $ident;

            impl fmt::Display for $ident {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(Self::MIME_TYPE)
                }
            }

            impl fmt::Debug for $ident {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.debug_struct(stringify!($ident))
                        .field("mime_type", &Self::MIME_TYPE)
                        .field("top_level", &Self::TOP_LEVEL)
                        .field("subtype", &Self::SUBTYPE)
                        .field("rtp_clock_rate", &Self::RTP_CLOCK_RATE)
                        .field("rtp_channels", &Self::RTP_CHANNELS)
                        .field("refs", &Self::REFS)
                        .finish()
                }
            }

            impl MediaTypeStatic for $ident {
                const TOP_LEVEL: MediaTopLevelType = MediaTopLevelType::$top_level;
                const SUBTYPE: &'static str = $subtype;
                const MIME_TYPE: &'static str = concat!($top_str, "/", $subtype);
                const RTP_CLOCK_RATE: Option<u32> = $clock;
                const RTP_CHANNELS: Option<u8> = $channels;
                const REFS: &'static [SpecRef] = $refs;
                const INFO: MediaTypeInfo = MediaTypeInfo {
                    top_level: Self::TOP_LEVEL,
                    subtype: Self::SUBTYPE,
                    mime_type: Self::MIME_TYPE,
                    rtp_clock_rate: Self::RTP_CLOCK_RATE,
                    rtp_channels: Self::RTP_CHANNELS,
                    refs: Self::REFS,
                };
            }
        )*

        pub const REGISTERED_MEDIA_TYPES: &[MediaTypeInfo] = &[
            $(
                <$ident as MediaTypeStatic>::INFO,
            )*
        ];
    };
}

define_media_types!(
    // File media types. These registrations do not specify an RTP clock.
    (
        VIDEO_MP4,
        Video,
        "video",
        "mp4",
        None,
        None,
        refs!(RFC4337 => "3.1")
    ),
    (
        AUDIO_MP4,
        Audio,
        "audio",
        "mp4",
        None,
        None,
        refs!(RFC4337 => "3.2")
    ),
    (
        APPLICATION_MP4,
        Application,
        "application",
        "mp4",
        None,
        None,
        refs!(RFC4337 => "3.3")
    ),
    // Signaling & Session Description Media Types
    (
        APPLICATION_SDP,
        Application,
        "application",
        "sdp",
        None,
        None,
        refs!(RFC8866)
    ),
    (
        APPLICATION_TRICKLE_ICE_SDPFRAG,
        Application,
        "application",
        "trickle-ice-sdpfrag",
        None,
        None,
        refs!(RFC8840)
    ),
    // Video RTP Payload Format Media Types
    (
        VIDEO_H264,
        Video,
        "video",
        "H264",
        Some(90_000),
        None,
        refs!(RFC6184)
    ),
    (
        VIDEO_H265,
        Video,
        "video",
        "H265",
        Some(90_000),
        None,
        refs!(RFC7798)
    ),
    (
        VIDEO_H266,
        Video,
        "video",
        "H266",
        Some(90_000),
        None,
        refs!(RFC9328 => "7.1")
    ),
    (
        VIDEO_VP8,
        Video,
        "video",
        "VP8",
        Some(90_000),
        None,
        refs!(RFC7741)
    ),
    (
        VIDEO_VP9,
        Video,
        "video",
        "VP9",
        Some(90_000),
        None,
        refs!(RFC9628)
    ),
    (
        VIDEO_AV1,
        Video,
        "video",
        "AV1",
        Some(90_000),
        None,
        refs!(AV1_RTP => "7.1")
    ),
    (
        VIDEO_MP2P,
        Video,
        "video",
        "MP2P",
        Some(90_000),
        None,
        refs!(RFC3555)
    ),
    (VIDEO_RTX, Video, "video", "rtx", None, None, refs!(RFC4588)),
    (VIDEO_RED, Video, "video", "red", None, None, refs!(RFC2198)),
    (
        VIDEO_ULPFEC,
        Video,
        "video",
        "ulpfec",
        None,
        None,
        refs!(RFC5109)
    ),
    (
        VIDEO_MP2T,
        Video,
        "video",
        "MP2T",
        Some(90_000),
        None,
        refs!(RFC2250, RFC3555)
    ),
    (
        VIDEO_FLEXFEC,
        Video,
        "video",
        "flexfec-03",
        None,
        None,
        refs!(RFC8627)
    ),
    // Audio RTP Payload Format Media Types
    (
        AUDIO_MPA,
        Audio,
        "audio",
        "MPA",
        Some(90_000),
        None,
        refs!(RFC2250, RFC3551)
    ),
    (AUDIO_AC3, Audio, "audio", "ac3", None, None, refs!(RFC4184)),
    (
        AUDIO_OPUS,
        Audio,
        "audio",
        "opus",
        Some(48_000),
        Some(2),
        refs!(RFC7587)
    ),
    (
        AUDIO_MPEG4_GENERIC,
        Audio,
        "audio",
        "mpeg4-generic",
        None,
        None,
        refs!(RFC3640)
    ),
    (
        AUDIO_PCMU,
        Audio,
        "audio",
        "PCMU",
        Some(8_000),
        Some(1),
        refs!(RFC4856)
    ),
    (
        AUDIO_PCMA,
        Audio,
        "audio",
        "PCMA",
        Some(8_000),
        Some(1),
        refs!(RFC4856)
    ),
    (
        AUDIO_G722,
        Audio,
        "audio",
        "G722",
        Some(8_000),
        Some(1),
        refs!(RFC4856)
    ),
    (
        AUDIO_TELEPHONE_EVENT,
        Audio,
        "audio",
        "telephone-event",
        None,
        None,
        refs!(RFC4733)
    ),
    (AUDIO_RTX, Audio, "audio", "rtx", None, None, refs!(RFC4588)),
    (AUDIO_RED, Audio, "audio", "red", None, None, refs!(RFC2198)),
    (
        AUDIO_ULPFEC,
        Audio,
        "audio",
        "ulpfec",
        None,
        None,
        refs!(RFC5109)
    ),
    (
        AUDIO_FLEXFEC,
        Audio,
        "audio",
        "flexfec-03",
        None,
        None,
        refs!(RFC8627)
    ),
);

inspect_registry!(
    MediaTypeInfo,
    "iana.media_type",
    IANA_MEDIA_TYPES,
    REGISTERED_MEDIA_TYPES,
    ascii_case_insensitive, // RFC 6838 §4.2 applies to both the type and subtype.
    |row| ValueInfo {
        key: ValueKey::Text(row.mime_type),
        label: row.mime_type,
        summary: None,
        status: ValueStatus::Assigned,
        refs: row.refs,
    }
);

/// RFC 8866 §10: `application/sdp` MIME media type.
pub const MIME_APPLICATION_SDP: &str = APPLICATION_SDP::MIME_TYPE;
/// RFC 8840 §9: `application/trickle-ice-sdpfrag` MIME media type.
pub const MIME_APPLICATION_TRICKLE_ICE_SDPFRAG: &str = APPLICATION_TRICKLE_ICE_SDPFRAG::MIME_TYPE;

/// RFC 6184 §8.1: `video/H264` IANA media subtype (`"H264"`).
pub const SUBTYPE_H264: &str = VIDEO_H264::SUBTYPE;
/// RFC 7798 §7.1: `video/H265` IANA media subtype (`"H265"`).
pub const SUBTYPE_H265: &str = VIDEO_H265::SUBTYPE;
/// RFC 9328 §7.1: `video/H266` IANA media subtype.
pub const SUBTYPE_H266: &str = VIDEO_H266::SUBTYPE;
/// RFC 7741 §7.1: `video/VP8` IANA media subtype (`"VP8"`).
pub const SUBTYPE_VP8: &str = VIDEO_VP8::SUBTYPE;
/// RFC 9628 §7.1: `video/VP9` IANA media subtype (`"VP9"`).
pub const SUBTYPE_VP9: &str = VIDEO_VP9::SUBTYPE;
/// IANA `video/AV1` media subtype (`"AV1"`).
pub const SUBTYPE_AV1: &str = VIDEO_AV1::SUBTYPE;
/// RFC 7587 §7.1: `audio/opus` IANA media subtype (`"opus"`).
pub const SUBTYPE_OPUS: &str = AUDIO_OPUS::SUBTYPE;
/// RFC 2250 MPEG-1/2 audio elementary streams.
pub const SUBTYPE_MPA: &str = AUDIO_MPA::SUBTYPE;
/// RFC 4184 AC-3 (E-AC-3 uses a different payload format).
pub const SUBTYPE_AC3: &str = AUDIO_AC3::SUBTYPE;
/// RFC 3640 §4.1: `audio/mpeg4-generic` IANA media subtype (`"mpeg4-generic"`).
pub const SUBTYPE_MPEG4_GENERIC: &str = AUDIO_MPEG4_GENERIC::SUBTYPE;
/// RFC 4856 §2.1.10: `audio/PCMU` IANA media subtype (`"PCMU"`).
pub const SUBTYPE_PCMU: &str = AUDIO_PCMU::SUBTYPE;
/// RFC 4856 §2.1.9: `audio/PCMA` IANA media subtype (`"PCMA"`).
pub const SUBTYPE_PCMA: &str = AUDIO_PCMA::SUBTYPE;
/// RFC 4856 §2.1.4: `audio/G722` IANA media subtype (`"G722"`).
pub const SUBTYPE_G722: &str = AUDIO_G722::SUBTYPE;
/// RFC 3555 §4.2.11: `video/MP2P` IANA media subtype (`"MP2P"`).
pub const SUBTYPE_MP2P: &str = VIDEO_MP2P::SUBTYPE;
/// RFC 4733 §7: `audio/telephone-event` IANA media subtype (`"telephone-event"`).
pub const SUBTYPE_TELEPHONE_EVENT: &str = AUDIO_TELEPHONE_EVENT::SUBTYPE;
/// RFC 4588 §8: `video/rtx` & `audio/rtx` IANA media subtype (`"rtx"`).
pub const SUBTYPE_RTX: &str = VIDEO_RTX::SUBTYPE;
/// RFC 2198 §7: `video/red` & `audio/red` IANA media subtype (`"red"`).
pub const SUBTYPE_RED: &str = VIDEO_RED::SUBTYPE;
/// RFC 5109 §14: `video/ulpfec` & `audio/ulpfec` IANA media subtype (`"ulpfec"`).
pub const SUBTYPE_ULPFEC: &str = VIDEO_ULPFEC::SUBTYPE;
/// RFC 2250 / RFC 3555: `video/MP2T` IANA media subtype (`"MP2T"`).
pub const SUBTYPE_MP2T: &str = VIDEO_MP2T::SUBTYPE;
/// RFC 8627 §5.1: `video/flexfec-03` & `audio/flexfec-03` media subtype (`"flexfec-03"`).
pub const SUBTYPE_FLEXFEC: &str = VIDEO_FLEXFEC::SUBTYPE;

/// Strip optional `; parameter=value` suffixes from an HTTP/RTSP `Content-Type` header value
/// (RFC 9110 §8.3.1) and trim surrounding ASCII whitespace.
#[inline]
pub fn strip_mime_parameters(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or("").trim()
}

/// Zero-allocation ASCII case-insensitive comparison of a `Content-Type` header against an
/// expected `type/subtype` MIME string (ignoring optional parameters such as `; charset=utf-8`).
#[inline]
pub fn mime_matches(content_type: &str, expected_mime: &str) -> bool {
    strip_mime_parameters(content_type).eq_ignore_ascii_case(expected_mime)
}

/// Look up a registered [`MediaTypeInfo`] by full `type/subtype` (ignoring `;`-parameters,
/// ASCII case-insensitive per RFC 6838 §4.2).
pub fn from_mime_type(content_type: &str) -> Option<&'static MediaTypeInfo> {
    let bare = strip_mime_parameters(content_type);
    REGISTERED_MEDIA_TYPES
        .iter()
        .find(|info| info.mime_type.eq_ignore_ascii_case(bare))
}

/// Look up a registered [`MediaTypeInfo`] by [`MediaTopLevelType`] and subtype name
/// (ASCII case-insensitive per RFC 4855 §2 / RFC 6838 §4.2).
pub fn from_type_and_subtype(
    top_level: MediaTopLevelType,
    subtype: &str,
) -> Option<&'static MediaTypeInfo> {
    let trimmed = subtype.trim();
    REGISTERED_MEDIA_TYPES
        .iter()
        .find(|info| info.top_level == top_level && info.subtype.eq_ignore_ascii_case(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_iana_media_types_lookup_and_matching() {
        for ty in [VIDEO_MP4::INFO, AUDIO_MP4::INFO, APPLICATION_MP4::INFO] {
            assert_eq!(from_mime_type(ty.mime_type), Some(&ty));
            assert_eq!(ty.rtp_clock_rate, None);
        }
        assert_eq!(
            from_mime_type("application/sdp; charset=utf-8").map(|i| i.mime_type),
            Some(MIME_APPLICATION_SDP)
        );
        assert!(mime_matches(
            "Application/Trickle-ICE-Sdpfrag; version=1",
            MIME_APPLICATION_TRICKLE_ICE_SDPFRAG
        ));
        assert_eq!(
            from_type_and_subtype(MediaTopLevelType::Video, "h265"),
            Some(&VIDEO_H265::INFO)
        );
        assert_eq!(
            from_type_and_subtype(MediaTopLevelType::Video, "h266"),
            Some(&VIDEO_H266::INFO)
        );
        assert_eq!(VIDEO_H266::RTP_CLOCK_RATE, Some(90_000));
        assert_eq!(VIDEO_H266::MIME_TYPE, "video/H266");
        assert!(from_type_and_subtype(MediaTopLevelType::Video, "VVC").is_none());
        // "HEVC" is NOT an IANA-registered media subtype; RFC 7798 §7.1 registers only "H265".
        assert!(from_type_and_subtype(MediaTopLevelType::Video, "HEVC").is_none());
        assert_eq!(
            from_type_and_subtype(MediaTopLevelType::Video, "av1").and_then(|i| i.rtp_clock_rate),
            Some(90_000)
        );
        assert_eq!(
            from_type_and_subtype(MediaTopLevelType::Audio, "OPUS").and_then(|i| i.rtp_channels),
            Some(2)
        );
    }

    #[test]
    fn test_media_top_level_type_roundtrip() {
        for top in [
            MediaTopLevelType::Application,
            MediaTopLevelType::Audio,
            MediaTopLevelType::Font,
            MediaTopLevelType::Haptics,
            MediaTopLevelType::Image,
            MediaTopLevelType::Message,
            MediaTopLevelType::Model,
            MediaTopLevelType::Multipart,
            MediaTopLevelType::Text,
            MediaTopLevelType::Video,
        ] {
            assert_eq!(top.as_str().parse::<MediaTopLevelType>().unwrap(), top);
            assert_eq!(
                top.as_str()
                    .to_ascii_uppercase()
                    .parse::<MediaTopLevelType>()
                    .unwrap(),
                top
            );
        }
    }
}
