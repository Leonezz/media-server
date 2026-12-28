//! Indexed AV1 sequence declarations and the layer that produced a target.
//! Nothing here opens a decoder or infers layers from observed pictures.

use analyzer_core::AnalysisSession;
use analyzer_inputs::ingest::av1::{self, Av1OperatingPointIdc, Av1OperatingPointIndex};
use serde_json::json;

use super::{Request, Target};
use crate::{ProbeError, output::Report, selection};

pub(super) fn index(raw: &str) -> Result<Av1OperatingPointIndex, String> {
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
    let Some(point) = s
        .frame(target.record)
        .and_then(|f| av1::selected_operating_point(s, f.track_id))
    else {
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
