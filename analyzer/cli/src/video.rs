//! Reference candidates come from the index. All other video evidence is
//! requested from the host's installed playback providers.
#[cfg(feature = "deep-analysis")]
pub(crate) mod decode;
mod operating_points;
mod references;
#[cfg(feature = "deep-analysis")]
mod samples;

use std::path::PathBuf;

use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, TrackKind,
    presentation::{DecodeActionId, DisplayEventId, PictureId},
};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::json;

use crate::{
    InputArgs, ProbeError,
    output::Report,
    selection::{self, Clock, Page, Time},
};

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum Operation {
    /// List each sequence's AV1 operating points without decoding.
    OperatingPoints,
    /// Decode the selected picture and optionally save a PNG.
    Frame,
    /// Inspect coding units, optionally at a single point.
    Blocks,
    /// List motion cells or prediction regions in native units.
    Motion,
    /// Inspect indexed candidates or bounded, verified reference usage.
    Refs,
    /// Read preview and native component measurements at --xy.
    Pixel,
    /// Follow verified prediction inputs at --xy.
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
    /// Global analyzer record ID. Multi-picture records use the default display.
    #[arg(long, visible_alias = "frame", group = "video_target")]
    pub record: Option<u32>,
    /// Explicit reconstruction. A hidden picture has reference evidence but no preview.
    #[arg(long, group = "video_target")]
    pub picture: Option<u32>,
    /// Explicit display occurrence, including a redisplay.
    #[arg(long, group = "video_target")]
    pub display: Option<u32>,
    /// Nearest video record on the selected clock.
    #[arg(long, group = "video_target", allow_hyphen_values = true)]
    pub time: Option<Time>,
    #[arg(long, requires = "time", value_enum)]
    pub clock: Option<Clock>,
    #[arg(long)]
    pub track: Option<u32>,
    /// AV1 operating point on --track. Applied before resolving the target.
    #[arg(long,requires="track",value_name="INDEX",value_parser=operating_points::index)]
    pub av1_operating_point: Option<analyzer_inputs::ingest::av1::Av1OperatingPointIndex>,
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
            let id = if let Some(time) = time {
                let track = selection::media_track(s, track, TrackKind::Video)?;
                selection::at_time(s, Some(track.0), time, clock)?.id
            } else {
                FrameId(record.ok_or(ProbeError::Usage(
                    "select --record, --picture, --display or --time",
                ))?)
            };
            let picture = graph
                .displays_for_record(id)
                .last()
                .and_then(|d| d.target.ok());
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
            display: display.map(DisplayEventId),
        })
    }

    pub fn report(self, s: &AnalysisSession, command: &str) -> Report {
        let mut report = Report::new(
            command,
            Some(s),
            json!({
                "record":self.record, "track":s.frame(self.record).map(|f|f.track_id),
                "picture":self.picture.map(|v|v.0),"display":self.display.map(|v|v.0),
                "action":self.action.map(|v|v.0)
            }),
            json!({}),
        );
        operating_points::annotate(s, self, &mut report);
        report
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
    pub fn recording_options(&self) -> Result<analyzer_inputs::RecordingOptions, ProbeError> {
        let options = analyzer_inputs::RecordingOptions::default();
        let Some(index) = self.av1_operating_point else {
            return Ok(options);
        };
        let track = self
            .track
            .ok_or(ProbeError::Usage("--av1-operating-point requires --track"))?;
        Ok(options.with_av1_operating_point(analyzer_core::TrackId(track), index))
    }

    pub fn validate(&self) -> Result<(), ProbeError> {
        use Operation::*;
        let has_target = self.picture.is_some()
            || self.record.is_some()
            || self.time.is_some()
            || self.display.is_some();
        if self.operation == OperatingPoints {
            if has_target || self.av1_operating_point.is_some() {
                return Err(ProbeError::Usage(
                    "list operating points before selecting a target or point",
                ));
            }
        } else if !has_target {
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
                && !matches!(op, Blocks | Motion | Refs | OperatingPoints)
        {
            return Err(ProbeError::Usage(
                "option does not apply to this video operation",
            ));
        }
        if !cfg!(feature = "deep-analysis")
            && op != OperatingPoints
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
        if self.operation == Operation::OperatingPoints {
            return operating_points::list(s, self);
        }
        let target = Target::resolve(
            s,
            self.record,
            self.picture,
            self.display,
            self.track,
            self.time,
            self.clock.unwrap_or_default(),
        )?;
        if self.av1_operating_point.is_some()
            && !s.presentation().actions_for_record(target.record).any(|a| {
                !matches!(
                    a.kind,
                    analyzer_core::presentation::ActionKind::Configure(_)
                )
            })
        {
            return Err(ProbeError::Unavailable(
                "record has no picture at this AV1 operating point",
            ));
        }
        #[cfg(feature = "deep-analysis")]
        if matches!(self.operation, Operation::Motion | Operation::Refs)
            && analyzer_decode::playback().video_probes(s, target.record)
                == Some(analyzer_playback::VideoProbes::Intra)
        {
            return Err(ProbeError::Unavailable(
                "independently coded pictures have no motion or reference pictures",
            ));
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
