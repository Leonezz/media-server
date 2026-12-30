//! Reference candidates come from the index. All other video evidence is
//! requested from the host's installed playback providers.
#[cfg(feature = "deep-analysis")]
pub(crate) mod av2;
#[cfg(feature = "deep-analysis")]
pub(crate) mod decode;
mod references;
#[cfg(feature = "deep-analysis")]
mod samples;

use std::path::PathBuf;

use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, TrackId, TrackKind,
    presentation::{DecodeActionId, DisplayEventId, PictureId},
};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    InputArgs, ProbeError,
    output::Report,
    selection::{self, Clock, Page, Time},
};

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum Operation {
    /// Decode the selected picture and optionally save a PNG.
    Frame,
    /// Inspect captured coding units or AV2 luma blocks, optionally at one point.
    /// AV2 reports AVM base inter modes and identifies refinement in prediction.
    Blocks,
    /// List native motion. VVC reports spatial vectors before reference resampling
    /// and prediction refinement, one row per visible 4×4 cell for affine and
    /// SbTMVP. AV2 reports reference slots and measured vectors in eighths of
    /// a luma sample before scaling.
    Motion,
    /// Inspect indexed candidates or bounded, verified reference usage.
    Refs,
    /// Read preview and native component measurements at --xy, including
    /// the visible luma block when captured for AV2.
    Pixel,
    /// Follow verified prediction inputs at --xy. AV2 supports whole-picture
    /// inactive BRU copies and translation with one or two references.
    /// Single prediction, plain average, signed CWP (explicit or inherited
    /// from a skip candidate), wedge and difference masks allow resampling
    /// on any input. Wedge masks report the index, sign and component
    /// weights. A zero-weight input retains its reads without recursion.
    /// A difference mask needs both luma predictors even for
    /// zero weights. Chroma lists the two color inputs first, then the
    /// luma pairs at mask_at. Each such pair costs one extra probe.
    /// A zero-weight chroma input retains its reads without recursion.
    /// Negative CWP weights contribute. An implicit border mask requires two
    /// unscaled references. Its zero-weight input keeps its reads and ends
    /// the chain. Excludes refinement, residuals and loop filters
    /// (8- or 10-bit Y and 4:2:0, 4:2:2 or 4:4:4
    /// Cb/Cr). Chroma needs a single owning luma block. Fractional and scaled
    /// translation use regular, smooth, sharp or bilinear filters. Scaling
    /// reports the reference grid in 1/1024 component samples. Translation
    /// supports luma leaves up to 256x256, including difference masks.
    /// Wedge masks require luma leaves up to 64x64.
    /// All AV2 modes require visible
    /// source samples and an output without display grain. VVC
    /// supports unfiltered translational Skip or AMVP
    /// without coded residuals for Y and 4:2:0, 4:2:2 or 4:4:4 Cb/Cr.
    /// With deblocking enabled, only points beyond its possible writes
    /// at coding and transform block edges are eligible.
    /// Scaling, wraparound and subpicture clipping are unsupported.
    /// Two lists require default averaging without DMVR or BDOF.
    /// Explicit weights require one list and 8, 10 or 12 bits.
    /// --xy always selects a visible luma position.
    Trace,
    /// Measure 64 bins per visible plane at the source and preview scales.
    Histogram,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Plane {
    #[default]
    Y,
    #[value(alias = "u")]
    Cb,
    #[value(alias = "v")]
    Cr,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Candidates,
    Used,
}
#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Inputs,
    Users,
}

fn point(value: &str) -> Result<(u32, u32), &'static str> {
    let invalid = "expected visible luma coordinates X,Y";
    let (x, y) = value.split_once(',').ok_or(invalid)?;
    Ok((
        x.parse().map_err(|_| invalid)?,
        y.parse().map_err(|_| invalid)?,
    ))
}

#[derive(Args)]
pub struct Request {
    #[arg(value_enum)]
    pub operation: Operation,
    /// Global record ID. Preview the last display it releases, even from an earlier record.
    #[arg(long, visible_alias = "frame", group = "video_target")]
    pub record: Option<u32>,
    /// Explicit reconstruction. A hidden picture has reference evidence but no preview.
    #[arg(long, group = "video_target")]
    pub picture: Option<u32>,
    /// Explicit display occurrence, including a redisplay.
    #[arg(long, group = "video_target")]
    pub display: Option<u32>,
    /// Nearest timed display on PTS, or nearest video record on the other clocks.
    #[arg(long, group = "video_target", allow_hyphen_values = true)]
    pub time: Option<Time>,
    /// Clock used with --time (default pts).
    #[arg(long, value_enum)]
    pub clock: Option<Clock>,
    #[arg(long)]
    pub track: Option<u32>,
    /// Visible luma coordinates for blocks, motion, pixel or trace.
    #[arg(long,value_parser=point,value_name="X,Y")]
    pub xy: Option<(u32, u32)>,
    /// Native component for pixel, trace or an independent block/motion grid (default y).
    #[arg(long, value_enum)]
    pub component: Option<Plane>,
    /// Additional dependency levels for trace (0 to 3).
    #[arg(long,value_parser=clap::value_parser!(u8).range(0..=3))]
    pub depth: Option<u8>,
    /// References only. Candidate lists require no pixel decoding.
    #[arg(long, value_enum)]
    pub mode: Option<Mode>,
    #[arg(long, value_enum)]
    pub direction: Option<Direction>,
    /// Write a new PNG for video frame.
    #[arg(short, long, value_name = "FILE.png")]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub page: Page,
}

#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub record: FrameId,
    pub action: Option<DecodeActionId>,
    pub picture: Option<PictureId>,
    pub display: Option<DisplayEventId>,
}

impl Target {
    /// A timed occurrence is selected before resolving the trigger record.
    /// The record clock may belong to a group, or to a different picture.
    fn at_pts(
        s: &AnalysisSession,
        track: TrackId,
        time: Time,
    ) -> Result<(FrameId, Option<DisplayEventId>), ProbeError> {
        let graph = s.presentation();
        s.track_frames(track)
            .iter()
            .filter_map(|&id| {
                let frame = s.frame(id)?;
                if !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                    || graph.has_display(id) == Some(false)
                {
                    return None;
                }
                let mut events = graph.displays_for_record(id).peekable();
                if events.peek().is_some() {
                    return events
                        .filter_map(|event| {
                            Some((
                                s.display_time(event.id)?.checked_micros()?.abs_diff(time.0),
                                s.display_clock_record(event.id)?,
                                id,
                                Some(event.id),
                            ))
                        })
                        .min();
                }
                if !graph.uses_record_presentation(id) {
                    return None;
                }
                Some((Clock::Pts.read(s, frame)?.abs_diff(time.0), id, id, None))
            })
            .min()
            .map(|(_, _, record, display)| (record, display))
            .ok_or(ProbeError::Unavailable(
                "no matching timed video presentation on this track",
            ))
    }

    pub fn resolve(
        s: &AnalysisSession,
        record: Option<u32>,
        picture: Option<u32>,
        display: Option<u32>,
        track: Option<u32>,
        time: Option<Time>,
        clock: Clock,
    ) -> Result<Self, ProbeError> {
        let graph = s.presentation();
        let missing = || ProbeError::Usage("no such picture or display in this input");
        let (record, display) = if let Some(time) = time {
            let track = selection::media_track(s, track, TrackKind::Video)?;
            if clock == Clock::Pts {
                let (id, event) = Self::at_pts(s, track, time)?;
                (Some(id.0), event.map(|d| d.0))
            } else {
                (
                    Some(selection::at_time(s, Some(track.0), time, clock)?.id.0),
                    None,
                )
            }
        } else {
            (record, display)
        };
        let (id, action, target) = if let Some(p) = picture {
            let picture = graph.picture(PictureId(p)).ok_or_else(missing)?;
            let a = graph.action(picture.producer).ok_or_else(missing)?;
            (a.record, Some(a.id), Some(picture.id))
        } else if let Some(d) = display {
            let display = graph.display(DisplayEventId(d)).ok_or_else(missing)?;
            let a = graph.action(display.trigger).ok_or_else(missing)?;
            let picture = display
                .target
                .map_err(|_| ProbeError::Unavailable("display has no resolved picture"))?;
            (a.record, Some(a.id), Some(picture))
        } else {
            let id = FrameId(record.ok_or(ProbeError::Usage(
                "select --record, --picture, --display or --time",
            ))?);
            let picture = match graph.default_display(id) {
                Some(event) => event.target.ok(),
                None => graph.sole_reconstruction(id),
            };
            (id, None, picture)
        };
        let f = selection::record(s, id.0, track)?;
        if graph.continuation_of(f).is_some() {
            return Err(ProbeError::Unavailable(
                "this record continues a picture, select its first record or --picture",
            ));
        }
        if s.track(f.track_id)
            .is_none_or(|t| t.kind != TrackKind::Video)
            || !matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        {
            return Err(ProbeError::Unavailable(
                "expected a video picture, see query records",
            ));
        }
        Ok(Self {
            record: id,
            action,
            picture: target,
            display: display.map(DisplayEventId).or_else(|| {
                action
                    .is_none()
                    .then(|| graph.default_display(id).map(|e| e.id))
                    .flatten()
            }),
        })
    }

    pub(crate) fn pts_us(self, s: &AnalysisSession) -> Option<i64> {
        let event = match (self.display, self.picture) {
            (Some(event), _) => event,
            (None, Some(picture)) => s.presentation().reconstruction_display(picture)?.id,
            (None, None) if s.presentation().uses_record_presentation(self.record) => {
                return Clock::Pts.read(s, s.frame(self.record)?);
            }
            (None, None) => return None,
        };
        s.display_time(event)?.checked_micros()
    }

    pub(crate) fn origin(self, s: &AnalysisSession) -> Option<FrameId> {
        let graph = s.presentation();
        Some(graph.action(graph.picture(self.picture?)?.producer)?.record)
    }

    pub(crate) fn selection(self, s: &AnalysisSession) -> Value {
        let mut selection = json!({
            "record":self.record, "track":s.frame(self.record).map(|f|f.track_id),
            "picture":self.picture.map(|v|v.0),"display":self.display.map(|v|v.0),
            "action":self.action.map(|v|v.0)
        });
        if let Some(id) = self.display {
            crate::output::display_release(&mut selection, s, id);
            if let Some(record) = s.display_clock_record(id) {
                crate::output::visual_fields(&mut selection, s, record);
            }
        } else {
            crate::output::visual_fields(&mut selection, s, self.record);
        }
        if let Some(origin) = self.origin(s) {
            selection["origin_record"] = json!(origin);
        }
        selection
    }

    pub fn report(self, s: &AnalysisSession, command: &str) -> Report {
        Report::new(command, Some(s), self.selection(s), json!({}))
    }
}

#[cfg(feature = "deep-analysis")]
impl From<Plane> for analyzer_playback::reconstruction::Component {
    fn from(plane: Plane) -> Self {
        match plane {
            Plane::Y => Self::Y,
            Plane::Cb => Self::Cb,
            Plane::Cr => Self::Cr,
        }
    }
}

impl Request {
    pub fn validate(&self) -> Result<(), ProbeError> {
        use Operation::*;
        selection::validate_time_clock(self.time, self.clock)?;
        if self.picture.is_none()
            && self.record.is_none()
            && self.time.is_none()
            && self.display.is_none()
        {
            return Err(ProbeError::Usage(
                "select --record, --picture, --display or --time",
            ));
        }
        let op = self.operation;
        if self.xy.is_none() && matches!(op, Pixel | Trace) {
            return Err(ProbeError::Usage("pixel and trace require --xy X,Y"));
        }
        if self.xy.is_some() && !matches!(op, Pixel | Trace | Motion | Blocks)
            || self.output.is_some() && op != Frame
            || self.depth.is_some() && op != Trace
            || self.component.is_some() && !matches!(op, Pixel | Trace | Blocks | Motion)
            || (self.mode.is_some() || self.direction.is_some()) && op != Refs
            || (self.page.cursor != 0 || self.page.limit != 100)
                && !matches!(op, Blocks | Motion | Refs)
        {
            return Err(ProbeError::Usage(
                "option does not apply to this video operation",
            ));
        }
        if !cfg!(feature = "deep-analysis")
            && !(op == Refs && self.mode.unwrap_or_default() == Mode::Candidates)
        {
            return Err(ProbeError::Unavailable(
                "video decoding is not built, enable the deep-analysis feature",
            ));
        }
        Ok(())
    }

    pub fn run(
        &self,
        s: &AnalysisSession,
        _input: &InputArgs,
        _strict: bool,
    ) -> Result<Report, ProbeError> {
        self.validate()?;
        let target = Target::resolve(
            s,
            self.record,
            self.picture,
            self.display,
            self.track,
            self.time,
            self.clock.unwrap_or_default(),
        )?;
        #[cfg(feature = "deep-analysis")]
        match analyzer_decode::playback().video_probes(s, target.record) {
            Some(analyzer_playback::VideoProbes::Intra)
                if matches!(self.operation, Operation::Motion | Operation::Refs) =>
            {
                return Err(ProbeError::Unavailable(
                    "independently coded pictures have no motion or reference pictures",
                ));
            }
            Some(analyzer_playback::VideoProbes::PreviewOnly)
                if matches!(
                    self.operation,
                    Operation::Blocks | Operation::Motion | Operation::Trace
                ) =>
            {
                return Err(ProbeError::Unavailable(
                    "this decoder supplies pixels and histograms without block or reference probes",
                ));
            }
            Some(probes)
                if self.operation == Operation::Refs
                    && self.mode == Some(Mode::Used)
                    && !probes.supports_reference_scan() =>
            {
                return Err(ProbeError::Unavailable(
                    "this decoder cannot verify selected reference pictures",
                ));
            }
            _ => {}
        }
        if self.operation == Operation::Refs {
            return references::run(s, target, self);
        }
        #[cfg(feature = "deep-analysis")]
        {
            decode::run(s, target, self, _input, _strict)
        }
        #[cfg(not(feature = "deep-analysis"))]
        {
            Err(ProbeError::Unavailable("video decoding is not built"))
        }
    }
}
