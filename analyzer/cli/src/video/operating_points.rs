//! Indexed AV1 sequence declarations and the layer that produced a target.
//! Nothing here opens a decoder or infers layers from observed pictures.

use analyzer_core::AnalysisSession;
use analyzer_inputs::ingest::av1::{self, Av1OperatingPointIdc, Av1OperatingPointIndex};
use serde_json::json;

use super::{Request, Target};
use crate::{ProbeError, output::Report, selection};

#[derive(clap::Args)]
pub struct LayerOptions {
    /// AV1 operating point on --track. Fixed when opening the recording.
    #[arg(long,requires="track",value_name="INDEX",value_parser=index)]
    pub(super) av1_operating_point: Option<Av1OperatingPointIndex>,
}

impl LayerOptions {
    pub fn recording_options(
        &self,
        track: Option<u32>,
    ) -> Result<analyzer_inputs::RecordingOptions, ProbeError> {
        let options = analyzer_inputs::RecordingOptions::default();
        let Some(index) = self.av1_operating_point else {
            return Ok(options);
        };
        let track = track.ok_or(ProbeError::Usage("--av1-operating-point requires --track"))?;
        Ok(options.with_av1_operating_point(analyzer_core::TrackId(track), index))
    }

    pub(super) fn check_target(
        &self,
        s: &AnalysisSession,
        target: Target,
    ) -> Result<(), ProbeError> {
        let selected = selected_point(s, target);
        if self.av1_operating_point.is_some() && self.av1_operating_point != selected {
            return Err(ProbeError::Usage(
                "the target does not use the requested AV1 operating point",
            ));
        }
        if selected.is_some()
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
        Ok(())
    }
}

fn selected_point(s: &AnalysisSession, target: Target) -> Option<Av1OperatingPointIndex> {
    s.frame(target.record)
        .and_then(|f| av1::selected_operating_point(s, f.track_id))
}

fn index(raw: &str) -> Result<Av1OperatingPointIndex, String> {
    let n = raw
        .parse::<u8>()
        .map_err(|_| "expected an AV1 operating point index")?;
    Av1OperatingPointIndex::try_new(n).map_err(|error| error.to_string())
}

pub(super) fn list(s: &AnalysisSession, q: &Request) -> Result<Report, ProbeError> {
    selection::require_track(s, q.track)?;
    let mut sequences = s
        .presentation()
        .configurations()
        .iter()
        .filter(|c| q.track.is_none_or(|track| c.track.0 == track))
        .filter_map(|c| Some((c, av1::sequence(s, c.id)?)))
        .peekable();
    if sequences.peek().is_none() {
        return Err(ProbeError::Unavailable("no indexed AV1 sequence header"));
    }
    let rows = sequences.flat_map(|(c, seq)| {
        seq.operating_points().enumerate().map(move |(index, point)| {
            json!({
                "track":c.track.0, "configuration":c.id.0, "record":c.record.0,
                "index":index, "idc":point.idc.get(),
                "all_layers":point.idc == Av1OperatingPointIdc::ALL,
                "temporal_ids":point.idc.temporal_layers().map(|id| id.get()).collect::<Vec<_>>(),
                "spatial_ids":point.idc.spatial_layers().map(|id| id.get()).collect::<Vec<_>>(),
                "level_idx":point.level.get(), "tier":if point.tier.is_high() { "high" } else { "main" }
            })
        })
    });
    Ok(Report::new(
        "video.operating_points",
        Some(s),
        json!({"track":q.track}),
        q.page.collect(rows),
    ))
}

// For a redisplay the producing picture can be earlier than the target.
// Do not invent an extension header for an untagged OBU.
pub(super) fn annotate(s: &AnalysisSession, target: Target, report: &mut Report) {
    let Some(point) = selected_point(s, target) else {
        return;
    };
    report.selection["av1_operating_point"] = json!(point.get());
    let graph = s.presentation();
    if let Some(picture) = target.picture.and_then(|id| graph.picture(id)) {
        if let Some(layer) = picture.layer {
            report.selection["producer_layer"] = json!({
                "temporal_id":layer.temporal, "spatial_id":layer.spatial
            });
        }
        if let Some(config) = graph.action(picture.producer).and_then(|a| a.configuration) {
            report.selection["producer_configuration"] = json!(config.0);
        }
    }
}
