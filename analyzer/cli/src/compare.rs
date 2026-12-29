//! Independent source snapshots. Comparisons keep both original record IDs,
//! along with the matching clock and signed right-minus-left difference.
mod align;
mod fields;
#[cfg(feature = "deep-analysis")]
mod media;

use std::{ops::Range, path::PathBuf};

use analyzer_core::{AnalysisSession, FrameId, TrackKind};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::{
    InputArgs, ProbeError, catalog, inspect, load_session,
    output::{self, Format, Report},
    selection::{self, Page, Time, parse_records},
};

use align::{Alignment, Matching};

#[derive(Args)]
pub struct Compare {
    #[command(subcommand)]
    command: Comparison,
    #[arg(long, global = true, value_enum, default_value_t)]
    pub format: Format,
}

#[derive(Subcommand)]
enum Comparison {
    /// Compare inventory and track properties, paired by kind and occurrence.
    Streams {
        #[command(flatten)]
        inputs: Inputs,
    },
    /// Match selected video/audio records by clock or absolute record number.
    Timing {
        #[command(flatten)]
        inputs: Inputs,
        #[command(flatten)]
        matching: Matching,
        #[arg(long,value_parser=parse_records)]
        records: Option<Range<u32>>,
        #[arg(long, allow_hyphen_values = true)]
        from: Option<Time>,
        #[arg(long, allow_hyphen_values = true)]
        to: Option<Time>,
        #[command(flatten)]
        page: Page,
    },
    /// Compare typed scalar syntax fields by structural path, with both origins.
    Fields {
        #[command(flatten)]
        inputs: Inputs,
        #[command(flatten)]
        pair: Pair,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        layer: Option<inspect::Layer>,
        #[arg(long)]
        deep: bool,
        #[arg(long)]
        changes_only: bool,
        #[command(flatten)]
        page: Page,
    },
    /// Compare visible preview planes and native codes for matching bit depths.
    Frames {
        #[command(flatten)]
        inputs: Inputs,
        #[command(flatten)]
        pair: Pair,
    },
    /// Compare native audio with matching layouts and rates in a PTS interval.
    Audio {
        #[command(flatten)]
        inputs: Inputs,
        /// Left audio packet containing --from when presentation times repeat.
        #[arg(long)]
        left_record: Option<u32>,
        /// Right audio packet containing --from when presentation times repeat.
        #[arg(long)]
        right_record: Option<u32>,
        #[arg(long, allow_hyphen_values = true)]
        from: Time,
        #[arg(long, allow_hyphen_values = true)]
        to: Time,
    },
}

#[derive(Args)]
struct Inputs {
    #[arg(value_name = "LEFT")]
    left: PathBuf,
    /// Omit for two explicit records or tracks in one input.
    #[arg(value_name = "RIGHT")]
    right: Option<PathBuf>,
    #[arg(long)]
    left_init: Option<PathBuf>,
    #[arg(long, requires = "right")]
    right_init: Option<PathBuf>,
    /// VVC Annex B output layer set and highest TemporalId for LEFT.
    #[arg(long, value_name = "OLS:HTID", conflicts_with = "left_init",
        value_parser = analyzer_inputs::InputOptions::parse_vvc_operating_point)]
    left_vvc_operating_point: Option<analyzer_inputs::VvcOperatingPoint>,
    /// VVC Annex B output layer set and highest TemporalId for RIGHT.
    #[arg(long, value_name = "OLS:HTID", requires = "right", conflicts_with = "right_init",
        value_parser = analyzer_inputs::InputOptions::parse_vvc_operating_point)]
    right_vvc_operating_point: Option<analyzer_inputs::VvcOperatingPoint>,
    /// Select an AV2 operating point for LEFT (OBU, AV02 IVF or self-contained AV2 MP4).
    #[arg(long, value_name = "X:OPS:INDEX", conflicts_with_all = ["left_init", "left_vvc_operating_point"],
        value_parser = analyzer_inputs::InputOptions::parse_av2_operating_point)]
    left_av2_operating_point: Option<analyzer_inputs::Av2OperatingPoint>,
    /// Select an AV2 operating point for RIGHT (OBU, AV02 IVF or self-contained AV2 MP4).
    #[arg(long, value_name = "X:OPS:INDEX", requires = "right", conflicts_with_all = ["right_init", "right_vvc_operating_point"],
        value_parser = analyzer_inputs::InputOptions::parse_av2_operating_point)]
    right_av2_operating_point: Option<analyzer_inputs::Av2OperatingPoint>,
    /// Declare LEFT a complete AV2 Annex B, AV02 IVF or self-contained AV2 MP4 file.
    #[arg(long, conflicts_with_all = ["left_init", "left_vvc_operating_point"])]
    left_av2_complete_stream: bool,
    /// Declare RIGHT a complete AV2 Annex B, AV02 IVF or self-contained AV2 MP4 file.
    #[arg(long, requires = "right", conflicts_with_all = ["right_init", "right_vvc_operating_point"])]
    right_av2_complete_stream: bool,
    #[arg(long, visible_alias = "track")]
    left_track: Option<u32>,
    #[arg(long)]
    right_track: Option<u32>,
}

#[derive(Args)]
struct Pair {
    /// Left global record number. Select the right record explicitly or by alignment.
    #[arg(long, visible_alias = "record")]
    left_record: u32,
    #[arg(long, conflicts_with_all=["align","tolerance"])]
    right_record: Option<u32>,
    #[command(flatten)]
    matching: Matching,
}

struct Sources<'a> {
    left: &'a AnalysisSession,
    right: &'a AnalysisSession,
    filter: &'a Inputs,
}

impl Compare {
    pub fn run(&self) -> Result<Report, ProbeError> {
        use Comparison::*;
        let inputs = match &self.command {
            Streams { inputs } => inputs,
            Timing {
                inputs,
                matching,
                from,
                to,
                ..
            } => {
                matching.validate()?;
                if from.zip(*to).is_some_and(|(a, b)| a.0 >= b.0) {
                    return Err(ProbeError::Usage("--from must precede --to"));
                }
                if matching.axis() == Alignment::Record && (from.is_some() || to.is_some()) {
                    return Err(ProbeError::Usage("use --records with --align record"));
                }
                inputs
            }
            Fields {
                inputs,
                pair,
                path,
                deep,
                ..
            } => {
                pair.matching.validate()?;
                inspect::Request {
                    path: path.clone(),
                    deep: *deep,
                    ..Default::default()
                }
                .validate()?;
                inputs
            }
            Frames { inputs, pair } => {
                pair.matching.validate()?;
                inputs
            }
            Audio {
                inputs, from, to, ..
            } => {
                crate::audio::validate_interval(Some(*from), Some(*to))?;
                inputs
            }
        };
        if matches!(self.command, Audio { .. } | Frames { .. }) && !cfg!(feature = "deep-analysis")
        {
            return Err(ProbeError::Unavailable(
                "decoded comparisons require the deep-analysis feature",
            ));
        }
        let two_records = matches!(&self.command,Fields{pair,..}|Frames{pair,..} if pair.right_record.is_some())
            || matches!(
                &self.command,
                Audio {
                    left_record: Some(_),
                    right_record: Some(_),
                    ..
                }
            );
        if inputs.right.is_none()
            && !two_records
            && (inputs.left_track.is_none() || inputs.right_track.is_none())
        {
            return Err(ProbeError::Usage(
                "supply RIGHT or select both records or both tracks",
            ));
        }
        let open = |path: &PathBuf,
                    init: &Option<PathBuf>,
                    vvc_operating_point,
                    av2_operating_point,
                    av2_complete_stream| {
            load_session(&InputArgs {
                file: Some(path.clone()),
                init: init.clone(),
                vvc_operating_point,
                av2_operating_point,
                av2_complete_stream,
                demo: false,
            })
        };
        let left = open(
            &inputs.left,
            &inputs.left_init,
            inputs.left_vvc_operating_point,
            inputs.left_av2_operating_point,
            inputs.left_av2_complete_stream,
        )?;
        let other = inputs
            .right
            .as_ref()
            .map(|p| {
                open(
                    p,
                    &inputs.right_init,
                    inputs.right_vvc_operating_point,
                    inputs.right_av2_operating_point,
                    inputs.right_av2_complete_stream,
                )
            })
            .transpose()?;
        let right = other.as_ref().unwrap_or(&left);
        selection::require_track(&left, inputs.left_track)?;
        selection::require_track(right, inputs.right_track)?;
        let sources = Sources {
            left: &left,
            right,
            filter: inputs,
        };
        let mut report = match &self.command {
            Streams { .. } => sources.streams()?,
            Timing {
                matching,
                records,
                from,
                to,
                page,
                ..
            } => sources.timing(matching, records.as_ref(), *from, *to, page)?,
            Fields {
                pair,
                path,
                layer,
                deep,
                changes_only,
                page,
                ..
            } => {
                let ids = sources.pair(pair)?;
                let request = inspect::Request {
                    path: path.clone(),
                    layer: *layer,
                    deep: *deep,
                    limit: Some(10_000),
                    ..Default::default()
                };
                fields::compare(&sources, ids, request, *changes_only, page)?
            }
            #[cfg(feature = "deep-analysis")]
            Frames { pair, .. } => media::frames(&sources, pair)?,
            #[cfg(feature = "deep-analysis")]
            Audio {
                from,
                to,
                left_record,
                right_record,
                ..
            } => media::audio(&sources, from.0..to.0, *left_record, *right_record)?,
            #[cfg(not(feature = "deep-analysis"))]
            Audio { .. } | Frames { .. } => {
                unreachable!("decoder support checked before opening inputs")
            }
        };
        if report.selection.get("left_track").is_none() {
            report.selection["left_track"] = json!(inputs.left_track);
            report.selection["right_track"] = json!(inputs.right_track);
        }
        report.source = json!({"left":output::source(&left),"right":output::source(right)});
        Ok(report)
    }
}

struct Records {
    left: FrameId,
    right: FrameId,
    alignment: Value,
}

impl Records {
    fn selection(&self) -> Value {
        json!({"left_record":self.left,"right_record":self.right,"alignment":self.alignment})
    }
}

impl Sources<'_> {
    fn streams(&self) -> Result<Report, ProbeError> {
        let mut rows = Vec::new();
        let source_tracks = |s: &AnalysisSession, filter: Option<u32>, kind: TrackKind| {
            s.tracks
                .iter()
                .filter(|t| t.kind == kind && filter.is_none_or(|id| t.id.0 == id))
                .map(|t| catalog::track_row(s, t, true))
                .collect::<Vec<_>>()
        };
        let mut kinds = Vec::new();
        for track in self.left.tracks.iter().chain(&self.right.tracks) {
            if !kinds.contains(&track.kind) {
                kinds.push(track.kind);
            }
        }
        for kind in kinds {
            let a = source_tracks(self.left, self.filter.left_track, kind);
            let b = source_tracks(self.right, self.filter.right_track, kind);
            for index in 0..a.len().max(b.len()) {
                let left = a.get(index);
                let right = b.get(index);
                let changed = [
                    "codec",
                    "width",
                    "height",
                    "channels",
                    "sample_rate",
                    "timescale",
                    "records",
                    "indexed_samples",
                    "presentation_index",
                    "encrypted",
                    "declared_samples",
                    "gop",
                    "capabilities",
                ]
                .into_iter()
                .filter(|&k| left.and_then(|v| v.get(k)) != right.and_then(|v| v.get(k)))
                .collect::<Vec<_>>();
                rows.push(json!({"kind":kind,"occurrence":index,"left":left,"right":right,"changed":changed,
                    "status":if left.is_none(){"right_only"}else if right.is_none(){"left_only"}
                        else if changed.is_empty(){"equal"}else{"changed"}}));
            }
        }
        Ok(Report::new(
            "compare.streams",
            Some(self.left),
            json!({"align":"kind_ordinal"}),
            json!({"rows":rows,"left_summary":self.left.summary,"right_summary":self.right.summary}),
        ))
    }
}
