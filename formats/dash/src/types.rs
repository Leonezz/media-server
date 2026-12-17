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
    seconds: f64,
}

impl IsoDuration {
    pub fn try_from_secs_f64(seconds: f64) -> DashFormatResult<Self> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(DashFormatError::InvalidDuration(seconds.to_string()));
        }
        Ok(Self {
            seconds: if seconds == 0.0 { 0.0 } else { seconds },
        })
    }

    pub fn from_millis(ms: u64) -> Self {
        Self {
            seconds: (ms as f64) / 1000.0,
        }
    }

    pub fn as_secs_f64(self) -> f64 {
        self.seconds
    }

    pub(crate) fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
        value: &str,
    ) -> DashFormatResult<Self> {
        let secs = c.try_map_float_str(Self::F.seconds, raw, |_| {
            let parsed = Self::try_from_secs_f64(parse_iso8601_duration(value)?)?;
            Ok::<_, DashFormatError>((parsed.seconds, parsed.seconds))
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
        Self::decode_from_cursor(cursor, raw, raw)
    }
}

impl fmt::Display for IsoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PT{}S", format_decimal(self.seconds))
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

fn parse_unsigned_digits_f64(num_str: &str, allow_fraction: bool) -> Option<f64> {
    if num_str.is_empty() {
        return None;
    }
    if let Some((int_part, frac_part)) = num_str.split_once('.') {
        if !allow_fraction
            || int_part.is_empty()
            || frac_part.is_empty()
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
    } else if !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val = num_str.parse::<f64>().ok()?;
    (val.is_finite() && val >= 0.0).then_some(val)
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
        let mut last_rank = 0u8;
        for (i, ch) in date_part.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                continue;
            }
            let (rank, factor) = match ch {
                'Y' => (1u8, 365.0 * 86_400.0),
                'M' => (2u8, 30.0 * 86_400.0),
                'D' => (3u8, 86_400.0),
                _ => return Err(DashFormatError::InvalidDuration(raw.to_owned())),
            };
            if rank <= last_rank {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            let val = parse_unsigned_digits_f64(&date_part[num_start..i], false)
                .ok_or_else(|| DashFormatError::InvalidDuration(raw.to_owned()))?;
            last_rank = rank;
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
        let mut last_rank = 0u8;
        for (i, ch) in t.char_indices() {
            if ch.is_ascii_digit() || ch == '.' {
                continue;
            }
            let (rank, factor, allow_frac) = match ch {
                'H' => (1u8, 3_600.0, false),
                'M' => (2u8, 60.0, false),
                'S' => (3u8, 1.0, true),
                _ => return Err(DashFormatError::InvalidDuration(raw.to_owned())),
            };
            if rank <= last_rank {
                return Err(DashFormatError::InvalidDuration(raw.to_owned()));
            }
            let val = parse_unsigned_digits_f64(&t[num_start..i], allow_frac)
                .ok_or_else(|| DashFormatError::InvalidDuration(raw.to_owned()))?;
            last_rank = rank;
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

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "dash_segment_template")]
#[wire_transient(unknown_attribute)]
#[wire_transient(unknown_element)]
#[wire_scope(timeline_entry)]
pub struct SegmentTemplate {
    pub timescale: u64,
    #[wire(skip)]
    pub has_timescale: bool,
    pub duration: Option<u64>,
    pub start_number: u64,
    #[wire(skip)]
    pub has_start_number: bool,
    pub initialization: Option<String>,
    pub media: Option<String>,
    pub presentation_time_offset: Option<u64>,
    #[wire(unit = "s")]
    pub availability_time_offset: Option<f64>,
    pub availability_time_complete: Option<bool>,
    pub timeline: Vec<SegmentTimelineEntry>,
}

impl PartialEq for SegmentTemplate {
    fn eq(&self, other: &Self) -> bool {
        self.timescale == other.timescale
            && self.explicit_timescale().is_some() == other.explicit_timescale().is_some()
            && self.duration == other.duration
            && self.start_number == other.start_number
            && self.explicit_start_number().is_some() == other.explicit_start_number().is_some()
            && self.initialization == other.initialization
            && self.media == other.media
            && self.presentation_time_offset == other.presentation_time_offset
            && self.availability_time_offset == other.availability_time_offset
            && self.availability_time_complete == other.availability_time_complete
            && self.timeline == other.timeline
    }
}

impl Default for SegmentTemplate {
    fn default() -> Self {
        Self {
            timescale: 1,
            has_timescale: false,
            duration: None,
            start_number: 1,
            has_start_number: false,
            initialization: None,
            media: None,
            presentation_time_offset: None,
            availability_time_offset: None,
            availability_time_complete: None,
            timeline: Vec::new(),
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
    /// per ISO/IEC 23009-1 §5.3.9.2.2, overriding only explicitly present attributes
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
                    }
                }
            }
        }
        merged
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
        if let Some(fmt_spec) = token.strip_prefix("Bandwidth")
            && (fmt_spec.is_empty() || fmt_spec.starts_with('%'))
        {
            let bw = bandwidth.ok_or_else(|| {
                DashFormatError::InvalidTemplate(format!(
                    "`$Bandwidth$` requested without representation bandwidth in `{template}`"
                ))
            })?;
            format_template_u64(&mut out, bw, fmt_spec, template)?;
            continue;
        }
        if let Some(fmt_spec) = token.strip_prefix("Number")
            && (fmt_spec.is_empty() || fmt_spec.starts_with('%'))
        {
            let num = number.ok_or_else(|| {
                DashFormatError::InvalidTemplate(format!(
                    "`$Number$` requested without segment number in `{template}`"
                ))
            })?;
            format_template_u64(&mut out, num, fmt_spec, template)?;
            continue;
        }
        if let Some(fmt_spec) = token.strip_prefix("Time")
            && (fmt_spec.is_empty() || fmt_spec.starts_with('%'))
        {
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

const MAX_TEMPLATE_FORMAT_WIDTH: usize = 64;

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
    let Some(after_pct) = fmt_spec.strip_prefix('%') else {
        return Err(DashFormatError::InvalidTemplate(format!(
            "unsupported format specifier `{fmt_spec}` in `{template}`"
        )));
    };
    if after_pct.is_empty() {
        return Err(DashFormatError::InvalidTemplate(format!(
            "incomplete format specifier `{fmt_spec}` in `{template}`"
        )));
    }
    let conv = after_pct.as_bytes()[after_pct.len() - 1] as char;
    if !matches!(conv, 'd' | 'i' | 'u' | 'x' | 'X' | 'o') {
        return Err(DashFormatError::InvalidTemplate(format!(
            "unsupported format specifier `{fmt_spec}` in `{template}`"
        )));
    }
    let width_part = &after_pct[..after_pct.len() - 1];
    let width = if width_part.is_empty() {
        0usize
    } else {
        if !width_part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DashFormatError::InvalidTemplate(format!(
                "invalid format width `{fmt_spec}` in `{template}`"
            )));
        }
        let parsed = width_part.parse::<usize>().map_err(|_| {
            DashFormatError::InvalidTemplate(format!(
                "format width overflow `{fmt_spec}` in `{template}`"
            ))
        })?;
        if parsed > MAX_TEMPLATE_FORMAT_WIDTH {
            return Err(DashFormatError::InvalidTemplate(format!(
                "format width {parsed} exceeds max {MAX_TEMPLATE_FORMAT_WIDTH} in `{template}`"
            )));
        }
        parsed
    };
    match conv {
        'd' | 'i' | 'u' => {
            let _ = write!(out, "{val:0width$}");
        }
        'x' => {
            let _ = write!(out, "{val:0width$x}");
        }
        'X' => {
            let _ = write!(out, "{val:0width$X}");
        }
        'o' => {
            let _ = write!(out, "{val:0width$o}");
        }
        _ => unreachable!(),
    }
    Ok(())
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
    pub frame_rate: Option<String>,
    #[wire(unit = "Hz")]
    pub audio_sampling_rate: Option<u32>,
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
    pub segment_template: Option<SegmentTemplate>,
    pub adaptation_sets: Vec<AdaptationSet>,
}
