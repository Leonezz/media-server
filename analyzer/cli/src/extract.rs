//! Preview and write the same clip. Endpoints in the CLI's --records and
//! time filters are half-open. The container planner takes inclusive IDs.
use std::{ops::Range, path::PathBuf};

use analyzer_core::{
    AnalysisSession, ExportCapability, ExportRange, ExportRequest, ExportTracks, FrameKind,
    TrackId, TrackKind, export::ExistingFile,
};
use clap::Args;
use serde_json::json;

use crate::{
    InputArgs, ProbeError,
    output::Report,
    selection::{Clock, Time, parse_records},
};

#[derive(Args)]
pub struct Request {
    /// First record (inclusive). Pair with --end.
    #[arg(long, requires = "end", group = "range_source")]
    pub start: Option<usize>,
    /// Last record (inclusive).
    #[arg(long, requires = "start")]
    pub end: Option<usize>,
    /// Half-open record range, e.g. 428..571.
    #[arg(long,value_parser=parse_records,group="range_source")]
    pub records: Option<Range<u32>>,
    /// Select the contiguous record range covering matching timestamps.
    #[arg(
        long,
        requires = "to",
        allow_hyphen_values = true,
        group = "range_source"
    )]
    pub from: Option<Time>,
    /// Exclusive upper timestamp.
    #[arg(long, requires = "from", allow_hyphen_values = true)]
    pub to: Option<Time>,
    #[arg(long, requires = "from", value_enum)]
    pub clock: Option<Clock>,
    /// Keep the requested start instead of including earlier random access data.
    #[arg(long)]
    pub no_snap_idr: bool,
    /// Zero-based MP4 video track. Omit audio for video only.
    #[arg(long)]
    pub video_track: Option<u32>,
    /// Zero-based MP4 audio track. Omit video for audio only.
    #[arg(long)]
    pub audio_track: Option<u32>,
    /// Show the validated plan without opening a destination.
    #[arg(long)]
    pub dry_run: bool,
    /// Create a new file. Required unless --dry-run is used.
    #[arg(short, long, required_unless_present = "dry_run")]
    pub output: Option<PathBuf>,
}

impl Request {
    pub fn validate(&self) -> Result<(), ProbeError> {
        if self.start.is_none() && self.records.is_none() && self.from.is_none() {
            return Err(ProbeError::Usage(
                "select --records, --start and --end, or --from and --to",
            ));
        }
        if self
            .start
            .zip(self.end)
            .is_some_and(|(start, end)| start > end)
            || self
                .from
                .zip(self.to)
                .is_some_and(|(from, to)| from.0 >= to.0)
        {
            return Err(ProbeError::Usage("expected a nonempty increasing range"));
        }
        if self.video_track.is_some() && self.video_track == self.audio_track {
            return Err(ProbeError::Usage("video and audio track IDs must differ"));
        }
        Ok(())
    }

    fn tracks(&self, s: &AnalysisSession) -> Result<Option<ExportTracks>, ProbeError> {
        for (track, kind) in [
            (self.video_track, TrackKind::Video),
            (self.audio_track, TrackKind::Audio),
        ] {
            if let Some(id) = track
                && s.track(TrackId(id)).is_none_or(|t| t.kind != kind)
            {
                return Err(ProbeError::Usage(
                    "selected track has the wrong kind or does not exist",
                ));
            }
        }
        Ok(
            (self.video_track.is_some() || self.audio_track.is_some()).then_some(ExportTracks {
                video: self.video_track.map(TrackId),
                audio: self.audio_track.map(TrackId),
            }),
        )
    }

    fn bounds(
        &self,
        s: &AnalysisSession,
        tracks: Option<ExportTracks>,
    ) -> Result<(usize, usize, Option<usize>), ProbeError> {
        if let Some(range) = &self.records {
            return Ok((range.start as usize, (range.end - 1) as usize, None));
        }
        if let Some((start, end)) = self.start.zip(self.end) {
            return Ok((start, end, None));
        }
        let (from, to) = self
            .from
            .zip(self.to)
            .ok_or(ProbeError::Usage("expected --from and --to"))?;
        let clock = self.clock.unwrap_or_default();
        clock.check(s)?;
        // Keep the enclosing source range on reordered video. Dropping
        // intermediate records can destroy references needed by the clip.
        let mut matched = s
            .frames
            .iter()
            .filter(|f| {
                tracks.is_none_or(|t| t.contains(f.track_id))
                    && matches!(
                        f.kind,
                        FrameKind::VideoKey
                            | FrameKind::VideoDelta
                            | FrameKind::Audio
                            | FrameKind::Unit
                    )
                    && (clock != Clock::Pts || s.presentation().has_display(f.id) != Some(false))
                    && clock
                        .read(s, f)
                        .is_some_and(|us| (from.0..to.0).contains(&us))
            })
            .map(|frame| {
                // One AVC picture can continue in the next sample. HEVC
                // fields have distinct decode actions, and either can come first.
                let id = frame.id;
                let other = if clock == Clock::Pts {
                    s.presentation()
                        .field_pair(id)
                        .map(|pair| pair.second())
                        .or_else(|| s.picture_continuation(id))
                        .unwrap_or(id)
                } else {
                    id
                };
                (id.min(other), id.max(other))
            });
        let (first, last) = matched
            .next()
            .ok_or(ProbeError::Unavailable("no matching timed media records"))?;
        let (first, last, count) = matched.fold((first, last, 1), |(start, end, count), (a, b)| {
            (start.min(a), end.max(b), count + 1)
        });
        Ok((first.0 as usize, last.0 as usize, Some(count)))
    }

    pub fn run(
        &self,
        s: &AnalysisSession,
        input: &InputArgs,
        strict: bool,
    ) -> Result<Report, ProbeError> {
        self.validate()?;
        if s.export_capability() == ExportCapability::Unavailable {
            return Err(ProbeError::Unavailable(
                "this recording has no clip exporter",
            ));
        }
        let selected_tracks = self.tracks(s)?;
        let (start_frame, end_frame, matched) = self.bounds(s, selected_tracks)?;
        let range = ExportRange {
            start_frame,
            end_frame,
            snap_to_gop_idr: !self.no_snap_idr,
        };
        let clip = s.prepare_clip(ExportRequest {
            range,
            selected_tracks,
        })?;
        let plan = clip.plan();
        let first = plan.output.start_frame;
        let end = plan.output.end_frame;
        let mut total = 0;
        let mut tracks = Vec::new();
        for track in s
            .tracks
            .iter()
            .filter(|t| plan.tracks.is_none_or(|v| v.contains(t.id)))
        {
            let records = s.track_frames(track.id);
            let begin = records.partition_point(|id| (id.0 as usize) < first);
            let finish = records.partition_point(|id| id.0 as usize <= end);
            if begin == finish {
                continue;
            }
            let count = finish - begin;
            total += count;
            tracks.push(
                json!({"track":track.id,"kind":track.kind,"first_record":records[begin],
                "last_record":records[finish-1],"records":count}),
            );
        }
        let mut report = Report::new(
            "extract",
            Some(s),
            json!({
                "start":start_frame,"end_inclusive":end_frame,"snap_to_gop_idr":range.snap_to_gop_idr,
                "from_us":self.from,"to_us":self.to,"clock":self.from.map(|_|self.clock.unwrap_or_default()),
                "video_track":self.video_track,"audio_track":self.audio_track,
            }),
            json!({
                "dry_run":self.dry_run,"written":false,
                "output":{"start":first,"end_inclusive":end,"records":total,"tracks":tracks},
                "matched_timed_records":matched,
                "additional_records":matched.map(|matched|total.saturating_sub(matched)),
                "snapped":first!=start_frame,"first_picture":plan.first_picture,
                "config_count":plan.config_count,"configurations":plan.configurations(),
                "prefix_units":plan.prefix_units,"damaged_records":plan.damaged_records,"first_damaged":plan.first_damaged,
                "remux":plan.is_remux(),"source_sample_bytes":plan.is_remux().then_some(plan.total_bytes),
                "file_bytes":(!plan.is_remux()).then_some(plan.total_bytes),
            }),
        );
        if plan.damaged_records > 0 {
            report.partial(json!({"code":"damaged_records","count":plan.damaged_records,"first":plan.first_damaged}));
            if strict {
                return Ok(report);
            }
        }
        if !self.dry_run {
            let path = self
                .output
                .as_ref()
                .ok_or(ProbeError::Usage("expected --output"))?;
            let written = clip.write(path, &input.paths(), ExistingFile::Reject)?;
            report.data["written"] = true.into();
            report.data["file_bytes"] = written.into();
        }
        Ok(report)
    }
}
