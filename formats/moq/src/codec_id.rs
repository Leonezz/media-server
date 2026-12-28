use std::{fmt, str::FromStr};

use codec_av1::av1c::Av01CodecStringParams;
use codec_hevc::ptl::HevcProfileTierLevel;
use codec_vp9::config::{Vp09CodecStringParams, VpLevelPolicy};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wire_codec::TextInspectWith;

/// Strongly-typed RFC 6381 / W3C WebCodecs codec registry string used in MSF catalogs and LOC `CODEC_STRING`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WebCodecsCodec {
    /// H.264 length-prefixed AVCC sample (`avc1.PPCCLL`, requires out-of-band `AvcDecoderConfigurationRecord`).
    Avc1 {
        profile_idc: u8,
        constraint_flags: u8,
        level_idc: u8,
    },
    /// H.264 in-band parameter set stream (`avc3.PPCCLL`, SPS/PPS carried in-band).
    Avc3 {
        profile_idc: u8,
        constraint_flags: u8,
        level_idc: u8,
    },
    /// HEVC out-of-band config (`hvc1.<params>`).
    Hvc1(HevcProfileTierLevel),
    /// HEVC in-band config (`hev1.<params>`).
    Hev1(HevcProfileTierLevel),
    /// VP8 (`vp8`).
    Vp8,
    /// VP9 (`vp09.<params>`).
    Vp09(Vp09CodecStringParams),
    /// AV1 (`av01.<params>`).
    Av01(Av01CodecStringParams),
    /// MPEG-4 Audio / AAC (`mp4a.<oti_hex>[.<aot_decimal>]`, e.g. `mp4a.40.2` for AAC-LC).
    Mp4a {
        object_type_indication: u8,
        audio_object_type: Option<u8>,
    },
    /// Opus (`opus`).
    Opus,
    /// FLAC (`flac`).
    Flac,
    /// Uncompressed PCM (`pcm`).
    Pcm,
    /// Forward-compatible custom or future codec identifier.
    Custom(String),
}

impl WebCodecsCodec {
    pub const fn aac_lc() -> Self {
        Self::Mp4a {
            object_type_indication: 0x40,
            audio_object_type: Some(2),
        }
    }

    pub const fn is_h264(&self) -> bool {
        matches!(self, Self::Avc1 { .. } | Self::Avc3 { .. })
    }

    pub const fn is_hevc(&self) -> bool {
        matches!(self, Self::Hvc1(_) | Self::Hev1(_))
    }

    pub const fn is_hev1_inband(&self) -> bool {
        matches!(self, Self::Hev1(_))
    }

    pub const fn is_video(&self) -> bool {
        matches!(
            self,
            Self::Avc1 { .. }
                | Self::Avc3 { .. }
                | Self::Hvc1(_)
                | Self::Hev1(_)
                | Self::Vp8
                | Self::Vp09(_)
                | Self::Av01(_)
        )
    }

    pub fn is_audio(&self) -> bool {
        match self {
            Self::Opus | Self::Mp4a { .. } | Self::Flac | Self::Pcm => true,
            Self::Custom(id) => ["mp3", ".mp3", "ac-3", "ec-3"]
                .iter()
                .any(|name| id.eq_ignore_ascii_case(name)),
            _ => false,
        }
    }

    pub const fn is_avc3_inband(&self) -> bool {
        matches!(self, Self::Avc3 { .. })
    }
}

impl fmt::Display for WebCodecsCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Avc1 {
                profile_idc,
                constraint_flags,
                level_idc,
            } => write!(
                f,
                "avc1.{profile_idc:02x}{constraint_flags:02x}{level_idc:02x}"
            ),
            Self::Avc3 {
                profile_idc,
                constraint_flags,
                level_idc,
            } => write!(
                f,
                "avc3.{profile_idc:02x}{constraint_flags:02x}{level_idc:02x}"
            ),
            Self::Hvc1(ptl) => write!(f, "hvc1.{ptl}"),
            Self::Hev1(ptl) => write!(f, "hev1.{ptl}"),
            Self::Vp8 => write!(f, "vp8"),
            Self::Vp09(params) => write!(f, "vp09.{params}"),
            Self::Av01(params) => write!(f, "av01.{params}"),
            Self::Mp4a {
                object_type_indication,
                audio_object_type: Some(aot),
            } => write!(f, "mp4a.{object_type_indication:02x}.{aot}"),
            Self::Mp4a {
                object_type_indication,
                audio_object_type: None,
            } => write!(f, "mp4a.{object_type_indication:02x}"),
            Self::Opus => write!(f, "opus"),
            Self::Flac => write!(f, "flac"),
            Self::Pcm => write!(f, "pcm"),
            Self::Custom(s) => write!(f, "{s}"),
        }
    }
}

fn parse_avc_hex_suffix(hex6: &str) -> Option<(u8, u8, u8)> {
    if hex6.len() != 6 || !hex6.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let profile = u8::from_str_radix(&hex6[0..2], 16).ok()?;
    let constraint = u8::from_str_radix(&hex6[2..4], 16).ok()?;
    let level = u8::from_str_radix(&hex6[4..6], 16).ok()?;
    Some((profile, constraint, level))
}

impl FromStr for WebCodecsCodec {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("opus") {
            return Ok(Self::Opus);
        }
        if trimmed.eq_ignore_ascii_case("vp8") {
            return Ok(Self::Vp8);
        }
        if trimmed.eq_ignore_ascii_case("flac") {
            return Ok(Self::Flac);
        }
        if trimmed.eq_ignore_ascii_case("pcm") {
            return Ok(Self::Pcm);
        }
        if let Some(rest) = trimmed.strip_prefix("avc1.")
            && let Some((profile_idc, constraint_flags, level_idc)) = parse_avc_hex_suffix(rest)
        {
            return Ok(Self::Avc1 {
                profile_idc,
                constraint_flags,
                level_idc,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("avc3.")
            && let Some((profile_idc, constraint_flags, level_idc)) = parse_avc_hex_suffix(rest)
        {
            return Ok(Self::Avc3 {
                profile_idc,
                constraint_flags,
                level_idc,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("hvc1.")
            && let Ok(ptl) = rest.parse::<HevcProfileTierLevel>()
        {
            return Ok(Self::Hvc1(ptl));
        }
        if let Some(rest) = trimmed.strip_prefix("hev1.")
            && let Ok(ptl) = rest.parse::<HevcProfileTierLevel>()
        {
            return Ok(Self::Hev1(ptl));
        }
        if let Some(rest) = trimmed.strip_prefix("vp09.")
            && let Ok(params) =
                Vp09CodecStringParams::parse_text_with(rest, VpLevelPolicy::AllowV1_0Undefined)
        {
            return Ok(Self::Vp09(params));
        }
        if let Some(rest) = trimmed.strip_prefix("av01.")
            && let Ok(params) = rest.parse::<Av01CodecStringParams>()
        {
            return Ok(Self::Av01(params));
        }
        if let Some(rest) = trimmed.strip_prefix("mp4a.") {
            if let Some((oti_s, aot_s)) = rest.split_once('.') {
                if let (Ok(oti), Ok(aot)) = (u8::from_str_radix(oti_s, 16), aot_s.parse::<u8>()) {
                    return Ok(Self::Mp4a {
                        object_type_indication: oti,
                        audio_object_type: Some(aot),
                    });
                }
            } else if let Ok(oti) = u8::from_str_radix(rest, 16) {
                return Ok(Self::Mp4a {
                    object_type_indication: oti,
                    audio_object_type: None,
                });
            }
        }
        Ok(Self::Custom(trimmed.to_owned()))
    }
}

impl Serialize for WebCodecsCodec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for WebCodecsCodec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::from_str(&s).unwrap())
    }
}
