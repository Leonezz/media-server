use std::{collections::HashMap, ops::Range};

use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, MediaTrack, TrackId, TrackKind,
};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Pair, Records, Sources};
use crate::{
    ProbeError,
    output::Report,
    query,
    selection::{self, Clock, Page, Time},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Alignment {
    #[default]
    Pts,
    Dts,
    Arrival,
    Record,
}

impl Alignment {
    fn clock(self) -> Option<Clock> {
        Some(match self {
            Self::Pts => Clock::Pts,
            Self::Dts => Clock::Dts,
            Self::Arrival => Clock::Arrival,
            Self::Record => return None,
        })
    }

    fn read(self, s: &AnalysisSession, f: &MediaFrame) -> Option<i64> {
        if self == Self::Pts && s.presentation().has_display(f.id) == Some(false) {
            return None;
        }
        self.clock()
            .map_or(Some(i64::from(f.id.0)), |c| c.read(s, f))
    }
}

#[derive(Args)]
pub(super) struct Matching {
    /// Default pts. Compare frames by display time, other clocks by record.
    #[arg(long, value_enum)]
    align: Option<Alignment>,
    /// Reject clock matches with an absolute offset greater than this duration.
    #[arg(long)]
    tolerance: Option<Time>,
}

impl Matching {
    pub(super) fn axis(&self) -> Alignment {
        self.align.unwrap_or_default()
    }
    pub(super) fn validate(&self) -> Result<(), ProbeError> {
        if self
            .tolerance
            .is_some_and(|t| t.0 < 0 || self.axis() == Alignment::Record)
        {
            return Err(ProbeError::Usage(
                "--tolerance needs a clock and a nonnegative duration",
            ));
        }
        Ok(())
    }
}

fn media(f: &MediaFrame) -> Option<TrackKind> {
    match f.kind {
        FrameKind::VideoKey | FrameKind::VideoDelta => Some(TrackKind::Video),
        FrameKind::Audio => Some(TrackKind::Audio),
        _ => None,
    }
}

// An explicitly selected auxiliary video has a sample clock, even though
// the inventory does not advertise it as a standalone video track.
fn timing_kind(s: &AnalysisSession, track: &MediaTrack) -> TrackKind {
    if s.is_paired_auxiliary(track.id) {
        TrackKind::Video
    } else {
        track.kind
    }
}

/// Build once per comparison, with at most one entry for a given time and
/// media kind. Keep the earliest global ID as the deterministic tie breaker.
struct Index {
    axis: Alignment,
    tolerance: Option<Time>,
    rows: HashMap<TrackKind, Vec<(i64, FrameId)>>,
}

struct Hit {
    target: Option<FrameId>,
    reason: Option<&'static str>,
    delta: Option<i128>,
}

impl Hit {
    fn missing(reason: &'static str) -> Self {
        Self {
            target: None,
            reason: Some(reason),
            delta: None,
        }
    }
    fn describe(&self, axis: Alignment) -> Value {
        let delta = self
            .delta
            .map(|d| i64::try_from(d).map_or_else(|_| Value::String(d.to_string()), Value::from));
        json!({"axis":axis,"delta":delta,"unit":if axis==Alignment::Record{"records"}else{"us"},"reason":self.reason})
    }
}

impl Index {
    fn new(
        sources: &Sources<'_>,
        matching: &Matching,
        kinds: &[TrackKind],
    ) -> Result<Self, ProbeError> {
        let axis = matching.axis();
        if let Some(clock) = axis.clock() {
            clock.check(sources.left)?;
            clock.check(sources.right)?;
        }
        let s = sources.right;
        let mut rows = HashMap::new();
        for kind in kinds {
            let tracks = sources.right_tracks(*kind, axis)?;
            let mut ordered = Vec::new();
            for track in tracks {
                ordered.extend(s.track_frames(track.id).iter().filter_map(|id| {
                    let f = s.frame(*id)?;
                    media(f)?;
                    Some((axis.read(s, f)?, f.id))
                }));
            }
            ordered.sort_unstable();
            ordered.dedup_by_key(|r| r.0);
            rows.insert(*kind, ordered);
        }
        Ok(Self {
            axis,
            tolerance: matching.tolerance,
            rows,
        })
    }

    fn nearest(&self, s: &AnalysisSession, f: &MediaFrame) -> Hit {
        let Some(time) = self.axis.read(s, f) else {
            return Hit::missing("missing_clock");
        };
        let Some(entries) = media(f).and_then(|kind| self.rows.get(&kind)) else {
            return Hit::missing("no_matching_track");
        };
        let p = entries.partition_point(|r| r.0 < time);
        let Some(&(at, id)) = entries[p.saturating_sub(1)..entries.len().min(p + 1)]
            .iter()
            .min_by_key(|(v, id)| (v.abs_diff(time), *id))
        else {
            return Hit::missing("no_matching_record");
        };
        Hit::between(self.axis, self.tolerance, time, at, id)
    }
}

impl Hit {
    fn between(axis: Alignment, tolerance: Option<Time>, time: i64, at: i64, id: FrameId) -> Self {
        let delta = i128::from(at) - i128::from(time);
        if axis == Alignment::Record && delta != 0 {
            return Hit::missing("no_matching_record");
        }
        if tolerance.is_some_and(|limit| delta.abs() > i128::from(limit.0)) {
            return Hit {
                delta: Some(delta),
                ..Hit::missing("outside_tolerance")
            };
        }
        Hit {
            target: Some(id),
            delta: Some(delta),
            reason: None,
        }
    }

    fn records(self, left: FrameId, axis: Alignment) -> Result<Records, ProbeError> {
        Ok(Records {
            left,
            right: self.target.ok_or(ProbeError::Unavailable(
                "no corresponding right record within the alignment constraints",
            ))?,
            alignment: self.describe(axis),
        })
    }
}

impl Sources<'_> {
    fn right_tracks(
        &self,
        kind: TrackKind,
        axis: Alignment,
    ) -> Result<impl Iterator<Item = &MediaTrack>, ProbeError> {
        let s = self.right;
        let tracks = s.tracks.iter().filter(move |t| {
            timing_kind(s, t) == kind
                && s.indexed_samples(t.id) > 0
                && selection::matches_media_track(s, self.filter.right_track, t.id)
        });
        if axis != Alignment::Record && tracks.clone().nth(1).is_some() {
            return Err(ProbeError::Usage(
                "select --right-track to disambiguate clock matches",
            ));
        }
        Ok(tracks)
    }

    pub(super) fn pair(&self, pair: &Pair) -> Result<Records, ProbeError> {
        let left = selection::record(self.left, pair.left_record, self.filter.left_track)?;
        if let Some(id) = pair.right_record {
            let right = selection::record(self.right, id, self.filter.right_track)?;
            return Ok(Records {
                left: left.id,
                right: right.id,
                alignment: json!({"axis":"explicit"}),
            });
        }
        let kind = media(left).ok_or(ProbeError::Usage(
            "select an explicit --right-record for non-media records",
        ))?;
        let index = Index::new(self, &pair.matching, &[kind])?;
        index.nearest(self.left, left).records(left.id, index.axis)
    }

    /// A trigger can release several pictures. Resolve the occurrences once
    /// so the clock match and the decoder cannot pick different pictures.
    #[cfg(feature = "deep-analysis")]
    pub(super) fn frame_pair(
        &self,
        pair: &Pair,
    ) -> Result<(crate::video::Target, crate::video::Target, Records), ProbeError> {
        use crate::video::Target;
        let record = |s: &AnalysisSession, id, track| {
            Target::resolve(s, Some(id), None, None, track, None, Clock::Pts)
        };
        if pair.right_record.is_some() || pair.matching.axis() != Alignment::Pts {
            let ids = self.pair(pair)?;
            return Ok((
                record(self.left, ids.left.0, self.filter.left_track)?,
                record(self.right, ids.right.0, self.filter.right_track)?,
                ids,
            ));
        }
        let a = record(self.left, pair.left_record, self.filter.left_track)?;
        let missing =
            ProbeError::Unavailable("no presentation clock for the selected left picture");
        let time = a.pts_us(self.left).ok_or(missing)?;
        let track = self
            .right_tracks(TrackKind::Video, Alignment::Pts)?
            .next()
            .ok_or(ProbeError::Unavailable("no matching video track"))?;
        let b = Target::resolve(
            self.right,
            None,
            None,
            None,
            Some(track.id.0),
            Some(Time(time)),
            Clock::Pts,
        )?;
        let at = b.pts_us(self.right).ok_or(ProbeError::Unavailable(
            "no presentation clock for the matched right picture",
        ))?;
        let hit = Hit::between(Alignment::Pts, pair.matching.tolerance, time, at, b.record);
        Ok((a, b, hit.records(a.record, Alignment::Pts)?))
    }

    pub(super) fn timing(
        &self,
        matching: &Matching,
        records: Option<&Range<u32>>,
        from: Option<Time>,
        to: Option<Time>,
        page: &Page,
    ) -> Result<Report, ProbeError> {
        let left = self.left;
        let preferred = self
            .filter
            .right_track
            .and_then(|id| self.right.track(TrackId(id)))
            .map(|t| timing_kind(self.right, t));
        let kinds = [TrackKind::Video, TrackKind::Audio]
            .into_iter()
            .filter(|kind| {
                preferred.is_none_or(|v| v == *kind)
                    && left.tracks.iter().any(|t| {
                        timing_kind(left, t) == *kind
                            && selection::matches_media_track(left, self.filter.left_track, t.id)
                            && left.indexed_samples(t.id) > 0
                    })
            })
            .collect::<Vec<_>>();
        if kinds.is_empty() {
            return Err(ProbeError::Unavailable("no matching media tracks"));
        }
        let index = Index::new(self, matching, &kinds)?;
        let axis = index.axis;
        let mut selected = left
            .frames
            .iter()
            .filter(|f| {
                selection::matches_media_track(left, self.filter.left_track, f.track_id)
                    && media(f).is_some_and(|k| kinds.contains(&k))
                    && records.is_none_or(|r| r.contains(&f.id.0))
                    && (axis != Alignment::Pts
                        || left.presentation().has_display(f.id) != Some(false))
                    && (from.is_none() && to.is_none()
                        || axis.read(left, f).is_some_and(|t| {
                            from.is_none_or(|x| x.0 <= t) && to.is_none_or(|x| t < x.0)
                        }))
            })
            .skip(page.cursor);
        let mut missing = 0usize;
        let mut rows = Vec::new();
        for f in selected.by_ref().take(page.limit as usize) {
            let hit = index.nearest(left, f);
            let target = hit.target.and_then(|id| self.right.frame(id));
            missing += usize::from(target.is_none());
            rows.push(json!({"left":query::timing(left,f),"right":target.map(|v|query::timing(self.right,v)),
                "alignment":hit.describe(axis)}));
        }
        let next = selected
            .next()
            .and_then(|_| page.cursor.checked_add(rows.len()));
        let mut report = Report::new(
            "compare.timing",
            Some(left),
            json!({"align":axis,"records":records,
            "from_us":from,"to_us":to,"tolerance_us":matching.tolerance,"cursor":page.cursor,"limit":page.limit}),
            json!({"rows":rows,"next_cursor":next}),
        );
        if missing > 0 {
            report.partial(json!({"code":"unmatched_records","count":missing}));
        }
        Ok(report)
    }
}
