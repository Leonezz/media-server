//! Strongly-typed ISO/IEC 23009-1 MPEG-DASH & LL-DASH MPD data structures.

use std::{borrow::Cow, collections::BTreeSet, fmt, str::FromStr};

use iana_formats::media_types::{MediaTopLevelType, MediaTypeInfo};
use wire_codec::{
    InspectLabel, InspectValues, RefRole, SpecRef, StructSchema, TextCursor, TextInspect,
    ValueInfo, ValueKey, ValueStatus, ValueTable, WireSchema,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{DashFormatError, DashFormatResult, DurationError, NumberError, TemplateError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "dash.mpd_type",
    spec = media_standards::ISO_23009_1_2026,
    clause = "5.3.1.2"
)]
pub enum MpdType {
    /// On-demand presentation whose segments are all available between availabilityStartTime and availabilityEndTime.
    #[inspect(value = "static", label = "static")]
    Static,
    /// Live or updating presentation whose segments become available over time.
    #[inspect(value = "dynamic", label = "dynamic")]
    Dynamic,
}

impl MpdType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Dynamic => "dynamic",
        }
    }

    /// PresentationType restricts xs:string, preserving whitespace after
    /// XML attribute normalization (DASH-MPD.xsd, sixth edition).
    pub fn parse(raw: &str) -> DashFormatResult<Self> {
        match raw {
            "static" => Ok(Self::Static),
            "dynamic" => Ok(Self::Dynamic),
            _ => Err(DashFormatError::InvalidAttribute {
                name: "type",
                detail: "expected static or dynamic",
                byte_offset: None,
            }),
        }
    }
}

/// AdaptationSet content type, retaining extensions and the multiplexed-stream hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentType {
    Video,
    Audio,
    Text,
    Muxed,
    Other(String),
}

// The XSD enumerates a subset of IANA top-level types. It includes types
// preserved in Other, but does not assign a code to the "muxed" hint.
wire_codec::value_table! {
    ContentTypeValues, "dash.content_type", media_standards::DASH_MPD_XSD_6, "XSD RFC6838ContentTypeType",
    [
        (Text(MediaTopLevelType::Application.as_str()), Assigned, "application", "Application media content."),
        (Text(MediaTopLevelType::Audio.as_str()), Assigned, "audio", "Audio media content."),
        (Text(MediaTopLevelType::Font.as_str()), Assigned, "font", "Font resources."),
        (Text(MediaTopLevelType::Image.as_str()), Assigned, "image", "Image media content."),
        (Text(MediaTopLevelType::Text.as_str()), Assigned, "text", "Text media content."),
        (Text(MediaTopLevelType::Video.as_str()), Assigned, "video", "Video media content."),
    ]
}

impl InspectValues for ContentType {
    const TABLE: &'static ValueTable = ContentTypeValues::TABLE;
}

impl InspectLabel for ContentType {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup_text(self.as_str())
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed(match self {
            Self::Muxed => "muxed",
            _ => self.value_info().map_or("Other", |entry| entry.label),
        }))
    }
}

impl ContentType {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Text => "text",
            Self::Muxed => "muxed",
            Self::Other(s) => s.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "video" => Self::Video,
            "audio" => Self::Audio,
            "text" => Self::Text,
            "muxed" => Self::Muxed,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Non-negative XML Schema xs:duration (`P[nY][nM][nD][T[nH][nM][n[.n]S]]`) used by MPD timing attributes.
#[derive(Debug, Clone, Copy, Default, PartialEq, WireSchema)]
#[wire(
    name = "dash_iso_duration",
    spec = media_standards::XSD_DATATYPES_10,
    syntax = "3.2.6.1",
    reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.2.2")
)]
#[wire_transient(
    calendar_duration,
    domain = Contextual,
    doc = "Duration with year or month components. Its length in seconds depends on the calendar start date."
)]
pub struct IsoDuration {
    /// Elapsed time in seconds for a duration made up of days, hours, minutes and seconds.
    #[wire(domain = Numeric, unit = "s")]
    seconds: f64,
    #[wire(skip)]
    months: u64,
}

impl InspectLabel for IsoDuration {}

impl IsoDuration {
    pub fn try_from_secs_f64(seconds: f64) -> DashFormatResult<Self> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(DurationError::OutOfRange).ctx(DashFormatError::InvalidDuration, |error| {
                frame!("dash.duration").with_reason(error.diagnostic())
            });
        }
        Ok(Self {
            seconds: if seconds == 0.0 { 0.0 } else { seconds },
            months: 0,
        })
    }

    pub fn from_millis(ms: u64) -> Self {
        Self {
            seconds: (ms as f64) / 1000.0,
            months: 0,
        }
    }

    /// Fixed elapsed time, available without a start date only for day/time durations.
    pub fn as_secs_f64(self) -> Option<f64> {
        (self.months == 0).then_some(self.seconds)
    }

    /// Calendar months and the independent day/time component in seconds.
    pub fn components(self) -> (u64, f64) {
        (self.months, self.seconds)
    }

    pub(crate) fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
        value: &str,
    ) -> DashFormatResult<Self> {
        let date = value.split_once('T').map_or(value, |(date, _)| date);
        if date.contains(['Y', 'M']) {
            c.try_map_str(Self::F.calendar_duration, raw, |_| {
                parse_iso8601_duration(value)
            })
        } else {
            c.try_map_float_str(Self::F.seconds, raw, |_| {
                parse_iso8601_duration(value).map(|duration| (duration.seconds, duration))
            })
        }
        .ctx(DashFormatError::InvalidDuration, |e| {
            let frame = frame!("dash.duration").with_reason(e.diagnostic());
            match c.byte_offset_of(raw) {
                Some(byte_offset) => frame.field("byte_offset", byte_offset),
                None => frame,
            }
        })
    }

    pub fn parse(raw: &str) -> DashFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl FromStr for IsoDuration {
    type Err = DashFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TextInspect for IsoDuration {
    type Error = DashFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        Self::decode_from_cursor(cursor, raw, raw)
    }
}

impl fmt::Display for IsoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("P")?;
        if self.months >= 12 {
            write!(f, "{}Y", self.months / 12)?;
        }
        if !self.months.is_multiple_of(12) {
            write!(f, "{}M", self.months % 12)?;
        }
        if self.seconds != 0.0 || self.months == 0 {
            write!(f, "T{}S", format_decimal(self.seconds))?;
        }
        Ok(())
    }
}

pub(crate) fn format_decimal(val: f64) -> String {
    // Display uses the shortest round-trippable decimal without an
    // exponent. An unsigned xs:duration cannot contain a minus on zero.
    if val == 0.0 {
        "0".to_owned()
    } else {
        val.to_string()
    }
}

fn parse_unsigned_digits_f64(num_str: &str, allow_fraction: bool) -> Result<f64, DurationError> {
    if num_str.is_empty() {
        return Err(DurationError::Component);
    }
    if let Some((int_part, frac_part)) = num_str.split_once('.') {
        if !allow_fraction
            || int_part.is_empty()
            || frac_part.is_empty()
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(DurationError::Component);
        }
    } else if !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DurationError::Component);
    }
    let val = num_str.parse::<f64>()?;
    if !val.is_finite() {
        return Err(DurationError::OutOfRange);
    }
    Ok(val)
}

fn parse_iso8601_duration(raw: &str) -> Result<IsoDuration, DurationError> {
    let s = raw.trim();
    let Some(rest) = s.strip_prefix('P') else {
        return Err(DurationError::Syntax);
    };
    if rest.is_empty() {
        return Err(DurationError::Syntax);
    }

    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => {
            if t.is_empty() {
                return Err(DurationError::Syntax);
            }
            (d, Some(t))
        }
        None => (rest, None),
    };

    let mut months = 0u64;
    let mut total_secs = 0.0f64;
    let mut saw_component = false;

    if !date_part.is_empty() {
        let mut num_start = 0usize;
        let mut last_rank = 0u8;
        for (i, ch) in date_part.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                continue;
            }
            let rank = match ch {
                'Y' => 1,
                'M' => 2,
                'D' => 3,
                _ => return Err(DurationError::Syntax),
            };
            if rank <= last_rank {
                return Err(DurationError::Syntax);
            }
            last_rank = rank;
            let digits = &date_part[num_start..i];
            if ch == 'D' {
                total_secs = parse_unsigned_digits_f64(digits, false)? * 86_400.0;
            } else {
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(DurationError::Component);
                }
                let n = digits.parse::<u64>().map_err(DurationError::Calendar)?;
                months = n
                    .checked_mul(if ch == 'Y' { 12 } else { 1 })
                    .and_then(|n| months.checked_add(n))
                    .ok_or(DurationError::OutOfRange)?;
            }
            saw_component = true;
            num_start = i + ch.len_utf8();
        }
        if num_start != date_part.len() {
            return Err(DurationError::Syntax);
        }
    }

    if let Some(t) = time_part {
        let mut num_start = 0usize;
        let mut last_rank = 0u8;
        for (i, ch) in t.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                continue;
            }
            let (rank, factor, allow_frac) = match ch {
                'H' => (1u8, 3_600.0, false),
                'M' => (2u8, 60.0, false),
                'S' => (3u8, 1.0, true),
                _ => return Err(DurationError::Syntax),
            };
            if rank <= last_rank {
                return Err(DurationError::Syntax);
            }
            let val = parse_unsigned_digits_f64(&t[num_start..i], allow_frac)?;
            last_rank = rank;
            total_secs += val * factor;
            saw_component = true;
            num_start = i + ch.len_utf8();
        }
        if num_start != t.len() {
            return Err(DurationError::Syntax);
        }
    }

    if !total_secs.is_finite() {
        return Err(DurationError::OutOfRange);
    }
    if !saw_component {
        return Err(DurationError::Syntax);
    }
    Ok(IsoDuration {
        months,
        seconds: total_secs,
    })
}

/// Low-latency live playback target and bounds from ServiceDescription/Latency.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_latency",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD LatencyType"),
    semantics = "Annex K.4.2.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <Latency> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Additional child element of <Latency> recorded verbatim."
)]
pub struct Latency {
    /// Identifier of the Producer Reference Time used to measure this latency (Latency@referenceId).
    #[wire(
        domain = Identifier,
        semantics = "Annex K.3.2",
        note = "Required when multiple Producer Reference Times are present."
    )]
    pub reference_id: Option<u32>,
    /// Target live-edge presentation latency (Latency@target).
    #[wire(domain = Numeric, unit = "ms", note = "Optional unsigned integer in milliseconds.")]
    pub target_ms: Option<u64>,
    /// Minimum allowable presentation latency (Latency@min).
    #[wire(domain = Numeric, unit = "ms", note = "Optional unsigned integer in milliseconds.")]
    pub min_ms: Option<u64>,
    /// Maximum allowable presentation latency (Latency@max).
    #[wire(domain = Numeric, unit = "ms", note = "Optional unsigned integer in milliseconds.")]
    pub max_ms: Option<u64>,
}

/// Descriptor selecting the clients to which a ServiceDescription applies.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_service_scope",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD DescriptorType"),
    semantics = "Annex K.4.2.1",
    reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.8.2")
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Additional attribute on a Scope descriptor."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Additional child of a Scope descriptor."
)]
pub struct ServiceScope {
    /// URI identifying the client selection scheme (Scope@schemeIdUri).
    #[wire(domain = Identifier)]
    pub scheme_id_uri: String,
    /// Optional selection value interpreted according to Scope@schemeIdUri (Scope@value).
    #[wire(domain = Contextual)]
    pub value: Option<String>,
    /// Optional descriptor identifier (Scope@id).
    #[wire(domain = Identifier)]
    pub id: Option<String>,
}

/// Operational parameters and client constraints declared by <ServiceDescription>.
#[derive(Debug, Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_service_description",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD ServiceDescriptionType"),
    semantics = "Annex K.4.2.1"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <ServiceDescription> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <ServiceDescription> skipped and recorded verbatim."
)]
pub struct ServiceDescription {
    /// Identifier of this service description (ServiceDescription@id).
    #[wire(
        domain = Identifier,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD ServiceDescriptionType/@id"),
        note = "Required unsigned integer unique among all service descriptions in the MPD."
    )]
    pub id: u32,
    /// Client scopes in document order. Without a Scope the description applies to all clients.
    #[wire(domain = Structure, rename = "scope", semantics = "Annex K.4.2.1")]
    pub scopes: Vec<ServiceScope>,
    /// Live latency targets and bounds, in document order (<Latency> elements).
    #[wire(domain = Structure, rename = "latency", semantics = "Annex K.4.2.2")]
    pub latencies: Vec<Latency>,
}

pub(crate) fn register_service_id(ids: &mut BTreeSet<u32>, id: u32) -> DashFormatResult<()> {
    if !ids.insert(id) {
        return Err(DashFormatError::InvalidAttribute {
            name: "ServiceDescription@id",
            detail: "service description identifiers must be unique within the MPD",
            byte_offset: None,
        });
    }
    Ok(())
}

/// Wall-clock time synchronization descriptor declared by <UTCTiming>.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_utc_timing",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD DescriptorType"),
    semantics = "5.8.4.11",
    reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.8.2")
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <UTCTiming> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <UTCTiming> skipped and recorded verbatim."
)]
pub struct UtcTiming {
    /// URI identifying the UTC timing synchronization scheme (@schemeIdUri).
    #[wire(
        values = UtcTimingScheme,
        semantics = "5.8.5.7",
        note = "Required non-empty URI, e.g., urn:mpeg:dash:utc:http-xsdate:2014 or urn:mpeg:dash:utc:direct:2014."
    )]
    pub scheme_id_uri: String,
    /// Timing source list or direct UTC timestamp selected by UTCTiming@schemeIdUri (@value).
    #[wire(domain = Contextual, semantics = "5.8.5.7")]
    pub value: Option<String>,
}

impl UtcTiming {
    /// ISO/IEC 23009-1 §5.8.5.7. The descriptor itself carries the time,
    /// without dereferencing a network location.
    pub const DIRECT_2014: &'static str = "urn:mpeg:dash:utc:direct:2014";
}

wire_codec::value_table! {
    UtcTimingScheme, "dash.utc_timing_scheme", media_standards::ISO_23009_1_2022, "5.8.5.7",
    [
        (Text(UtcTiming::DIRECT_2014), Assigned, "Direct", "The descriptor value supplies the UTC time directly."),
        (Text("urn:mpeg:dash:utc:http-head:2014"), Assigned, "HTTP HEAD", "Use the Date header of an HTTP HEAD response."),
        (Text("urn:mpeg:dash:utc:http-iso:2014"), Assigned, "HTTP ISO", "An HTTP GET response carries an ISO 8601 time."),
        (Text("urn:mpeg:dash:utc:http-ntp:2014"), Assigned, "HTTP NTP", "An HTTP GET response carries an NTP timestamp."),
        (Text("urn:mpeg:dash:utc:http-xsdate:2014"), Assigned, "HTTP xs:dateTime", "An HTTP GET response carries an XML Schema dateTime."),
        (Text("urn:mpeg:dash:utc:ntp:2014"), Assigned, "NTP", "The descriptor lists Network Time Protocol servers."),
        (Text("urn:mpeg:dash:utc:sntp:2014"), Assigned, "SNTP", "The descriptor lists Simple Network Time Protocol servers."),
    ]
}

// Each externally defined scheme carries its own assignment reference.
const fn scheme(
    uri: &'static str,
    label: &'static str,
    summary: &'static str,
    refs: &'static [SpecRef],
) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Text(uri),
        label,
        summary: Some(summary),
        status: ValueStatus::Assigned,
        refs,
    }
}

struct AudioChannelScheme;

impl InspectValues for AudioChannelScheme {
    const TABLE: &'static ValueTable = {
        const MPEG: &[SpecRef] =
            &[media_standards::ISO_23009_1_2022.reference(RefRole::ValueTable, Some("5.8.5.4"))];
        const AC3: &[SpecRef] =
            &[media_standards::ETSI_TS_102_366_V141
                .reference(RefRole::ValueTable, Some("I.1.2.1"))];
        const CICP: &[SpecRef] = &[
            media_standards::ISO_23001_8_2016.reference(RefRole::ValueTable, Some("6.4")),
            media_standards::ISO_23001_8_2016.reference(RefRole::Semantics, Some("8.2")),
        ];
        static TABLE: ValueTable = ValueTable::new(
            "dash.audio_channel_scheme",
            &[media_standards::ISO_23009_1_2022.reference(RefRole::ValueTable, Some("5.8.4.7"))],
            &[
                scheme(
                    "tag:dolby.com,2014:dash:audio_channel_configuration:2011",
                    "Dolby channel assignment",
                    "Four hexadecimal digits encode a 16-bit speaker position mask.",
                    AC3,
                ),
                scheme(
                    "urn:mpeg:dash:23003:3:audio_channel_configuration:2011",
                    "MPEG audio channel configuration",
                    "The value selects a channel configuration by index.",
                    MPEG,
                ),
                scheme(
                    "urn:mpeg:dash:outputChannelPositionList:2012",
                    "Output channel positions",
                    "The value lists individual output speaker positions.",
                    MPEG,
                ),
                scheme(
                    "urn:mpeg:mpegB:cicp:ChannelConfiguration",
                    "CICP channel configuration",
                    "A CICP index identifies the channel count and speaker layout.",
                    CICP,
                ),
            ],
        );
        &TABLE
    };
}

/// Audio channel layout descriptor declared by <AudioChannelConfiguration>.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_audio_channel_configuration",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD DescriptorType"),
    semantics = "5.8.5.4",
    reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.8.2"),
    reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.3.7.2")
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <AudioChannelConfiguration> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <AudioChannelConfiguration> skipped and recorded verbatim."
)]
pub struct AudioChannelConfiguration {
    /// URI identifying the audio channel configuration scheme (@schemeIdUri).
    #[wire(
        values = AudioChannelScheme,
        semantics = "5.8.5.4",
        note = "Required non-empty URI, e.g., urn:mpeg:mpegB:cicp:ChannelConfiguration."
    )]
    pub scheme_id_uri: String,
    /// Channel configuration value interpreted according to schemeIdUri (@value).
    #[wire(domain = Contextual, semantics = "5.8.2")]
    pub value: Option<String>,
    /// Optional descriptor identifier (@id).
    #[wire(domain = Identifier, semantics = "5.8.2")]
    pub id: Option<String>,
}

/// A duration pattern declared by `SegmentTimeline/Pattern`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_segment_pattern",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD PatternType"),
    semantics = "5.3.9.6.5.2"
)]
#[wire_transient(unknown_attribute, local, doc = "Extension attribute on Pattern.")]
#[wire_transient(unknown_element, local, doc = "Extension element inside Pattern.")]
pub struct SegmentPattern {
    /// Pattern identifier referenced by S@p, S@ssp or P@ssp.
    #[wire(domain = Identifier)]
    pub id: u64,
    /// Ordered duration runs (P).
    #[wire(domain = Structure)]
    pub runs: Vec<SegmentPatternRun>,
}

/// Pattern identifiers are unique within a single timeline (§5.3.9.6.5.2).
/// An S@p must have exactly one match across that timeline and its ancestors
/// (§5.3.9.6.3). Borrow parent sets so siblings never share local definitions.
#[derive(Default)]
pub(crate) struct PatternScope<'a> {
    parent: Option<&'a PatternScope<'a>>,
    ids: BTreeSet<u64>,
}

impl PatternScope<'_> {
    pub(crate) fn child(&self) -> PatternScope<'_> {
        PatternScope {
            parent: Some(self),
            ids: BTreeSet::new(),
        }
    }

    pub(crate) fn register(&mut self, id: u64) -> DashFormatResult<()> {
        if !self.ids.insert(id) {
            return Err(DashFormatError::InvalidAttribute {
                name: "Pattern@id",
                detail: "pattern identifiers must be unique within a SegmentTimeline",
                byte_offset: None,
            });
        }
        Ok(())
    }

    fn validate_reference(&self, reference: u32) -> DashFormatResult<()> {
        let id = u64::from(reference);
        let count = std::iter::successors(Some(self), |scope| scope.parent)
            .filter(|scope| scope.ids.contains(&id))
            .count();
        let detail = match count {
            1 => return Ok(()),
            0 => "no matching pattern in this SegmentTimeline or its ancestors",
            _ => "ambiguous pattern reference across SegmentTimeline levels",
        };
        Err(DashFormatError::InvalidAttribute {
            name: "S@p",
            detail,
            byte_offset: None,
        })
    }
}

/// A finite run of segments or segment sequences in a duration pattern.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_segment_pattern_run",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD RunLengthType"),
    semantics = "5.3.9.6.5.2"
)]
#[wire_transient(unknown_attribute, local, doc = "Extension attribute on P.")]
#[wire_transient(unknown_element, local, doc = "Extension element inside P.")]
pub struct SegmentPatternRun {
    /// Duration of a segment or sequence in timescale units.
    #[wire(domain = Numeric, unit = "ticks")]
    pub d: Option<u64>,
    /// Count of additional runs of the same duration.
    #[wire(domain = Numeric)]
    pub r: Option<u32>,
    /// Nominal number of partial segments in a sequence.
    #[wire(domain = Numeric)]
    pub k: Option<u32>,
    /// Pattern identifier for a segment sequence.
    #[wire(domain = Identifier)]
    pub ssp: Option<u32>,
}

impl SegmentPatternRun {
    pub(crate) fn validate(&self) -> DashFormatResult<()> {
        if self.d.is_none() && self.ssp.is_none() {
            return Err(DashFormatError::MissingAttribute {
                element: "P",
                name: "d",
            });
        }
        validate_sequence_size(self.k, self.d, "P@k")
    }
}

fn validate_sequence_size(
    k: Option<u32>,
    d: Option<u64>,
    name: &'static str,
) -> DashFormatResult<()> {
    if k == Some(0) {
        return Err(DashFormatError::number(name, NumberError::Positive));
    }
    if k.is_some() && d.is_none() {
        return Err(DashFormatError::InvalidAttribute {
            name,
            detail: "a sequence size requires an explicit duration",
            byte_offset: None,
        });
    }
    Ok(())
}

/// Media segment timing entry (<S>) inside <SegmentTimeline>.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_segment_timeline_entry",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD SegmentTimelineType/S"),
    semantics = "5.3.9.6.3"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <S> preserved verbatim."
)]
pub struct SegmentTimelineEntry {
    /// Segment earliest presentation start time in timescale units (S@t).
    #[wire(
        domain = Numeric,
        unit = "ticks",
        note = "Optional; defaults to 0 on the first S, otherwise derived from previous S as prev_t + prev_d * (prev_r + 1)."
    )]
    pub t: Option<u64>,
    /// Duration of each segment described by this S entry in timescale units (S@d).
    #[wire(
        domain = Numeric,
        unit = "ticks",
        reference(spec = media_standards::ISO_23009_1_2026, role = constraint, clause = "5.3.9.6.2"),
        note = "Unsigned duration in SegmentTemplate@timescale units for an explicit-duration entry."
    )]
    pub d: Option<u64>,
    /// Repeat count of consecutive equal-duration segments following the first (S@r).
    #[wire(
        domain = Numeric,
        note = "Optional signed integer; defaults to 0 (single segment). Negative value repeats until the next S element, Period end, or MPD update."
    )]
    pub r: Option<i64>,
    /// Number of the first segment in the series (S@n).
    #[wire(domain = Numeric)]
    pub n: Option<u64>,
    /// Nominal number of segments in each segment sequence (S@k). Defaults to one.
    #[wire(domain = Numeric)]
    pub k: Option<u32>,
    /// Reference to the pattern describing a segment sequence (S@ssp).
    #[wire(domain = Identifier)]
    pub ssp: Option<u32>,
    /// Reference to a duration pattern on a SegmentTimeline entry (S@p).
    #[wire(domain = Identifier)]
    pub p: Option<u32>,
    /// Zero-based entry point into the duration pattern referenced by S@p.
    #[wire(domain = Numeric, rename = "pE")]
    pub p_e: Option<u32>,
}

impl SegmentTimelineEntry {
    pub(crate) fn validate(&self, patterns: &PatternScope<'_>) -> DashFormatResult<()> {
        if self.p.is_some() && self.d.is_some() {
            return Err(DashFormatError::InvalidAttribute {
                name: "S@p",
                detail: "a duration pattern and an explicit duration are mutually exclusive",
                byte_offset: None,
            });
        }
        if self.p_e.is_some() && self.p.is_none() {
            return Err(DashFormatError::InvalidAttribute {
                name: "S@pE",
                detail: "a pattern entry point requires a pattern reference",
                byte_offset: None,
            });
        }
        if self.d.is_none() && self.p.is_none() && self.ssp.is_none() {
            return Err(DashFormatError::MissingAttribute {
                element: "S",
                name: "d",
            });
        }
        if let Some(reference) = self.p {
            patterns.validate_reference(reference)?;
        }
        validate_sequence_size(self.k, self.d, "S@k")
    }

    pub(crate) fn non_sequential_attribute(&self) -> Option<&'static str> {
        if self.p.is_some() {
            Some("S@p")
        } else if self.ssp.is_some() {
            Some("S@ssp")
        } else if self.k.is_some_and(|k| k != 1) {
            Some("S@k")
        } else if self.n.is_some() {
            Some("S@n")
        } else {
            None
        }
    }
}

/// Root-relative offsets for diagnostics deferred until template inheritance
/// or representation selection. They are not part of the MPD's semantic value.
#[derive(Debug, Clone, Copy, Default)]
pub struct TemplateOffsets {
    pub(crate) duration: Option<usize>,
    pub(crate) k: Option<usize>,
    pub(crate) end_number: Option<usize>,
    pub(crate) end_sub_number: Option<usize>,
    pub(crate) timeline: Option<usize>,
}

type TimingAttribute = (&'static str, Option<usize>);

/// Inherited timing features that need more than sequential numbering.
/// A client can check alternatives without cloning a shared timeline for
/// every candidate or expanding a single repeat.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimingRequirements {
    sequence: Option<TimingAttribute>,
    end: Option<TimingAttribute>,
    timeline: Option<TimingAttribute>,
}

impl TimingRequirements {
    pub fn with_template(mut self, template: Option<&SegmentTemplate>) -> Self {
        let Some(tpl) = template else {
            return self;
        };
        if let Some(k) = tpl.k {
            self.sequence = (k != 1).then_some(("SegmentTemplate@k", tpl.offsets.k));
        }
        if tpl.end_sub_number.is_some() {
            self.end = Some(("SegmentTemplate@endSubNumber", tpl.offsets.end_sub_number));
        } else if tpl.end_number.is_some() {
            self.end = Some(("SegmentTemplate@endNumber", tpl.offsets.end_number));
        }
        if !tpl.timeline.is_empty() {
            self.timeline = tpl
                .timeline
                .iter()
                .find_map(SegmentTimelineEntry::non_sequential_attribute)
                .map(|name| (name, tpl.offsets.timeline));
        }
        self
    }

    pub fn is_sequential(self) -> bool {
        self.unsupported_attribute().is_none()
    }

    fn unsupported_attribute(self) -> Option<TimingAttribute> {
        self.sequence.or(self.end).or(self.timeline)
    }
}

/// Template-based segment addressing and timing parameters (<SegmentTemplate>).
#[derive(Debug, Clone, WireSchema)]
#[wire(
    name = "dash_segment_template",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD SegmentTemplateType"),
    semantics = "5.3.9.4.2",
    reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.3.9.2.2")
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <SegmentTemplate> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <SegmentTemplate> skipped and recorded verbatim."
)]
#[wire_scope(
    timeline_entry,
    semantics = "5.3.9.6.3",
    doc = "Individual <S> entry inside <SegmentTimeline>."
)]
pub struct SegmentTemplate {
    /// Number of time units per second for segment durations and timestamps (@timescale).
    #[wire(
        domain = Numeric,
        unit = "ticks/s",
        semantics = "5.3.9.2.2",
        constraint = "5.3.9.2.2",
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD SegmentBaseType/@timescale"),
        note = "Positive integer; defaults to 1 when omitted and merges across Period -> AdaptationSet -> Representation."
    )]
    pub timescale: u64,
    #[wire(skip)]
    pub has_timescale: bool,
    /// Constant approximate media segment duration in timescale units (@duration).
    #[wire(
        domain = Numeric,
        unit = "ticks",
        semantics = "5.3.9.2.2",
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD MultipleSegmentBaseType/@duration"),
        note = "Optional; alternative to <SegmentTimeline>."
    )]
    pub duration: Option<u64>,
    /// Nominal partial segment count for a fixed-duration sequence (@k).
    #[wire(domain = Numeric, semantics = "5.3.9.7.1", reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD MultipleSegmentBaseType/@k"))]
    pub k: Option<u64>,
    /// Number of the last media segment in the Period (@endNumber).
    #[wire(domain = Numeric, rename = "endNumber", semantics = "5.3.9.2.2", reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD MultipleSegmentBaseType/@endNumber"))]
    pub end_number: Option<u64>,
    /// Sub-number of the final partial segment in the last sequence (@endSubNumber).
    #[wire(domain = Numeric, rename = "endSubNumber", semantics = "5.3.9.7.2", constraint = "5.3.9.2.2", reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD MultipleSegmentBaseType/@endSubNumber"))]
    pub end_sub_number: Option<u64>,
    /// Segment number of the first Media Segment in the Period (@startNumber).
    #[wire(domain = Numeric, semantics = "5.3.9.2.2", reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD MultipleSegmentBaseType/@startNumber"), note = "Defaults to 1 when omitted.")]
    pub start_number: u64,
    #[wire(skip)]
    pub has_start_number: bool,
    /// URL template for the Initialization Segment (@initialization).
    #[wire(
        domain = Text,
        semantics = "5.3.9.4.2",
        reference(spec = media_standards::ISO_23009_1_2026, role = syntax, clause = "5.3.9.4.4"),
        note = "May contain $RepresentationID$ and $Bandwidth$ (not $Number$ or $Time$)."
    )]
    pub initialization: Option<String>,
    /// URL template for Media Segments (@media).
    #[wire(
        domain = Text,
        semantics = "5.3.9.4.2",
        reference(spec = media_standards::ISO_23009_1_2026, role = syntax, clause = "5.3.9.4.4"),
        note = "Template identifiers include $RepresentationID$, $Bandwidth$, $Number$ and $Time$. $SubNumber$ requires $Number$ or $Time$. A literal dollar sign is escaped as $$."
    )]
    pub media: Option<String>,
    /// Presentation time offset relative to the start of the Period in timescale units (@presentationTimeOffset).
    #[wire(
        domain = Numeric,
        unit = "ticks",
        semantics = "5.3.9.2.2",
        note = "Defaults to 0 when omitted."
    )]
    pub presentation_time_offset: Option<u64>,
    /// Early availability offset subtracted from segment availability start time (@availabilityTimeOffset).
    #[wire(
        domain = Numeric,
        unit = "s",
        semantics = "5.3.9.2.2",
        note = "Subtract the offset in seconds when computing adjusted availability. INF signals availability from MPD@availabilityStartTime."
    )]
    pub availability_time_offset: Option<f64>,
    /// Whether segments are completely available at their adjusted availability start time (@availabilityTimeComplete).
    #[wire(
        domain = Flag,
        semantics = "5.3.9.2.2",
        note = "Defaults to true when omitted; false signals incremental low-latency chunk delivery."
    )]
    pub availability_time_complete: Option<bool>,
    /// Duration patterns defined by this SegmentTimeline.
    #[wire(domain = Structure, semantics = "5.3.9.6.5.2")]
    pub patterns: Vec<SegmentPattern>,
    /// Ordered segment timing entries from <SegmentTimeline>.
    #[wire(domain = Structure, semantics = "5.3.9.6.3")]
    pub timeline: Vec<SegmentTimelineEntry>,
    #[wire(skip)]
    pub offsets: TemplateOffsets,
}

impl PartialEq for SegmentTemplate {
    fn eq(&self, other: &Self) -> bool {
        self.timescale == other.timescale
            && self.explicit_timescale().is_some() == other.explicit_timescale().is_some()
            && self.duration == other.duration
            && self.k == other.k
            && self.end_number == other.end_number
            && self.end_sub_number == other.end_sub_number
            && self.start_number == other.start_number
            && self.explicit_start_number().is_some() == other.explicit_start_number().is_some()
            && self.initialization == other.initialization
            && self.media == other.media
            && self.presentation_time_offset == other.presentation_time_offset
            && self.availability_time_offset == other.availability_time_offset
            && self.availability_time_complete == other.availability_time_complete
            && self.patterns == other.patterns
            && self.timeline == other.timeline
    }
}

impl Default for SegmentTemplate {
    fn default() -> Self {
        Self {
            timescale: 1,
            has_timescale: false,
            duration: None,
            k: None,
            end_number: None,
            end_sub_number: None,
            start_number: 1,
            has_start_number: false,
            initialization: None,
            media: None,
            presentation_time_offset: None,
            availability_time_offset: None,
            availability_time_complete: None,
            patterns: Vec::new(),
            timeline: Vec::new(),
            offsets: TemplateOffsets::default(),
        }
    }
}

impl SegmentTemplate {
    #[inline]
    pub fn explicit_timescale(&self) -> Option<u64> {
        (self.has_timescale || self.timescale != 1).then_some(self.timescale)
    }

    #[inline]
    pub fn explicit_start_number(&self) -> Option<u64> {
        (self.has_start_number || self.start_number != 1).then_some(self.start_number)
    }

    /// Merge `<SegmentTemplate>` across `Period -> AdaptationSet -> Representation`
    /// per ISO/IEC 23009-1 §5.3.9.2.1, overriding only explicitly present attributes
    /// and non-empty `<SegmentTimeline>` entries at lower levels.
    pub fn resolve_hierarchy(
        period: Option<&Self>,
        adaptation_set: Option<&Self>,
        representation: Option<&Self>,
    ) -> Option<Self> {
        let mut merged: Option<Self> = None;
        for level in [period, adaptation_set, representation]
            .into_iter()
            .flatten()
        {
            match &mut merged {
                None => merged = Some(level.clone()),
                Some(acc) => {
                    if let Some(ts) = level.explicit_timescale() {
                        acc.timescale = ts;
                        acc.has_timescale = true;
                    }
                    if level.duration.is_some() {
                        acc.duration = level.duration;
                        acc.offsets.duration = level.offsets.duration;
                    }
                    if level.k.is_some() {
                        acc.k = level.k;
                        acc.offsets.k = level.offsets.k;
                    }
                    if level.end_number.is_some() {
                        acc.end_number = level.end_number;
                        acc.offsets.end_number = level.offsets.end_number;
                    }
                    if level.end_sub_number.is_some() {
                        acc.end_sub_number = level.end_sub_number;
                        acc.offsets.end_sub_number = level.offsets.end_sub_number;
                    }
                    if let Some(sn) = level.explicit_start_number() {
                        acc.start_number = sn;
                        acc.has_start_number = true;
                    }
                    if level.initialization.is_some() {
                        acc.initialization.clone_from(&level.initialization);
                    }
                    if level.media.is_some() {
                        acc.media.clone_from(&level.media);
                    }
                    if level.presentation_time_offset.is_some() {
                        acc.presentation_time_offset = level.presentation_time_offset;
                    }
                    if level.availability_time_offset.is_some() {
                        acc.availability_time_offset = level.availability_time_offset;
                    }
                    if level.availability_time_complete.is_some() {
                        acc.availability_time_complete = level.availability_time_complete;
                    }
                    if !level.timeline.is_empty() {
                        acc.timeline.clone_from(&level.timeline);
                        acc.offsets.timeline = level.offsets.timeline;
                        // A lower-level S@p may reference an ancestor's Pattern.
                        acc.patterns.extend_from_slice(&level.patterns);
                    }
                }
            }
        }
        merged
    }

    /// Check an effective template before interpreting it as one segment per
    /// duration, numbered consecutively without an explicit upper bound.
    pub fn validate_sequential_timing(&self) -> DashFormatResult<()> {
        let timing = TimingRequirements::default().with_template(Some(self));
        if let Some((name, byte_offset)) = timing.unsupported_attribute() {
            return Err(DashFormatError::UnsupportedTimelineAttribute { name, byte_offset });
        }
        Ok(())
    }

    pub fn resolve_initialization(
        &self,
        rep_id: &str,
        bandwidth: Option<u64>,
    ) -> DashFormatResult<Option<String>> {
        self.initialization
            .as_deref()
            .map(|tpl| expand_segment_template(tpl, rep_id, bandwidth, None, None))
            .transpose()
    }

    pub fn resolve_media(
        &self,
        rep_id: &str,
        bandwidth: Option<u64>,
        number: u64,
        time: Option<u64>,
    ) -> DashFormatResult<Option<String>> {
        self.media
            .as_deref()
            .map(|tpl| expand_segment_template(tpl, rep_id, bandwidth, Some(number), time))
            .transpose()
    }
}

/// Expand ISO/IEC 23009-1 §5.3.9.4.4 `SegmentTemplate` URL identifiers
/// (`$RepresentationID$`, `$Bandwidth$`, `$Number$`, `$Time$`, `%0[width][diuxXo]`, `$$`).
pub fn expand_segment_template(
    template: &str,
    rep_id: &str,
    bandwidth: Option<u64>,
    number: Option<u64>,
    time: Option<u64>,
) -> DashFormatResult<String> {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;

    while let Some(dollar) = rest.find('$') {
        let byte_offset = template.len() - rest.len() + dollar;
        let context = |error: &TemplateError| {
            frame!("dash.expand_template", byte_offset).with_reason(error.diagnostic())
        };
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let end = after
            .find('$')
            .ok_or(TemplateError::Unclosed)
            .ctx(DashFormatError::InvalidTemplate, context)?;
        let token = &after[..end];
        rest = &after[end + 1..];
        match token {
            "" => out.push('$'),
            "RepresentationID" => out.push_str(rep_id),
            _ => {
                let (name, spec) = token.split_at(token.find('%').unwrap_or(token.len()));
                let value = match name {
                    "Bandwidth" => bandwidth.ok_or(TemplateError::MissingValue("Bandwidth")),
                    "Number" => number.ok_or(TemplateError::MissingValue("Number")),
                    "Time" => time.ok_or(TemplateError::MissingValue("Time")),
                    _ => Err(TemplateError::Identifier),
                };
                value
                    .and_then(|v| format_template_u64(&mut out, v, spec))
                    .ctx(DashFormatError::InvalidTemplate, context)?;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

const MAX_TEMPLATE_FORMAT_WIDTH: usize = 64;

fn format_template_u64(out: &mut String, val: u64, spec: &str) -> Result<(), TemplateError> {
    use std::fmt::Write;

    if spec.is_empty() {
        write!(out, "{val}")?;
        return Ok(());
    }
    let format = spec.strip_prefix('%').ok_or(TemplateError::Format)?;
    let mut chars = format.chars();
    let conv = chars.next_back().ok_or(TemplateError::Format)?;
    if !matches!(conv, 'd' | 'i' | 'u' | 'x' | 'X' | 'o') {
        return Err(TemplateError::Format);
    }
    let digits = chars.as_str();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TemplateError::Width);
    }
    let width = if digits.is_empty() {
        0
    } else {
        digits.parse::<usize>()?
    };
    if width > MAX_TEMPLATE_FORMAT_WIDTH {
        return Err(TemplateError::WidthLimit {
            width,
            max: MAX_TEMPLATE_FORMAT_WIDTH,
        });
    }
    match conv {
        'd' | 'i' | 'u' => write!(out, "{val:0width$}")?,
        'x' => write!(out, "{val:0width$x}")?,
        'X' => write!(out, "{val:0width$X}")?,
        'o' => write!(out, "{val:0width$o}")?,
        _ => unreachable!(),
    }
    Ok(())
}

/// Sampling frequency in Hz, or the inclusive endpoints of the frequency range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSamplingRate {
    Single(u32),
    Range { min: u32, max: u32 },
}

impl AudioSamplingRate {
    pub(crate) fn validate(self) -> DashFormatResult<Self> {
        let (min, max) = match self {
            Self::Single(rate) => (rate, rate),
            Self::Range { min, max } => (min, max),
        };
        if min == 0 || max == 0 {
            return Err(DashFormatError::number(
                "audioSamplingRate",
                NumberError::Positive,
            ));
        }
        if min > max {
            return Err(DashFormatError::number(
                "audioSamplingRate",
                NumberError::RateOrder,
            ));
        }
        Ok(self)
    }

    /// Upper bound in Hz, equal to the declared rate for a single frequency.
    pub fn maximum(self) -> u32 {
        match self {
            Self::Single(rate) => rate,
            Self::Range { max, .. } => max,
        }
    }
}

impl InspectLabel for AudioSamplingRate {}

impl fmt::Display for AudioSamplingRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Single(rate) => write!(f, "{rate}"),
            Self::Range { min, max } => write!(f, "{min} {max}"),
        }
    }
}

wire_codec::value_table! {
    ContentProtectionScheme, "dash.content_protection_scheme", media_standards::ISO_23009_1_2022, "5.8.5.2",
    [
        (Text("urn:mpeg:dash:13818:1:CA_descriptor:2011"), Assigned, "MPEG-2 conditional access", "The value identifies the conditional access system of an MPEG-2 transport stream."),
        (Text("urn:mpeg:dash:mp4protection:2011"), Assigned, "MP4 protection", "The value identifies the scheme type in the ISO base media file protection information."),
    ]
}

/// Content protection descriptor (<ContentProtection>).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_content_protection",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.8.5.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <ContentProtection> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <ContentProtection> skipped and recorded verbatim."
)]
pub struct ContentProtection {
    /// URI identifying the content protection scheme (ContentProtection@schemeIdUri).
    #[wire(
        values = ContentProtectionScheme,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD DescriptorType")
    )]
    pub scheme_id_uri: String,
    /// Qualifier defined by ContentProtection@schemeIdUri, such as an MP4 scheme type (@value).
    #[wire(domain = Contextual)]
    pub value: Option<String>,
    /// Default 128-bit key identifier UUID formatted for Common Encryption (@cenc:default_KID).
    #[wire(domain = Identifier, reference(spec = media_standards::ISO_23001_7_2023, role = syntax))]
    pub default_kid: Option<String>,
    /// Base64-encoded ProtectionSystemSpecificHeaderBox payload (<cenc:pssh>).
    #[wire(domain = Opaque, reference(spec = media_standards::ISO_23001_7_2023, role = syntax, clause = "8.1"))]
    pub pssh: Option<String>,
}

wire_codec::value_table! {
    RoleScheme, "dash.role_scheme", media_standards::ISO_23009_1_2022, "5.8.5.5",
    [
        (Text("urn:mpeg:dash:role:2011"), Assigned, "DASH role", "The value identifies the role of a media component in the presentation."),
    ]
}

/// Media content role descriptor (<Role>).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_role",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.8.5.5"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <Role> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <Role> skipped and recorded verbatim."
)]
pub struct Role {
    /// URI identifying the role scheme (Role@schemeIdUri).
    #[wire(
        values = RoleScheme,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD DescriptorType")
    )]
    pub scheme_id_uri: String,
    /// Optional role label from the vocabulary selected by Role@schemeIdUri (@value).
    #[wire(domain = Contextual)]
    pub value: Option<String>,
}

/// Timed event instance inside an <EventStream> (<Event>).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_event",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.10.2.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <Event> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <Event> skipped and recorded verbatim."
)]
pub struct DashEvent {
    /// Optional event identifier unique within the event stream (Event@id).
    #[wire(domain = Identifier)]
    pub id: Option<String>,
    /// Event presentation time in EventStream@timescale units (@presentationTime).
    #[wire(domain = Numeric)]
    pub presentation_time: Option<u64>,
    /// Optional event duration in EventStream@timescale units (@duration).
    #[wire(domain = Numeric)]
    pub duration: Option<u64>,
    /// Event message text interpreted according to the enclosing EventStream@schemeIdUri and @value.
    #[wire(domain = Contextual)]
    pub content: Option<String>,
}

struct EventScheme;

impl InspectValues for EventScheme {
    const TABLE: &'static ValueTable = {
        use media_standards::ISO_23009_1_2022 as DASH;
        const SCTE: &[SpecRef] =
            &[media_standards::SCTE_35_2023.reference(RefRole::ValueTable, Some("12"))];
        static TABLE: ValueTable = ValueTable::new(
            "dash.event_scheme",
            &[DASH.reference(RefRole::ValueTable, Some("5.10"))],
            &[
                scheme(
                    "urn:mpeg:dash:event:2012",
                    "MPD validity expiration",
                    "An in-band event indicates when the current MPD expires.",
                    &[DASH.reference(RefRole::ValueTable, Some("5.10.4"))],
                ),
                scheme(
                    "urn:mpeg:dash:event:callback:2015",
                    "DASH callback",
                    "The event requests a callback at its presentation time.",
                    &[DASH.reference(RefRole::ValueTable, Some("5.10.4.5"))],
                ),
                scheme(
                    "urn:mpeg:dash:event:ttfn:2016",
                    "Presentation termination",
                    "The event signals the end of the presentation.",
                    &[DASH.reference(RefRole::ValueTable, Some("5.10.4.6"))],
                ),
                scheme(
                    scte35_formats::SCTE35_SCHEME_ID_URI,
                    "SCTE 35 binary",
                    "The message carries a complete binary splice_info_section.",
                    SCTE,
                ),
                scheme(
                    "urn:scte:scte35:2013:xml",
                    "SCTE 35 XML",
                    "An XML Signal carries a SpliceInfoSection or Binary element.",
                    SCTE,
                ),
                scheme(
                    "urn:scte:scte35:2014:xml+bin",
                    "SCTE 35 binary in XML",
                    "An XML Signal contains the splice message in its Binary element.",
                    SCTE,
                ),
            ],
        );
        &TABLE
    };
}

/// Manifest-delivered timed event stream (<EventStream>).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_event_stream",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.10.2.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <EventStream> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <EventStream> skipped and recorded verbatim."
)]
pub struct EventStream {
    /// URI identifying the event scheme (EventStream@schemeIdUri).
    #[wire(
        values = EventScheme,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD EventStreamType")
    )]
    pub scheme_id_uri: String,
    /// Optional event qualifier defined by EventStream@schemeIdUri (@value).
    #[wire(domain = Contextual)]
    pub value: Option<String>,
    /// Clock ticks per second used for Event presentationTime and duration (@timescale).
    #[wire(domain = Numeric, unit = "ticks/s")]
    pub timescale: Option<u64>,
    /// Timed <Event> entries carried in this event stream.
    #[wire(domain = Structure)]
    pub events: Vec<DashEvent>,
}

/// Declaration of in-band emsg events carried in media segments (<InbandEventStream>).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_inband_event_stream",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.10.3.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <InbandEventStream> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <InbandEventStream> skipped and recorded verbatim."
)]
pub struct InbandEventStream {
    /// URI identifying the in-band event scheme (InbandEventStream@schemeIdUri).
    #[wire(
        values = EventScheme,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD EventStreamType")
    )]
    pub scheme_id_uri: String,
    /// Optional event qualifier defined by InbandEventStream@schemeIdUri (@value).
    #[wire(domain = Contextual)]
    pub value: Option<String>,
}

/// Inclusive HTTP byte range `"start-end"` for DASH byte-range attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_byte_range",
    spec = media_standards::ISO_23009_1_2026,
    syntax = "5.3.9.2.2"
)]
pub struct DashByteRange {
    /// Inclusive zero-based start byte offset.
    #[wire(domain = Numeric, unit = "bytes")]
    pub start: u64,
    /// Inclusive zero-based end byte offset, greater than or equal to start.
    #[wire(domain = Numeric, unit = "bytes")]
    pub end: u64,
}

impl DashByteRange {
    pub fn try_new(start: u64, end: u64) -> DashFormatResult<Self> {
        if start > end {
            return Err(DashFormatError::InvalidAttribute {
                name: "range",
                detail: "byte range start must be <= end",
                byte_offset: None,
            });
        }
        Ok(Self { start, end })
    }

    pub fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
    ) -> DashFormatResult<Self> {
        let trimmed = raw.trim();
        let Some((s_str, e_str)) = trimmed.split_once('-') else {
            return Err(DashFormatError::InvalidAttribute {
                name: "range",
                detail: "expected inclusive byte range start-end",
                byte_offset: c.byte_offset_of(raw),
            });
        };
        let start = c
            .try_map_uint_str(Self::F.start, s_str, |s| {
                if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(DashFormatError::InvalidAttribute {
                        name: "range",
                        detail: "expected unsigned integer byte range start",
                        byte_offset: None,
                    });
                }
                let v = s
                    .parse::<u64>()
                    .map_err(|e| DashFormatError::number("range.start", e))?;
                Ok((v, v))
            })
            .map_err(|e| e.at_byte(c.byte_offset_of(s_str)))?;
        let end = c
            .try_map_checked_uint_str(
                Self::F.end,
                e_str,
                |s| {
                    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(DashFormatError::InvalidAttribute {
                            name: "range",
                            detail: "expected unsigned integer byte range end",
                            byte_offset: None,
                        });
                    }
                    s.parse::<u64>()
                        .map_err(|e| DashFormatError::number("range.end", e))
                },
                |end| Self::try_new(start, end).map(|range| range.end),
            )
            .map_err(|e| e.at_byte(c.byte_offset_of(e_str)))?;
        Ok(Self { start, end })
    }

    pub fn parse(raw: &str) -> DashFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl FromStr for DashByteRange {
    type Err = DashFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TextInspect for DashByteRange {
    type Error = DashFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        Self::decode_from_cursor(cursor, raw)
    }
}

impl fmt::Display for DashByteRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.start, self.end)
    }
}

/// Initialization segment URL and optional byte range (<Initialization>).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_segment_initialization",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.3.9.2.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <Initialization> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <Initialization> skipped and recorded verbatim."
)]
pub struct SegmentInitialization {
    /// Optional source URL for the initialization segment (@sourceURL).
    #[wire(domain = Text)]
    pub source_url: Option<String>,
    /// Optional inclusive byte range containing the initialization segment (@range).
    #[wire(domain = Structure)]
    pub range: Option<DashByteRange>,
}

/// Base segment timing and byte-range index metadata (<SegmentBase>).
#[derive(Debug, Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "dash_segment_base",
    spec = media_standards::ISO_23009_1_2026,
    semantics = "5.3.9.2.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <SegmentBase> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <SegmentBase> skipped and recorded verbatim."
)]
pub struct SegmentBase {
    /// Media presentation timescale in ticks per second (@timescale).
    #[wire(domain = Numeric, unit = "ticks/s")]
    pub timescale: Option<u64>,
    /// Presentation time offset subtracted from media segment timestamps (@presentationTimeOffset).
    #[wire(domain = Numeric)]
    pub presentation_time_offset: Option<u64>,
    /// Inclusive byte range locating the segment index (sidx) box (@indexRange).
    #[wire(domain = Structure)]
    pub index_range: Option<DashByteRange>,
    /// Indicates whether indexRange covers all segment index boxes exactly (@indexRangeExact).
    #[wire(domain = Flag)]
    pub index_range_exact: Option<bool>,
    /// Optional initialization segment locator (<Initialization>).
    #[wire(domain = Structure)]
    pub initialization: Option<SegmentInitialization>,
}

impl SegmentBase {
    /// Merge `<SegmentBase>` across `Period -> AdaptationSet -> Representation`.
    pub fn resolve_hierarchy(
        period: Option<&Self>,
        adaptation_set: Option<&Self>,
        representation: Option<&Self>,
    ) -> Option<Self> {
        let mut merged: Option<Self> = None;
        for level in [period, adaptation_set, representation]
            .into_iter()
            .flatten()
        {
            match &mut merged {
                None => merged = Some(level.clone()),
                Some(acc) => {
                    if level.timescale.is_some() {
                        acc.timescale = level.timescale;
                    }
                    if level.presentation_time_offset.is_some() {
                        acc.presentation_time_offset = level.presentation_time_offset;
                    }
                    if level.index_range.is_some() {
                        acc.index_range = level.index_range;
                    }
                    if level.index_range_exact.is_some() {
                        acc.index_range_exact = level.index_range_exact;
                    }
                    if level.initialization.is_some() {
                        acc.initialization.clone_from(&level.initialization);
                    }
                }
            }
        }
        merged
    }
}

/// Deliverable encoded alternative of a media component (<Representation>).
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "dash_representation",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD RepresentationType"),
    semantics = "5.3.5.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <Representation> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <Representation> skipped and recorded verbatim."
)]
pub struct Representation {
    /// Identifier of this Representation within its Period (Representation@id).
    #[wire(
        domain = Identifier,
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD StringNoWhitespaceType"),
        note = "Required without whitespace. Only functionally identical Representations may share an identifier within a Period."
    )]
    pub id: String,
    /// Minimum hypothetical constant bit rate required to play this Representation (@bandwidth).
    #[wire(domain = Numeric, unit = "bps", note = "Required unsigned integer in bits per second.")]
    pub bandwidth: u64,
    /// Comma-separated RFC 6381 codec parameter strings (@codecs).
    #[wire(
        domain = Text,
        semantics = "5.3.7.2",
        reference(spec = media_standards::RFC6381, role = syntax),
        note = "May be inherited from AdaptationSet."
    )]
    pub codecs: Option<String>,
    /// MIME media type of the Representation container (@mimeType).
    #[wire(values = MediaTypeInfo, semantics = "5.3.7.2", note = "May be inherited from AdaptationSet.")]
    pub mime_type: Option<String>,
    /// Horizontal visual presentation size in pixels (@width).
    #[wire(domain = Numeric, unit = "px", semantics = "5.3.7.2")]
    pub width: Option<u32>,
    /// Vertical visual presentation size in pixels (@height).
    #[wire(domain = Numeric, unit = "px", semantics = "5.3.7.2")]
    pub height: Option<u32>,
    /// Video output frame rate as integer or rational num/den string (@frameRate).
    #[wire(domain = Numeric, unit = "fps", semantics = "5.3.7.2")]
    pub frame_rate: Option<String>,
    /// Audio sampling rate in Hz (@audioSamplingRate).
    #[wire(
        domain = Numeric,
        unit = "Hz",
        semantics = "5.3.7.2",
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD AudioSamplingRateType"),
        note = "One sampling frequency or a whitespace-separated pair specifying the minimum and maximum frequencies, in that order."
    )]
    pub audio_sampling_rate: Option<AudioSamplingRate>,
    /// Audio channel layout descriptors (<AudioChannelConfiguration>).
    #[wire(
        domain = Structure,
        semantics = "5.3.7.2",
        reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.8.5.4")
    )]
    pub audio_channel_configurations: Vec<AudioChannelConfiguration>,
    /// Content protection descriptors declared on this Representation (<ContentProtection>).
    #[wire(domain = Structure, semantics = "5.8.5.2")]
    pub content_protections: Vec<ContentProtection>,
    /// In-band event stream declarations for this Representation (<InbandEventStream>).
    #[wire(domain = Structure, semantics = "5.10.3.2")]
    pub inband_event_streams: Vec<InbandEventStream>,
    /// Representation-level BaseURL resolved against enclosing BaseURLs (<BaseURL>).
    #[wire(domain = Text, semantics = "5.6")]
    pub base_url: Option<String>,
    /// Representation-level SegmentBase overriding inherited Period/AdaptationSet values (<SegmentBase>).
    #[wire(domain = Structure, semantics = "5.3.9.2.2")]
    pub segment_base: Option<SegmentBase>,
    /// Representation-level SegmentTemplate overriding inherited Period/AdaptationSet templates (<SegmentTemplate>).
    #[wire(domain = Structure, semantics = "5.3.9.4.2")]
    pub segment_template: Option<SegmentTemplate>,
}

// startWithSAP bounds the SAP type at each segment start. It is not an
// observation of a particular access point in a segment index.
wire_codec::value_table! {
    StartWithSap, "dash.start_with_sap", media_standards::ISO_23009_1_2026, "5.3.7.2",
    [
        (Exact(0), Unspecified, "No guarantee", "No stream access point is guaranteed at a segment start."),
        (Exact(1), Assigned, "SAP type 1", "Each segment or segment sequence starts with a type 1 SAP."),
        (Exact(2), Assigned, "SAP type 1 or 2", "The starting SAP type is at most 2."),
        (Exact(3), Assigned, "SAP type 1 to 3", "The starting SAP type is at most 3."),
        (Exact(4), Assigned, "SAP type 1 to 4", "The starting SAP type is at most 4."),
        (Exact(5), Assigned, "SAP type 1 to 5", "The starting SAP type is at most 5."),
        (Exact(6), Assigned, "SAP type 1 to 6", "Any defined SAP type may start each segment or segment sequence."),
    ]
}

/// Set of interchangeable encoded versions of one or more media content components (<AdaptationSet>).
#[derive(Debug, Clone, Default, PartialEq, WireSchema)]
#[wire(
    name = "dash_adaptation_set",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD AdaptationSetType"),
    semantics = "5.3.3.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <AdaptationSet> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <AdaptationSet> skipped and recorded verbatim."
)]
pub struct AdaptationSet {
    /// Unique unsigned integer identifier within the Period (AdaptationSet@id).
    #[wire(domain = Identifier)]
    pub id: Option<u32>,
    /// Top-level media content type of the AdaptationSet (@contentType).
    #[wire(values = ContentType, reference(spec = media_standards::RFC6838, role = informative))]
    pub content_type: Option<ContentType>,
    /// Default MIME media type inherited by contained Representations (@mimeType).
    #[wire(values = MediaTypeInfo, semantics = "5.3.7.2")]
    pub mime_type: Option<String>,
    /// Default comma-separated RFC 6381 codec strings inherited by contained Representations (@codecs).
    #[wire(
        domain = Text,
        semantics = "5.3.7.2",
        reference(spec = media_standards::RFC6381, role = syntax)
    )]
    pub codecs: Option<String>,
    /// Default video frame rate as integer or rational num/den string (@frameRate).
    #[wire(domain = Numeric, unit = "fps", semantics = "5.3.7.2")]
    pub frame_rate: Option<String>,
    /// Default audio sampling rate in Hz (@audioSamplingRate).
    #[wire(
        domain = Numeric,
        unit = "Hz",
        semantics = "5.3.7.2",
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD AudioSamplingRateType"),
        note = "One sampling frequency or a whitespace-separated pair specifying the minimum and maximum frequencies, in that order."
    )]
    pub audio_sampling_rate: Option<AudioSamplingRate>,
    /// Default audio channel layout descriptors (<AudioChannelConfiguration>).
    #[wire(
        domain = Structure,
        semantics = "5.3.7.2",
        reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "5.8.5.4")
    )]
    pub audio_channel_configurations: Vec<AudioChannelConfiguration>,
    /// Content protection descriptors inherited by contained Representations (<ContentProtection>).
    #[wire(domain = Structure, semantics = "5.8.5.2")]
    pub content_protections: Vec<ContentProtection>,
    /// Media content role descriptors for this AdaptationSet (<Role>).
    #[wire(domain = Structure, semantics = "5.8.5.5")]
    pub roles: Vec<Role>,
    /// In-band event stream declarations for this AdaptationSet (<InbandEventStream>).
    #[wire(domain = Structure, semantics = "5.10.3.2")]
    pub inband_event_streams: Vec<InbandEventStream>,
    /// Indicates whether segment boundaries align across Representations for seamless switching (@segmentAlignment).
    #[wire(domain = Flag, note = "Defaults to false when omitted.")]
    pub segment_alignment: Option<bool>,
    /// Upper bound on the type of Stream Access Point at the start of each segment or segment sequence (@startWithSAP).
    #[wire(
        values = StartWithSap,
        semantics = "5.3.7.2",
        reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD SAPType"),
        note = "Values 1 through 6 provide an upper bound. Zero makes no guarantee."
    )]
    pub start_with_sap: Option<u8>,
    /// Language code for the media content in RFC 5646 format (@lang).
    #[wire(domain = Text)]
    pub lang: Option<String>,
    /// AdaptationSet-level BaseURL resolved against enclosing BaseURLs (<BaseURL>).
    #[wire(domain = Text, semantics = "5.6")]
    pub base_url: Option<String>,
    /// AdaptationSet-level SegmentBase inherited by contained Representations (<SegmentBase>).
    #[wire(domain = Structure, semantics = "5.3.9.2.2")]
    pub segment_base: Option<SegmentBase>,
    /// AdaptationSet-level SegmentTemplate inherited by contained Representations (<SegmentTemplate>).
    #[wire(domain = Structure, semantics = "5.3.9.4.2")]
    pub segment_template: Option<SegmentTemplate>,
    /// Contained <Representation> alternatives.
    #[wire(domain = Structure, semantics = "5.3.5.2", reference(spec = media_standards::ISO_23009_1_2026, role = informative, clause = "3.1.43"))]
    pub representations: Vec<Representation>,
}

/// Temporal interval of a DASH Media Presentation (<Period>).
#[derive(Debug, Clone, Default, PartialEq, WireSchema)]
#[wire(
    name = "dash_period",
    spec = media_standards::ISO_23009_1_2026,
    reference(spec = media_standards::DASH_MPD_XSD_6, role = syntax, clause = "XSD PeriodType"),
    semantics = "5.3.2.2"
)]
#[wire_transient(
    unknown_attribute,
    local,
    doc = "Unrecognized attribute on <Period> preserved verbatim."
)]
#[wire_transient(
    unknown_element,
    local,
    doc = "Unrecognized child element inside <Period> skipped and recorded verbatim."
)]
pub struct Period {
    /// Optional identifier unique within the MPD (Period@id).
    #[wire(domain = Identifier)]
    pub id: Option<String>,
    /// Period start time relative to the start of the Media Presentation (Period@start).
    #[wire(
        domain = Structure,
        note = "Optional xs:duration; derived from previous Period end or PT0S for the first static Period when omitted."
    )]
    pub start: Option<IsoDuration>,
    /// Duration of this Period (Period@duration).
    #[wire(
        domain = Structure,
        note = "Optional xs:duration; derived from next Period@start or MPD@mediaPresentationDuration when omitted."
    )]
    pub duration: Option<IsoDuration>,
    /// Period-level BaseURL resolved against MPD-level BaseURL (<BaseURL>).
    #[wire(domain = Text, semantics = "5.6")]
    pub base_url: Option<String>,
    /// Period-level SegmentBase inherited by AdaptationSets and Representations (<SegmentBase>).
    #[wire(domain = Structure, semantics = "5.3.9.2.2")]
    pub segment_base: Option<SegmentBase>,
    /// Period-level SegmentTemplate inherited by AdaptationSets and Representations (<SegmentTemplate>).
    #[wire(domain = Structure, semantics = "5.3.9.4.2")]
    pub segment_template: Option<SegmentTemplate>,
    /// Service descriptions that override MPD-level descriptions of the same scope for this Period.
    #[wire(domain = Structure, rename = "service_description", semantics = "5.3.2.2", reference(spec = media_standards::ISO_23009_1_2026, role = semantics, clause = "Annex K.4.2.1"))]
    pub service_descriptions: Vec<ServiceDescription>,
    /// Manifest-level timed event streams active during this Period (<EventStream>).
    #[wire(domain = Structure, semantics = "5.10.2.2")]
    pub event_streams: Vec<EventStream>,
    /// Contained <AdaptationSet> elements.
    #[wire(domain = Structure, semantics = "5.3.3.2", reference(spec = media_standards::ISO_23009_1_2026, role = informative, clause = "3.1.3"))]
    pub adaptation_sets: Vec<AdaptationSet>,
}

pub(crate) fn validate_representation_id(value: &str) -> DashFormatResult<()> {
    if value.is_empty() || value.contains(char::is_whitespace) {
        return Err(DashFormatError::InvalidAttribute {
            name: "Representation@id",
            detail: "expected a non-empty identifier without whitespace",
            byte_offset: None,
        });
    }
    Ok(())
}

pub(crate) fn validate_start_with_sap(value: u8) -> DashFormatResult<()> {
    if value > 6 {
        return Err(DashFormatError::InvalidAttribute {
            name: "startWithSAP",
            detail: "SAP type must be in 0..=6",
            byte_offset: None,
        });
    }
    Ok(())
}

impl Period {
    /// Check the effective template at each leaf (§§5.3.9.2.1–2). A higher
    /// level can supply endSubNumber while a lower one supplies k, or vice versa.
    pub(crate) fn validate_template_timing(&self) -> DashFormatResult<()> {
        fn check(levels: [Option<&SegmentTemplate>; 3]) -> DashFormatResult<()> {
            let mut duration = None;
            let mut end_sub_number = None;
            let mut has_k = false;
            let mut has_timeline = false;
            for level in levels.into_iter().flatten() {
                if level.duration.is_some() {
                    duration = Some(level);
                }
                if level.end_sub_number.is_some() {
                    end_sub_number = Some(level);
                }
                has_k |= level.k.is_some();
                has_timeline |= !level.timeline.is_empty();
            }
            if let Some(template) = end_sub_number
                && (!has_k || has_timeline)
            {
                return Err(DashFormatError::InvalidAttribute {
                    name: "SegmentTemplate@endSubNumber",
                    detail: "endSubNumber requires an explicit k and no SegmentTimeline",
                    byte_offset: template.offsets.end_sub_number,
                });
            }
            if has_timeline && let Some(template) = duration {
                return Err(DashFormatError::InvalidAttribute {
                    name: "SegmentTemplate@duration",
                    detail: "duration and SegmentTimeline are mutually exclusive, including inherited values",
                    byte_offset: template.offsets.duration,
                });
            }
            Ok(())
        }
        let period = self.segment_template.as_ref();
        if self.adaptation_sets.is_empty() {
            return check([period, None, None]);
        }
        for set in &self.adaptation_sets {
            let adaptation = set.segment_template.as_ref();
            if set.representations.is_empty() {
                check([period, adaptation, None])?;
            }
            for representation in &set.representations {
                check([period, adaptation, representation.segment_template.as_ref()])?;
            }
        }
        Ok(())
    }
}
