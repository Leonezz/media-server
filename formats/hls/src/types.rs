//! Strongly-typed RFC 8216 / RFC 8216bis playlist data structures.

use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    parser,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_byte_range")]
pub struct ByteRange {
    pub length: u64,
    pub offset: Option<u64>,
}

impl ByteRange {
    pub fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
    ) -> HlsFormatResult<Self> {
        if let Some((len_str, off_str)) = raw.split_once('@') {
            let length =
                c.parse_uint_str(Self::F.length, len_str, |e: std::num::ParseIntError| {
                    HlsFormatError::InvalidNumber {
                        context: "BYTERANGE length",
                        detail: e.to_string(),
                    }
                })?;
            let offset =
                c.parse_uint_str(Self::F.offset, off_str, |e: std::num::ParseIntError| {
                    HlsFormatError::InvalidNumber {
                        context: "BYTERANGE offset",
                        detail: e.to_string(),
                    }
                })?;
            Ok(Self {
                length,
                offset: Some(offset),
            })
        } else {
            let length = c.parse_uint_str(Self::F.length, raw, |e: std::num::ParseIntError| {
                HlsFormatError::InvalidNumber {
                    context: "BYTERANGE length",
                    detail: e.to_string(),
                }
            })?;
            Ok(Self {
                length,
                offset: None,
            })
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for ByteRange {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        Self::decode_from_cursor(cursor, raw)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_resolution")]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
    ) -> HlsFormatResult<Self> {
        let Some((w, h)) = raw.split_once('x').or_else(|| raw.split_once('X')) else {
            c.try_map_str::<(), _, _>(Self::F.width, raw, |s| {
                Err(HlsFormatError::InvalidAttribute {
                    name: "RESOLUTION".to_owned(),
                    detail: format!("expected WIDTHxHEIGHT, got `{s}`"),
                })
            })?;
            unreachable!()
        };
        let width = c.parse_uint_str(Self::F.width, w, |e: std::num::ParseIntError| {
            HlsFormatError::InvalidNumber {
                context: "RESOLUTION width",
                detail: e.to_string(),
            }
        })?;
        let height = c.parse_uint_str(Self::F.height, h, |e: std::num::ParseIntError| {
            HlsFormatError::InvalidNumber {
                context: "RESOLUTION height",
                detail: e.to_string(),
            }
        })?;
        Ok(Self { width, height })
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for Resolution {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        Self::decode_from_cursor(cursor, raw)
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum PlaylistType {
    #[inspect(label = "EVENT")]
    Event,
    #[inspect(label = "VOD")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum MediaType {
    #[inspect(label = "AUDIO")]
    Audio,
    #[inspect(label = "VIDEO")]
    Video,
    #[inspect(label = "SUBTITLES")]
    Subtitles,
    #[inspect(label = "CLOSED-CAPTIONS")]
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

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_media_rendition")]
#[wire_transient(unknown_attribute)]
pub struct MediaRendition {
    pub media_type: MediaType,
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
    pub autoselect: bool,
    pub uri: Option<String>,
}

impl TextInspect for MediaRendition {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-MEDIA:").unwrap_or(raw);
        parser::decode_media_rendition_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "hls_variant_stream")]
#[wire_transient(unknown_attribute)]
pub struct VariantStream {
    #[wire(unit = "bps")]
    pub bandwidth: u64,
    #[wire(unit = "bps")]
    pub average_bandwidth: Option<u64>,
    pub codecs: Option<String>,
    pub resolution: Option<Resolution>,
    #[wire(unit = "fps")]
    pub frame_rate: Option<f64>,
    pub audio: Option<String>,
    pub uri: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, WireSchema)]
#[wire(name = "hls_server_control")]
#[wire_transient(unknown_attribute)]
pub struct ServerControl {
    pub can_block_reload: bool,
    #[wire(unit = "s")]
    pub part_hold_back: Option<f64>,
    #[wire(unit = "s")]
    pub hold_back: Option<f64>,
    #[wire(unit = "s")]
    pub can_skip_until: Option<f64>,
}

impl TextInspect for ServerControl {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-SERVER-CONTROL:").unwrap_or(raw);
        parser::decode_server_control_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, WireSchema)]
#[wire(name = "hls_part_inf")]
#[wire_transient(unknown_attribute)]
pub struct PartInf {
    #[wire(unit = "s")]
    pub part_target: f64,
}

impl TextInspect for PartInf {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-PART-INF:").unwrap_or(raw);
        parser::decode_part_inf_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_init_map")]
#[wire_transient(unknown_attribute)]
pub struct InitMap {
    pub uri: String,
    pub byte_range: Option<ByteRange>,
}

impl TextInspect for InitMap {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-MAP:").unwrap_or(raw);
        parser::decode_init_map_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "hls_partial_segment")]
#[wire_transient(unknown_attribute)]
pub struct PartialSegment {
    pub uri: String,
    #[wire(unit = "s")]
    pub duration: f64,
    pub independent: bool,
    pub byte_range: Option<ByteRange>,
    pub gap: bool,
}

impl TextInspect for PartialSegment {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-PART:").unwrap_or(raw);
        parser::decode_part_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum PreloadHintType {
    #[inspect(label = "PART")]
    Part,
    #[inspect(label = "MAP")]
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

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_preload_hint")]
#[wire_transient(unknown_attribute)]
pub struct PreloadHint {
    pub hint_type: PreloadHintType,
    pub uri: String,
    pub byte_range_start: Option<u64>,
    pub byte_range_length: Option<u64>,
}

impl TextInspect for PreloadHint {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-PRELOAD-HINT:").unwrap_or(raw);
        parser::decode_preload_hint_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_rendition_report")]
#[wire_transient(unknown_attribute)]
pub struct RenditionReport {
    pub uri: String,
    pub last_msn: Option<u64>,
    pub last_part: Option<u32>,
}

impl TextInspect for RenditionReport {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-RENDITION-REPORT:").unwrap_or(raw);
        parser::decode_rendition_report_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_skip_info")]
#[wire_transient(unknown_attribute)]
pub struct SkipInfo {
    pub skipped_segments: u64,
    pub recently_removed_dateranges: Option<String>,
}

impl TextInspect for SkipInfo {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let attrs = raw.strip_prefix("#EXT-X-SKIP:").unwrap_or(raw);
        parser::decode_skip_info_cursor(cursor, attrs)
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "hls_media_segment")]
pub struct MediaSegment {
    pub sequence: u64,
    #[wire(unit = "s")]
    pub duration: f64,
    pub title: Option<String>,
    pub uri: String,
    pub byte_range: Option<ByteRange>,
    pub discontinuity: bool,
    pub program_date_time: Option<String>,
    pub init_map: Option<InitMap>,
    #[wire(rename = "partial_segment")]
    pub parts: Vec<PartialSegment>,
}
