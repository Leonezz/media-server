use std::{ops::Range, str::FromStr};

use analyzer_core::{AnalysisSession, FrameId, MediaFrame, TrackId};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use crate::ProbeError;

pub fn parse_offset(text: &str) -> Result<usize, &'static str> {
    text.strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .map_or_else(|| text.parse(), |hex| usize::from_str_radix(hex, 16))
        .map_err(|_| "expected a positive or zero decimal or hex offset")
}

pub fn require_track(s: &AnalysisSession, track: Option<u32>) -> Result<(), ProbeError> {
    if track.is_some_and(|id| s.track(TrackId(id)).is_none()) {
        return Err(ProbeError::Usage("track does not exist, see info"));
    }
    Ok(())
}

/// A paired opacity track contributes to the primary picture. Keep the
/// physical stream addressable for explicit inspection and comparison.
pub fn matches_media_track(s: &AnalysisSession, track: Option<u32>, id: TrackId) -> bool {
    track.map_or_else(|| !s.is_paired_auxiliary(id), |wanted| wanted == id.0)
}

/// A paired auxiliary track is reachable only by explicit track selection.
/// Its samples have clocks but never count as independent colour releases.
/// Follow the instruction rather than the record that released its picture.
pub fn has_presentation_sample(s: &AnalysisSession, f: &MediaFrame) -> bool {
    let graph = s.presentation();
    graph.has_display(f.id) != Some(false)
        || (s.is_paired_auxiliary(f.track_id)
            && graph
                .actions_for_record(f.id)
                .any(|action| graph.instruction_display(action.id).is_some()))
}

pub fn media_track(
    s: &AnalysisSession,
    track: Option<u32>,
    kind: analyzer_core::TrackKind,
) -> Result<TrackId, ProbeError> {
    require_track(s, track)?;
    let mut matches = s.tracks.iter().filter(|t| {
        t.kind == kind
            && matches_media_track(s, track, t.id)
            && (track.is_some() || s.indexed_samples(t.id) > 0)
    });
    let first = matches
        .next()
        .ok_or(ProbeError::Unavailable("no matching media track"))?;
    if matches.next().is_some() {
        return Err(ProbeError::Usage(
            "select --track to disambiguate multiple media tracks",
        ));
    }
    Ok(first.id)
}

pub fn record(s: &AnalysisSession, id: u32, track: Option<u32>) -> Result<&MediaFrame, ProbeError> {
    let frame = s
        .frame(FrameId(id))
        .ok_or(ProbeError::Usage("record does not exist"))?;
    if track.is_some_and(|t| t != frame.track_id.0) {
        return Err(ProbeError::Usage("record belongs to another track"));
    }
    Ok(frame)
}

/// Work in integer microseconds throughout the CLI. Do not round a window's
/// boundary or accept a time unit implicitly.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Time(pub i64);

impl FromStr for Time {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = "expected a time such as 5s, 1.25s, 25ms or 100us (microsecond precision)";
        let (value, digits) = [("us", 0u32), ("ms", 3), ("s", 6)]
            .into_iter()
            .find_map(|(suffix, digits)| value.strip_suffix(suffix).map(|s| (s, digits)))
            .ok_or(invalid)?;
        let negative = value.starts_with('-');
        let unsigned = value.strip_prefix('-').unwrap_or(value);
        let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
        if !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
            || whole.is_empty()
            || unsigned.ends_with('.')
            || fraction.len() > digits as usize
        {
            return Err(invalid);
        }
        let scaled = format!("{whole}{fraction}")
            .parse::<i128>()
            .map_err(|_| invalid)?
            .checked_mul(10_i128.pow(digits - fraction.len() as u32))
            .ok_or(invalid)?;
        let signed = if negative { -scaled } else { scaled };
        Ok(Self(i64::try_from(signed).map_err(|_| invalid)?))
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Clock {
    #[default]
    Pts,
    Dts,
    Arrival,
}

impl Clock {
    pub fn read(self, s: &AnalysisSession, frame: &MediaFrame) -> Option<i64> {
        match self {
            Self::Pts => s.presentation_time_us(frame.id),
            Self::Dts => s.decode_time_us(frame.id),
            Self::Arrival => s.earliest_arrival_us(frame.id),
        }
    }

    pub fn check(self, s: &AnalysisSession) -> Result<(), ProbeError> {
        match self {
            Self::Arrival if !s.has_packet_arrivals => Err(ProbeError::Unavailable(
                "packet arrival times were not captured",
            )),
            Self::Dts if !s.has_decode_clock() => {
                Err(ProbeError::Unavailable("this input has no decode clock"))
            }
            Self::Pts if !s.frames.iter().any(|f| self.read(s, f).is_some()) => Err(
                ProbeError::Unavailable("this input has no presentation clock"),
            ),
            _ => Ok(()),
        }
    }
}

/// A conflicting selector can suppress Clap's required argument check.
/// Validate the pair before opening the recording or starting a plan.
pub fn validate_time_clock(time: Option<Time>, clock: Option<Clock>) -> Result<(), ProbeError> {
    if clock.is_some() && time.is_none() {
        return Err(ProbeError::Usage("--clock requires --time"));
    }
    Ok(())
}

/// Resolve a point on a single media track. Never silently pick one of
/// several tracks or substitute a different clock.
pub fn at_time(
    s: &AnalysisSession,
    track: Option<u32>,
    time: Time,
    clock: Clock,
) -> Result<&MediaFrame, ProbeError> {
    require_track(s, track)?;
    clock.check(s)?;
    let mut tracks = s.tracks.iter().filter(|t| {
        matches_media_track(s, track, t.id) && (track.is_some() || s.indexed_samples(t.id) != 0)
    });
    let t = tracks
        .next()
        .ok_or(ProbeError::Unavailable("no indexed media track"))?;
    if tracks.next().is_some() {
        return Err(ProbeError::Usage("select one --track for a time lookup"));
    }
    s.track_frames(t.id)
        .iter()
        .filter_map(|id| s.frame(*id))
        .filter(|f| {
            matches!(
                f.kind,
                analyzer_core::FrameKind::VideoKey
                    | analyzer_core::FrameKind::VideoDelta
                    | analyzer_core::FrameKind::Audio
                    | analyzer_core::FrameKind::Unit
            )
        })
        .filter(|f| clock != Clock::Pts || has_presentation_sample(s, f))
        .filter_map(|f| Some((clock.read(s, f)?.abs_diff(time.0), f)))
        .min_by_key(|p| p.0)
        .map(|p| p.1)
        .ok_or(ProbeError::Unavailable(
            "no matching timed record on this track",
        ))
}

pub fn parse_records(text: &str) -> Result<Range<u32>, &'static str> {
    let invalid = "expected a nonempty half-open range, e.g. 100..200";
    let (a, b) = text.split_once("..").ok_or(invalid)?;
    let range = a.parse().map_err(|_| invalid)?..b.parse().map_err(|_| invalid)?;
    (!range.is_empty()).then_some(range).ok_or(invalid)
}

#[derive(Args, Debug, Clone, Default, Serialize)]
pub struct Selection {
    /// Zero-based analyzer track, independent of container track IDs.
    #[arg(long)]
    pub track: Option<u32>,
    /// Session-wide record index.
    #[arg(long, visible_alias = "frame", conflicts_with = "records")]
    pub record: Option<u32>,
    /// Half-open record range, e.g. 100..200.
    #[arg(long, value_parser=parse_records)]
    pub records: Option<Range<u32>>,
    /// Inclusive time lower bound (e.g. 5s, 15ms).
    #[arg(long, allow_hyphen_values = true)]
    #[serde(rename = "from_us")]
    pub from: Option<Time>,
    /// Exclusive time upper bound.
    #[arg(long, allow_hyphen_values = true)]
    #[serde(rename = "to_us")]
    pub to: Option<Time>,
    /// Time axis for --from and --to (default pts).
    #[arg(long, value_enum)]
    pub clock: Option<Clock>,
}

impl Selection {
    pub fn timed(&self) -> bool {
        self.from.is_some() || self.to.is_some()
    }

    pub fn constrained(&self) -> bool {
        self.track.is_some() || self.record.is_some() || self.records.is_some() || self.timed()
    }

    pub fn validate(&self) -> Result<(), ProbeError> {
        if self.from.zip(self.to).is_some_and(|(a, b)| a.0 >= b.0) {
            return Err(ProbeError::Usage("--from must precede --to"));
        }
        if !self.timed() && self.clock.is_some() {
            return Err(ProbeError::Usage("--clock requires a time range"));
        }
        Ok(())
    }

    pub fn check(&self, s: &AnalysisSession) -> Result<(), ProbeError> {
        require_track(s, self.track)?;
        if let Some(id) = self.record {
            record(s, id, self.track)?;
        }
        if self.timed() {
            self.clock.unwrap_or_default().check(s)?;
        }
        Ok(())
    }

    pub fn matches(&self, s: &AnalysisSession, frame: &MediaFrame) -> bool {
        self.matches_row(frame, |clock| clock.read(s, frame))
    }

    pub fn matches_row(&self, frame: &MediaFrame, time: impl FnOnce(Clock) -> Option<i64>) -> bool {
        if self.track.is_some_and(|t| t != frame.track_id.0)
            || self.record.is_some_and(|id| id != frame.id.0)
            || self
                .records
                .as_ref()
                .is_some_and(|r| !r.contains(&frame.id.0))
        {
            return false;
        }
        !self.timed() || time(self.clock.unwrap_or_default()).is_some_and(|v| self.contains_time(v))
    }

    pub fn matches_issue(
        &self,
        s: &AnalysisSession,
        issue: &analyzer_core::DiagnosticIssue,
    ) -> bool {
        let accept = |id| s.frame(id).is_some_and(|f| self.matches(s, f));
        !self.constrained()
            || issue.frame_id.is_some_and(accept)
            || issue.frame_id.is_none()
                && issue
                    .packet_id
                    .and_then(|id| s.packet(id))
                    .is_some_and(|p| p.all_frame_ids().any(accept))
    }

    pub fn contains_time(&self, us: i64) -> bool {
        self.from.is_none_or(|a| a.0 <= us) && self.to.is_none_or(|b| us < b.0)
    }
}

#[derive(Args, Debug, Clone)]
pub struct Page {
    /// Maximum rows to return (up to 10000).
    #[arg(long, default_value_t=100, value_parser=clap::value_parser!(u32).range(1..=10_000))]
    pub limit: u32,
    /// Resume at this zero-based offset in the same filtered result.
    #[arg(long, default_value_t = 0)]
    pub cursor: usize,
}

impl Page {
    pub fn collect(&self, rows: impl IntoIterator<Item = Value>) -> Value {
        self.collect_with(rows, std::convert::identity)
    }

    /// Project only rows in this page. Skipped rows and the lookahead do
    /// not contribute to page-local evidence or diagnostics.
    pub fn collect_with<T>(
        &self,
        rows: impl IntoIterator<Item = T>,
        project: impl FnMut(T) -> Value,
    ) -> Value {
        self.project(rows.into_iter().skip(self.cursor), project)
    }

    /// Each group carries its exact length. Skip entire groups before
    /// enumerating rows, even when many groups share the same backing data.
    pub fn collect_grouped<T, I: Iterator<Item = T>>(
        &self,
        groups: impl IntoIterator<Item = (usize, I)>,
        project: impl FnMut(T) -> Value,
    ) -> Value {
        let mut skip = self.cursor;
        let rows = groups
            .into_iter()
            .filter_map(move |(count, rows)| {
                if skip >= count {
                    skip -= count;
                    None
                } else {
                    Some(rows.skip(std::mem::take(&mut skip)))
                }
            })
            .flatten();
        self.project(rows, project)
    }

    fn project<T>(
        &self,
        mut iter: impl Iterator<Item = T>,
        project: impl FnMut(T) -> Value,
    ) -> Value {
        let rows = iter
            .by_ref()
            .take(self.limit as usize)
            .map(project)
            .collect::<Vec<_>>();
        let next = iter
            .next()
            .and_then(|_| self.cursor.checked_add(rows.len()));
        json!({"rows":rows, "next_cursor":next})
    }
}
