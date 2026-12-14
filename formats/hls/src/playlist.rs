//! Top-level Master & Media playlist models for HLS and LL-HLS.

use std::{
    fmt::{self, Write as _},
    str::FromStr,
};

use bytes::Buf;
use wire_codec::{
    ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect, WireDecode, WireEncode,
    WireSchema,
};

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    parser,
    types::{
        InitMap, MediaRendition, MediaSegment, PartInf, PartialSegment, PlaylistType, PreloadHint,
        RenditionReport, ServerControl, VariantStream,
    },
    writer,
};

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "hls_master_playlist")]
pub struct MasterPlaylist {
    pub version: Option<u8>,
    pub independent_segments: bool,
    pub media: Vec<MediaRendition>,
    pub variants: Vec<VariantStream>,
}

impl MasterPlaylist {
    pub fn validate(&self) -> HlsFormatResult<()> {
        writer::validate_master_playlist(self)
    }

    pub fn try_to_m3u8(&self) -> HlsFormatResult<String> {
        self.validate()?;
        Ok(writer::render_master_playlist(self))
    }

    pub fn to_m3u8(&self) -> String {
        writer::render_master_playlist(self)
    }
}

impl fmt::Display for MasterPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_master_playlist(f, self)
    }
}

impl WireEncode for MasterPlaylist {
    type Error = HlsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        write!(writer, "{self}")?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "hls_media_playlist")]
pub struct MediaPlaylist {
    pub version: Option<u8>,
    #[wire(unit = "s")]
    pub target_duration: u64,
    pub media_sequence: u64,
    pub discontinuity_sequence: Option<u64>,
    pub playlist_type: Option<PlaylistType>,
    pub independent_segments: bool,
    pub server_control: Option<ServerControl>,
    pub part_inf: Option<PartInf>,
    pub init_map: Option<InitMap>,
    pub segments: Vec<MediaSegment>,
    /// Partial segments belonging to the currently active (incomplete) segment
    /// following the last completed [`MediaSegment`].
    pub trailing_parts: Vec<PartialSegment>,
    pub preload_hints: Vec<PreloadHint>,
    pub rendition_reports: Vec<RenditionReport>,
    pub end_list: bool,
}

impl MediaPlaylist {
    pub fn validate(&self) -> HlsFormatResult<()> {
        writer::validate_media_playlist(self)
    }

    pub fn try_to_m3u8(&self) -> HlsFormatResult<String> {
        self.validate()?;
        Ok(writer::render_media_playlist(self))
    }

    pub fn to_m3u8(&self) -> String {
        writer::render_media_playlist(self)
    }
}

impl fmt::Display for MediaPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_media_playlist(f, self)
    }
}

impl WireEncode for MediaPlaylist {
    type Error = HlsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        write!(writer, "{self}")?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "hls_playlist")]
#[wire_transient(header)]
#[wire_transient(version)]
#[wire_transient(target_duration, unit = "s")]
#[wire_transient(media_sequence)]
#[wire_transient(discontinuity_sequence)]
#[wire_transient(playlist_type)]
#[wire_transient(independent_segments)]
#[wire_transient(discontinuity)]
#[wire_transient(program_date_time)]
#[wire_transient(end_list)]
#[wire_transient(comment)]
#[wire_transient(tag)]
#[wire_scope(media_rendition)]
#[wire_scope(variant)]
#[wire_scope(server_control)]
#[wire_scope(part_inf)]
#[wire_scope(init_map)]
#[wire_scope(byte_range)]
#[wire_scope(partial_segment)]
#[wire_scope(segment)]
#[wire_scope(preload_hint)]
#[wire_scope(rendition_report)]
pub enum HlsPlaylist {
    Master(MasterPlaylist),
    Media(MediaPlaylist),
}

impl HlsPlaylist {
    pub fn parse(input: &str) -> HlsFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }

    pub fn validate(&self) -> HlsFormatResult<()> {
        match self {
            Self::Master(master) => master.validate(),
            Self::Media(media) => media.validate(),
        }
    }

    pub fn try_to_m3u8(&self) -> HlsFormatResult<String> {
        self.validate()?;
        Ok(writer::render_playlist(self))
    }

    pub fn to_m3u8(&self) -> String {
        writer::render_playlist(self)
    }
}

impl FromStr for HlsPlaylist {
    type Err = HlsFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TextInspect for HlsPlaylist {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        parser::decode_playlist_cursor(cursor)
    }
}

impl WireDecode for HlsPlaylist {
    type Error = HlsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.read_utf8(reader.remaining())?;
        Self::parse(&text)
    }
}

impl fmt::Display for HlsPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_playlist(f, self)
    }
}

impl WireEncode for HlsPlaylist {
    type Error = HlsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        write!(writer, "{self}")?;
        Ok(())
    }
}
