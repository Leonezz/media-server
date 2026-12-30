//! Preview and write the same clip. Endpoints in the CLI's --records and
//! time filters are half-open. The container planner takes inclusive IDs.
use std::{ops::Range, path::PathBuf};

use analyzer_core::{
    AnalysisSession, ExportCapability, ExportRange, ExportRequest, ExportTracks, FrameKind,
    TrackId, TrackKind,
    export::{ExistingFile, ExportTarget},
};
use analyzer_inputs::{Movie, MovieInventory, formats, ingest::elementary::assemblies};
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
    /// Extract AV2 Annex B from a clear MP4 video track. With an explicit
    /// --av2-operating-point and --av2-complete-stream, MP4, raw OBU and
    /// AV02 IVF also accept independently decodable intervals of whole
    /// temporal units. An interval ending before the end of the source must
    /// have no retained picture awaiting display. Output contains no audio
    /// or timestamps.
    #[arg(long = "av2-annex-b", conflicts_with = "audio_track")]
    pub av2_annex_b: bool,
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

    fn target(&self, s: &AnalysisSession) -> Result<ExportTarget, ProbeError> {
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
        if self
            .video_track
            .is_some_and(|id| s.is_paired_auxiliary(TrackId(id)))
        {
            return Err(ProbeError::Usage(
                "select the colour track to export video with its auxiliary opacity track",
            ));
        }
        if self.av2_annex_b {
            if matches!(s.format, formats::AV2_OBU | formats::IVF) {
                if self.video_track.is_some() {
                    return Err(ProbeError::Usage("--video-track requires an MP4 source"));
                }
                let [video] = s.tracks.as_slice() else {
                    return Err(ProbeError::Unavailable("expected one AV2 video track"));
                };
                if assemblies(s).is_none_or(|a| a.requested_av2_operating_point().is_none()) {
                    return Err(ProbeError::Unavailable(
                        "OBU or AV02 IVF extraction requires --av2-operating-point and --av2-complete-stream",
                    ));
                }
                return Ok(ExportTarget::Av2AnnexB(video.id));
            }
            let mut candidates = s.mp4_av2_tracks().filter(|track| {
                crate::selection::matches_media_track(s, self.video_track, track.id)
            });
            let video = candidates.next().ok_or(ProbeError::Unavailable(
                "--av2-annex-b requires an AV2 video track in MP4",
            ))?;
            if candidates.next().is_some() {
                return Err(ProbeError::Usage(
                    "multiple AV2 tracks, select one with --video-track",
                ));
            }
            return Ok(ExportTarget::Av2AnnexB(video.id));
        }
        Ok(
            if self.video_track.is_some() || self.audio_track.is_some() {
                ExportTarget::Mp4(ExportTracks {
                    video: self.video_track.map(TrackId),
                    audio: self.audio_track.map(TrackId),
                })
            } else {
                ExportTarget::Source
            },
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
        // The time filter sees audible samples and actual displays. Keep the
        // enclosing source range, including priming and delayed video output.
        let mut start = usize::MAX;
        let mut end = 0;
        let mut matched = 0;
        for frame in &s.frames {
            if tracks.is_some_and(|t| !t.contains(frame.track_id))
                || s.is_paired_auxiliary(frame.track_id)
                || !matches!(
                    frame.kind,
                    FrameKind::VideoKey
                        | FrameKind::VideoDelta
                        | FrameKind::Audio
                        | FrameKind::Unit
                )
                || (clock == Clock::Pts && s.presentation().has_display(frame.id) == Some(false))
            {
                continue;
            }
            let (first, time) = if clock == Clock::Pts
                && frame.kind == FrameKind::Audio
                && s.mp4_record(frame.id).is_some()
            {
                let Some((first, audible_ns)) = s.mp4_audio_start(frame.id) else {
                    continue;
                };
                (first, (audible_ns / 1000) as i64)
            } else {
                let Some(time) = clock.read(s, frame) else {
                    continue;
                };
                (frame.id, time)
            };
            if !(from.0..to.0).contains(&time) {
                continue;
            }
            let last = if clock == Clock::Pts {
                s.presentation_clip_end(frame.id)
            } else {
                frame.id
            };
            start = start.min(first.0 as usize);
            end = end.max(last.0 as usize);
            matched += 1;
        }
        if matched == 0 {
            return Err(ProbeError::Unavailable("no matching timed media records"));
        }
        Ok((start, end, Some(matched)))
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
        let target = self.target(s)?;
        let (start_frame, end_frame, matched) = self.bounds(s, target.tracks())?;
        let range = ExportRange {
            start_frame,
            end_frame,
            snap_to_gop_idr: !self.no_snap_idr,
        };
        let clip = s.prepare_clip(ExportRequest { range, target })?;
        let plan = clip.plan();
        let first = plan.output.start_frame;
        let end = plan.output.end_frame;
        // MP4 plans copy physical samples. Their stsd and in-band
        // configuration records are reported separately.
        let samples_only = s.format == formats::MP4 && plan.selected_tracks().is_some();
        let mut total = 0;
        let mut tracks = Vec::new();
        for track in s
            .tracks
            .iter()
            .filter(|t| plan.selected_tracks().is_none_or(|v| v.contains(t.id)))
        {
            let records = s.track_frames(track.id);
            let begin = records.partition_point(|id| (id.0 as usize) < first);
            let finish = records.partition_point(|id| id.0 as usize <= end);
            let mut selected = records.range(begin..finish).copied().filter(|&id| {
                !samples_only || s.frame(id).is_some_and(|f| f.kind != FrameKind::Config)
            });
            let Some(first_record) = selected.next() else {
                continue;
            };
            let (last_record, count) = if samples_only {
                selected.fold((first_record, 1usize), |(_, count), id| (id, count + 1))
            } else {
                (records[finish - 1], finish - begin)
            };
            total += count;
            tracks.push(
                json!({"track":track.id,"kind":track.kind,"first_record":first_record,
                "last_record":last_record,"records":count}),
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
        if self.av2_annex_b {
            report.data["output"]["format"] = "av2-annex-b".into();
        }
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
