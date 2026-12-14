//! Top-level ISO/IEC 23009-1 MPEG-DASH Media Presentation Description (`MPD`) model.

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
    errors::{DashFormatError, DashFormatResult},
    parser,
    types::{IsoDuration, MpdType, Period, ServiceDescription, UtcTiming},
    writer,
};

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "dash_mpd")]
#[wire_transient(xml_decl)]
#[wire_transient(comment)]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
#[wire_scope(service_description)]
#[wire_scope(utc_timing)]
#[wire_scope(period)]
pub struct Mpd {
    pub mpd_type: MpdType,
    pub profiles: String,
    pub min_buffer_time: IsoDuration,
    pub media_presentation_duration: Option<IsoDuration>,
    pub availability_start_time: Option<String>,
    pub publish_time: Option<String>,
    pub minimum_update_period: Option<IsoDuration>,
    pub time_shift_buffer_depth: Option<IsoDuration>,
    pub suggested_presentation_delay: Option<IsoDuration>,
    pub base_url: Option<String>,
    pub service_descriptions: Vec<ServiceDescription>,
    pub utc_timings: Vec<UtcTiming>,
    pub periods: Vec<Period>,
}

impl Mpd {
    pub fn parse(input: &str) -> DashFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }

    pub fn to_xml(&self) -> String {
        writer::render_mpd(self)
    }
}

impl FromStr for Mpd {
    type Err = DashFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TextInspect for Mpd {
    type Error = DashFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        parser::decode_mpd_cursor(cursor)
    }
}

impl WireDecode for Mpd {
    type Error = DashFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.read_utf8(reader.remaining())?;
        Self::parse(&text)
    }
}

impl fmt::Display for Mpd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_mpd(f, self)
    }
}

impl WireEncode for Mpd {
    type Error = DashFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write!(writer, "{self}")?;
        Ok(())
    }
}
