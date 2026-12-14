//! Strongly-typed ISO/IEC 23009-1 MPEG-DASH & LL-DASH MPD data structures.

use std::{fmt, str::FromStr};

use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::{DashFormatError, DashFormatResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum MpdType {
    #[inspect(label = "static")]
    Static,
    #[inspect(label = "dynamic")]
    Dynamic,
}

impl MpdType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Dynamic => "dynamic",
        }
    }

    pub fn parse(raw: &str) -> DashFormatResult<Self> {
        match raw.trim() {
            "static" => Ok(Self::Static),
            "dynamic" => Ok(Self::Dynamic),
            other => Err(DashFormatError::InvalidAttribute {
                name: "type".to_owned(),
                detail: format!("expected `static` or `dynamic`, got `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, InspectLabel)]
pub enum ContentType {
    #[inspect(label = "video")]
    Video,
    #[inspect(label = "audio")]
    Audio,
    #[inspect(label = "text")]
    Text,
    #[inspect(label = "muxed")]
    Muxed,
    Other(String),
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

/// ISO 8601 `xs:duration` (`P[nD]T[nH][nM][n[.n]S]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, WireSchema)]
#[wire(name = "dash_iso_duration")]
pub struct IsoDuration {
    #[wire(unit = "s")]
    pub seconds: f64,
}

impl IsoDuration {
    pub fn from_secs_f64(seconds: f64) -> Self {
        Self {
            seconds: if seconds.is_finite() && seconds >= 0.0 {
                seconds
            } else {
                0.0
            },
        }
    }

    pub fn from_millis(ms: u64) -> Self {
        Self {
            seconds: (ms as f64) / 1000.0,
        }
    }

    pub fn as_secs_f64(self) -> f64 {
        self.seconds
    }

    pub fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
    ) -> DashFormatResult<Self> {
        let secs = c.try_map_float_str(Self::F.seconds, raw, |s| {
            let parsed = parse_iso8601_duration(s)?;
            Ok::<_, DashFormatError>((parsed, parsed))
        })?;
        Ok(Self { seconds: secs })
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
        Self::decode_from_cursor(cursor, raw)
    }
}

impl fmt::Display for IsoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PT{}S", format_decimal(self.seconds))
    }
}

pub(crate) fn format_decimal(val: f64) -> String {
    let formatted = format!("{val:.6}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_iso8601_duration(raw: &str) -> DashFormatResult<f64> {
    let s = raw.trim();
    let Some(rest) = s.strip_prefix('P') else {
        return Err(DashFormatError::InvalidDuration(raw.to_owned()));
    };
    if rest.is_empty() {
        return Err(DashFormatError::InvalidDuration(raw.to_owned()));
    }

    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => {
            if t.is_empty() {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            (d, Some(t))
        }
        None => (rest, None),
    };

    let mut total_secs = 0.0f64;
    let mut saw_component = false;

    if !date_part.is_empty() {
        let mut num_start = 0usize;
        for (i, ch) in date_part.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                continue;
            }
            if i == num_start {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            let val: f64 = date_part[num_start..i]
                .parse()
                .map_err(|_| DashFormatError::InvalidDuration(raw.to_owned()))?;
            if !val.is_finite() || val < 0.0 {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            let factor = match ch {
                'Y' => 365.0 * 86_400.0,
                'M' => 30.0 * 86_400.0,
                'W' => 7.0 * 86_400.0,
                'D' => 86_400.0,
                _ => return Err(DashFormatError::InvalidDuration(raw.to_owned())),
            };
            total_secs += val * factor;
            saw_component = true;
            num_start = i + ch.len_utf8();
        }
        if num_start != date_part.len() {
            return Err(DashFormatError::InvalidDuration(raw.to_owned()));
        }
    }

    if let Some(t) = time_part {
        let mut num_start = 0usize;
        for (i, ch) in t.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                continue;
            }
            if i == num_start {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            let val: f64 = t[num_start..i]
                .parse()
                .map_err(|_| DashFormatError::InvalidDuration(raw.to_owned()))?;
            if !val.is_finite() || val < 0.0 {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            let factor = match ch {
                'H' => 3_600.0,
                'M' => 60.0,
                'S' => 1.0,
                _ => return Err(DashFormatError::InvalidDuration(raw.to_owned())),
            };
            total_secs += val * factor;
            saw_component = true;
            num_start = i + ch.len_utf8();
        }
        if num_start != t.len() {
            return Err(DashFormatError::InvalidDuration(raw.to_owned()));
        }
    }

    if !saw_component || !total_secs.is_finite() {
        return Err(DashFormatError::InvalidDuration(raw.to_owned()));
    }
    Ok(total_secs)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "dash_latency")]
#[wire_transient(unknown_attribute)]
pub struct Latency {
    #[wire(unit = "ms")]
    pub target_ms: Option<u64>,
    #[wire(unit = "ms")]
    pub min_ms: Option<u64>,
    #[wire(unit = "ms")]
    pub max_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "dash_service_description")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
pub struct ServiceDescription {
    pub id: Option<String>,
    pub latency: Option<Latency>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dash_utc_timing")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
pub struct UtcTiming {
    pub scheme_id_uri: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "dash_segment_timeline_entry")]
#[wire_transient(unknown_attribute)]
pub struct SegmentTimelineEntry {
    pub t: Option<u64>,
    pub d: u64,
    pub r: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, WireSchema)]
#[wire(name = "dash_segment_template")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
#[wire_scope(timeline_entry)]
pub struct SegmentTemplate {
    pub timescale: u64,
    pub duration: Option<u64>,
    pub start_number: u64,
    pub initialization: Option<String>,
    pub media: Option<String>,
    pub presentation_time_offset: Option<u64>,
    #[wire(unit = "s")]
    pub availability_time_offset: Option<f64>,
    pub availability_time_complete: Option<bool>,
    pub timeline: Vec<SegmentTimelineEntry>,
}

impl SegmentTemplate {
    pub fn resolve_initialization(&self, rep_id: &str) -> DashFormatResult<Option<String>> {
        self.initialization
            .as_deref()
            .map(|tpl| expand_segment_template(tpl, rep_id, Some(self.start_number), None))
            .transpose()
    }

    pub fn resolve_media(
        &self,
        rep_id: &str,
        number: u64,
        time: Option<u64>,
    ) -> DashFormatResult<Option<String>> {
        self.media
            .as_deref()
            .map(|tpl| expand_segment_template(tpl, rep_id, Some(number), time))
            .transpose()
    }
}

/// Expand ISO/IEC 23009-1 §5.3.9.4.4 `SegmentTemplate` URL identifiers
/// (`$RepresentationID$`, `$Number$`, `$Number%0Nd$`, `$Time$`, `$Time%0Nd$`, `$$`).
pub fn expand_segment_template(
    template: &str,
    rep_id: &str,
    number: Option<u64>,
    time: Option<u64>,
) -> DashFormatResult<String> {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;

    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let Some(end) = after.find('$') else {
            return Err(DashFormatError::InvalidTemplate(format!(
                "unclosed `$` in `{template}`"
            )));
        };
        let token = &after[..end];
        rest = &after[end + 1..];

        if token.is_empty() {
            out.push('$');
            continue;
        }
        if token == "RepresentationID" {
            out.push_str(rep_id);
            continue;
        }
        if let Some(fmt_spec) = token.strip_prefix("Number") {
            let num = number.ok_or_else(|| {
                DashFormatError::InvalidTemplate(format!(
                    "`$Number$` requested without segment number in `{template}`"
                ))
            })?;
            format_template_u64(&mut out, num, fmt_spec, template)?;
            continue;
        }
        if let Some(fmt_spec) = token.strip_prefix("Time") {
            let t = time.ok_or_else(|| {
                DashFormatError::InvalidTemplate(format!(
                    "`$Time$` requested without segment time in `{template}`"
                ))
            })?;
            format_template_u64(&mut out, t, fmt_spec, template)?;
            continue;
        }
        return Err(DashFormatError::InvalidTemplate(format!(
            "unsupported template identifier `${token}$` in `{template}`"
        )));
    }
    out.push_str(rest);
    Ok(out)
}

fn format_template_u64(
    out: &mut String,
    val: u64,
    fmt_spec: &str,
    template: &str,
) -> DashFormatResult<()> {
    use std::fmt::Write;
    if fmt_spec.is_empty() {
        let _ = write!(out, "{val}");
        return Ok(());
    }
    if let Some(width_str) = fmt_spec
        .strip_prefix("%0")
        .and_then(|s| s.strip_suffix('d'))
        && !width_str.is_empty()
        && let Ok(width) = width_str.parse::<usize>()
    {
        let _ = write!(out, "{val:0width$}");
        return Ok(());
    }
    if let Some(width_str) = fmt_spec.strip_prefix('%').and_then(|s| s.strip_suffix('d')) {
        if width_str.is_empty() {
            let _ = write!(out, "{val}");
            return Ok(());
        }
        if let Ok(width) = width_str.parse::<usize>() {
            let _ = write!(out, "{val:0width$}");
            return Ok(());
        }
    }
    Err(DashFormatError::InvalidTemplate(format!(
        "unsupported format specifier `{fmt_spec}` in `{template}`"
    )))
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "dash_representation")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
pub struct Representation {
    pub id: String,
    #[wire(unit = "bps")]
    pub bandwidth: u64,
    pub codecs: Option<String>,
    pub mime_type: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<String>,
    #[wire(unit = "Hz")]
    pub audio_sampling_rate: Option<u32>,
    pub base_url: Option<String>,
    pub segment_template: Option<SegmentTemplate>,
}

#[derive(Debug, Clone, Default, PartialEq, WireSchema)]
#[wire(name = "dash_adaptation_set")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
pub struct AdaptationSet {
    pub id: Option<u32>,
    pub content_type: Option<ContentType>,
    pub mime_type: Option<String>,
    pub codecs: Option<String>,
    pub segment_alignment: Option<bool>,
    pub start_with_sap: Option<u8>,
    pub lang: Option<String>,
    pub base_url: Option<String>,
    pub segment_template: Option<SegmentTemplate>,
    pub representations: Vec<Representation>,
}

#[derive(Debug, Clone, Default, PartialEq, WireSchema)]
#[wire(name = "dash_period")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
pub struct Period {
    pub id: Option<String>,
    pub start: Option<IsoDuration>,
    pub duration: Option<IsoDuration>,
    pub base_url: Option<String>,
    pub adaptation_sets: Vec<AdaptationSet>,
}
