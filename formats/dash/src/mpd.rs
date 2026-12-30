//! Top-level ISO/IEC 23009-1 MPEG-DASH Media Presentation Description (`MPD`) model.

use std::str::FromStr;

use bytes::Buf;
use wire_codec::{
    BitSpan, ByteReader, ByteWriter, InspectReport, InspectTextReader, NodeStatus, PlainTextReader,
    StructSchema, SyntaxDiagnostic, TextCursor, TextInspect, WireDecode, WireEncode, WireSchema,
};

use crate::{
    errors::{DashFormatError, DashFormatResult},
    parser,
    types::{IsoDuration, MpdType, Period, ServiceDescription, UtcTiming},
    writer,
};

pub(crate) const MPD_NAMESPACE: &str = "urn:mpeg:dash:schema:mpd:2011";

/// ISO/IEC 23009-1 ISO base media file format live profile (MPD@profiles).
pub const ISOFF_LIVE_PROFILE: &str = "urn:mpeg:dash:profile:isoff-live:2011";

/// Root MPEG-DASH Media Presentation Description (<MPD>) document.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "dash_mpd",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.3.1.2",
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD MPDtype"),
    reference(spec = media_standards::ISO_23009_1_2026, role = informative, clause = "3.1.27")
)]
#[wire_transient(
    xml_decl,
    domain = Text,
    direct_only,
    spec = media_standards::XML_10_FIFTH,
    syntax = "2.8",
    reference(spec = media_standards::XML_10_FIFTH, role = syntax, clause = "2.6"),
    doc = "XML declaration or processing instruction, including its delimiters."
)]
#[wire_transient(
    comment,
    domain = Text,
    direct_only,
    spec = media_standards::XML_10_FIFTH,
    syntax = "2.5",
    doc = "XML comment in the MPD document."
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized XML attribute on <MPD> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child XML element under <MPD> skipped and recorded verbatim."
)]
#[wire_scope(
    service_description,
    semantics = "Annex K.4.2.1",
    doc = "Parsed <ServiceDescription> element scope."
)]
#[wire_scope(
    utc_timing,
    semantics = "5.8.4.11",
    doc = "Parsed <UTCTiming> element scope."
)]
#[wire_scope(
    period,
    semantics = "5.3.2.2",
    reference(spec = media_standards::ISO_23009_1_2026, role = informative, clause = "3.1.37"),
    doc = "Parsed <Period> element scope."
)]
pub struct Mpd {
    /// Presentation delivery mode (MPD@type: static or dynamic).
    #[wire(
        values = MpdType,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD PresentationType"),
        note = "Optional; defaults to static when omitted."
    )]
    pub mpd_type: MpdType,
    /// Comma-separated list of DASH profile URNs/URIs (MPD@profiles).
    #[wire(domain = Text, note = "Required non-empty string.")]
    pub profiles: String,
    /// Hypothetical minimum initial buffer duration used with Representation@bandwidth (MPD@minBufferTime).
    #[wire(domain = Structure, note = "Required xs:duration.")]
    pub min_buffer_time: IsoDuration,
    /// Total duration of the Media Presentation (MPD@mediaPresentationDuration).
    #[wire(
        domain = Structure,
        note = "Optional xs:duration; required for static MPDs unless derived from Period durations."
    )]
    pub media_presentation_duration: Option<IsoDuration>,
    /// Anchor wall-clock UTC dateTime (xs:dateTime) for segment availability calculation (MPD@availabilityStartTime).
    #[wire(domain = Numeric, note = "Required for dynamic presentations; optional for static.")]
    pub availability_start_time: Option<String>,
    /// Wall-clock UTC dateTime (xs:dateTime) when this MPD instance was published (MPD@publishTime).
    #[wire(domain = Numeric, note = "Required for dynamic MPDs using MPD updates or chaining.")]
    pub publish_time: Option<String>,
    /// Minimum interval between MPD reload requests for dynamic presentations (MPD@minimumUpdatePeriod).
    #[wire(domain = Structure, note = "Optional xs:duration; omitted means the MPD will not be updated.")]
    pub minimum_update_period: Option<IsoDuration>,
    /// Guaranteed rolling availability window duration for dynamic presentations (MPD@timeShiftBufferDepth).
    #[wire(domain = Structure, note = "Optional xs:duration; omitted means infinite availability window.")]
    pub time_shift_buffer_depth: Option<IsoDuration>,
    /// Suggested delay behind the live edge for dynamic presentations (MPD@suggestedPresentationDelay).
    #[wire(domain = Structure, note = "Optional xs:duration; may be superseded by ServiceDescription/Latency.")]
    pub suggested_presentation_delay: Option<IsoDuration>,
    /// Document-level BaseURL used to resolve relative URLs (<BaseURL>).
    #[wire(domain = Text, semantics = "5.6")]
    pub base_url: Option<String>,
    /// Service description elements supplying client operational targets (<ServiceDescription>).
    #[wire(domain = Structure, semantics = "Annex K.4.2.1")]
    pub service_descriptions: Vec<ServiceDescription>,
    /// Wall-clock synchronization descriptors (<UTCTiming>).
    #[wire(domain = Structure, semantics = "5.8.4.11")]
    pub utc_timings: Vec<UtcTiming>,
    /// Ordered temporal intervals of the Media Presentation (<Period>).
    #[wire(domain = Structure, semantics = "5.3.2.2")]
    pub periods: Vec<Period>,
}

impl Mpd {
    pub fn parse(input: &str) -> DashFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }

    pub fn validate(&self) -> DashFormatResult<()> {
        writer::validate_mpd(self)
    }

    pub fn try_to_xml(&self) -> DashFormatResult<String> {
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

    fn inspect_text(text: &str) -> InspectReport<Self, Self::Error> {
        let mut cursor = InspectTextReader::new_root(Self::SCHEMA.root, text);
        let parsed = Self::decode_text(&mut cursor);
        let mut report = cursor.finish(parsed);
        if let Err(ref err) = report.parsed
            && report.tree.diagnostics.is_empty()
            && let Some(root) = report.tree.nodes.first_mut()
        {
            root.status = NodeStatus::Invalid;
            let root_id = root.id;
            let span = if root.span.effective_bits > 0 {
                root.span
            } else {
                BitSpan::from_byte_range(0, text.len())
            };
            report.tree.diagnostics.push(SyntaxDiagnostic {
                node_id: root_id,
                span,
                message: err.to_string(),
            });
        }
        report
    }
}

impl WireDecode for Mpd {
    type Error = DashFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.fork().read_utf8(reader.remaining())?;
        let mut cursor = PlainTextReader::new(&text);
        let result = Self::decode_text(&mut cursor);
        reader.advance(cursor.current_offset())?;
        result
    }
}

impl WireEncode for Mpd {
    type Error = DashFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        writer.transaction(|out| {
            writer::write_mpd(out, self)?;
            Ok(())
        })
    }
}
