//! Strongly-typed RFC 8216 / RFC 8216bis playlist data structures.

use crate::errors::{HlsFormatError, HlsFormatResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub length: u64,
    pub offset: Option<u64>,
}

impl ByteRange {
    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        if let Some((len_str, off_str)) = raw.split_once('@') {
            let length = len_str
                .parse::<u64>()
                .map_err(|e| HlsFormatError::InvalidNumber {
                    context: "BYTERANGE length",
                    detail: e.to_string(),
                })?;
            let offset = off_str
                .parse::<u64>()
                .map_err(|e| HlsFormatError::InvalidNumber {
                    context: "BYTERANGE offset",
                    detail: e.to_string(),
                })?;
            Ok(Self {
                length,
                offset: Some(offset),
            })
        } else {
            let length = raw
                .parse::<u64>()
                .map_err(|e| HlsFormatError::InvalidNumber {
                    context: "BYTERANGE length",
                    detail: e.to_string(),
                })?;
            Ok(Self {
                length,
                offset: None,
            })
        }
    }
}

impl std::fmt::Display for ByteRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.offset {
            Some(offset) => write!(f, "{}@{}", self.length, offset),
            None => write!(f, "{}", self.length),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        let (w, h) = raw
            .split_once('x')
            .or_else(|| raw.split_once('X'))
            .ok_or_else(|| HlsFormatError::InvalidAttribute {
                name: "RESOLUTION".to_owned(),
                detail: format!("expected WIDTHxHEIGHT, got `{raw}`"),
            })?;
        let width = w
            .parse::<u32>()
            .map_err(|e| HlsFormatError::InvalidNumber {
                context: "RESOLUTION width",
                detail: e.to_string(),
            })?;
        let height = h
            .parse::<u32>()
            .map_err(|e| HlsFormatError::InvalidNumber {
                context: "RESOLUTION height",
                detail: e.to_string(),
            })?;
        Ok(Self { width, height })
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistType {
    Event,
    Vod,
}

impl PlaylistType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Event => "EVENT",
            Self::Vod => "VOD",
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        match raw.trim() {
            "EVENT" => Ok(Self::Event),
            "VOD" => Ok(Self::Vod),
            other => Err(HlsFormatError::InvalidTag {
                tag: "#EXT-X-PLAYLIST-TYPE",
                detail: format!("expected EVENT or VOD, got `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Audio,
    Video,
    Subtitles,
    ClosedCaptions,
}

impl MediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "AUDIO",
            Self::Video => "VIDEO",
            Self::Subtitles => "SUBTITLES",
            Self::ClosedCaptions => "CLOSED-CAPTIONS",
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        match raw {
            "AUDIO" => Ok(Self::Audio),
            "VIDEO" => Ok(Self::Video),
            "SUBTITLES" => Ok(Self::Subtitles),
            "CLOSED-CAPTIONS" => Ok(Self::ClosedCaptions),
            other => Err(HlsFormatError::InvalidAttribute {
                name: "TYPE".to_owned(),
                detail: format!("unknown EXT-X-MEDIA TYPE `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRendition {
    pub media_type: MediaType,
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
    pub autoselect: bool,
    pub uri: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VariantStream {
    pub bandwidth: u64,
    pub average_bandwidth: Option<u64>,
    pub codecs: Option<String>,
    pub resolution: Option<Resolution>,
    pub frame_rate: Option<f64>,
    pub audio: Option<String>,
    pub uri: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ServerControl {
    pub can_block_reload: bool,
    pub part_hold_back: Option<f64>,
    pub hold_back: Option<f64>,
    pub can_skip_until: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PartInf {
    pub part_target: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitMap {
    pub uri: String,
    pub byte_range: Option<ByteRange>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PartialSegment {
    pub uri: String,
    pub duration: f64,
    pub independent: bool,
    pub byte_range: Option<ByteRange>,
    pub gap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreloadHintType {
    Part,
    Map,
}

impl PreloadHintType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Part => "PART",
            Self::Map => "MAP",
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        match raw {
            "PART" => Ok(Self::Part),
            "MAP" => Ok(Self::Map),
            other => Err(HlsFormatError::InvalidAttribute {
                name: "TYPE".to_owned(),
                detail: format!("unknown PRELOAD-HINT TYPE `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreloadHint {
    pub hint_type: PreloadHintType,
    pub uri: String,
    pub byte_range_start: Option<u64>,
    pub byte_range_length: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenditionReport {
    pub uri: String,
    pub last_msn: Option<u64>,
    pub last_part: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaSegment {
    pub sequence: u64,
    pub duration: f64,
    pub title: Option<String>,
    pub uri: String,
    pub byte_range: Option<ByteRange>,
    pub discontinuity: bool,
    pub program_date_time: Option<String>,
    pub init_map: Option<InitMap>,
    pub parts: Vec<PartialSegment>,
}
