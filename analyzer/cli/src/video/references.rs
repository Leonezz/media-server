use analyzer_core::{AnalysisSession, ReferenceSource};
use serde_json::json;

use super::{Direction, Mode, Request, Target};
use crate::{ProbeError, output::Report};

pub(super) fn run(s: &AnalysisSession, target: Target, q: &Request) -> Result<Report, ProbeError> {
    let mode = q.mode.unwrap_or_default();
    let direction = q.direction.unwrap_or_default();
    let mut report = target.report(s, "video.refs");
    report.selection["mode"] = json!(mode);
    report.selection["direction"] = json!(direction);
    // Candidate lists and measured references belong to the reconstruction.
    // A display may have been triggered by a different coded picture.
    let graph = s.presentation();
    let id = if let Some(picture) = target.picture {
        graph
            .picture(picture)
            .and_then(|p| graph.action(p.producer))
            .map(|a| a.record)
            .ok_or(ProbeError::Unavailable("no producer for this picture"))?
    } else {
        target.record
    };
    if mode == Mode::Candidates {
        let refs = s.picture_references(id).ok_or(ProbeError::Unavailable(
            "no indexed candidate lists for this picture",
        ))?;
        report.data = match direction {
            Direction::Inputs => q.page.collect(refs.slices.iter().enumerate().flat_map(
                |(slice_index, slice)| {
                    slice.sources().map(move |(list, slot, source)| {
                    let mut row = json!({
                        "record":id, "slice":slice_index, "unit_id":slice.sub_unit_id,
                        "colour_plane_id":slice.colour_plane_id, "list":list, "slot":slot,
                        "reference":source.frame_id(), "missing":source == ReferenceSource::Missing,
                    });
                    if let ReferenceSource::Generated { poc } = source {
                        row["generated_poc"] = poc.into();
                    }
                    row
                })
                },
            )),
            Direction::Users => q.page.collect(
                s.reference_dependents(id)
                    .iter()
                    .map(|user| json!({"record":user,"reference":id})),
            ),
        };
        report.data["poc"] = refs.poc.into();
        if direction == Direction::Inputs {
            let missing = refs.missing_slot_count();
            if missing != 0 {
                report.partial(json!({"code":"missing_reference","slots":missing}));
            }
        }
        return Ok(report);
    }
    #[cfg(feature = "deep-analysis")]
    {
        used(s, id, target.picture, q, direction, &mut report)?;
        Ok(report)
    }
    #[cfg(not(feature = "deep-analysis"))]
    Err(ProbeError::Unavailable(
        "verified reference scanning is not built",
    ))
}

#[cfg(feature = "deep-analysis")]
fn used(
    s: &AnalysisSession,
    id: analyzer_core::FrameId,
    picture: Option<analyzer_core::presentation::PictureId>,
    q: &Request,
    direction: Direction,
    report: &mut Report,
) -> Result<(), ProbeError> {
    use analyzer_runtime::reference_scan::scan_references;

    let graph = s.presentation();
    let scan = scan_references(analyzer_decode::playback(), s, id, None, || false);
    let selected = scan
        .frame(id)
        .ok_or(ProbeError::Unavailable("no reference scan for this record"))?;
    // A multi-record AVC picture has a presentation ID, but its measured
    // reference evidence lives in the same slice lists as frame-coded AVC.
    let data = if let Some(p) = picture.filter(|_| s.picture_references(id).is_none()) {
        let edge = |user: analyzer_core::presentation::PictureId,
                    input: analyzer_core::presentation::PictureId| {
            let record = |id| {
                graph
                    .picture(id)
                    .and_then(|p| graph.action(p.producer))
                    .map(|a| a.record)
            };
            json!({"record":record(user),"picture":user.0,"reference":record(input),"reference_picture":input.0})
        };
        match direction {
            Direction::Inputs => q
                .page
                .collect(scan.picture_inputs(p).map(|input| edge(p, input))),
            Direction::Users => q
                .page
                .collect(scan.picture_users(p).iter().map(|&user| edge(user, p))),
        }
    } else if s.picture_references(id).is_some() {
        let edge = |user, reference| {
            let evidence = scan.edge(user, reference);
            json!({"record":user,"reference":reference,"unit_id":evidence.and_then(|e|e.slice),
                "coverage":evidence.and_then(|e|e.coverage).map(|c|json!({"used":c.used,
                    "total":c.total,"used_cells":c.used_cells,"total_cells":c.total_cells}))})
        };
        match direction {
            Direction::Inputs => q.page.collect(
                selected
                    .edges
                    .iter()
                    .filter(|e| e.coverage.is_some_and(|c| c.used > 0))
                    .map(|e| edge(id, e.target)),
            ),
            Direction::Users => q
                .page
                .collect(scan.users(id).iter().map(|&user| edge(user, id))),
        }
    } else {
        return Err(ProbeError::Unavailable(
            "select a reconstructed --picture for this record",
        ));
    };
    report.data = data;
    let unverified: Vec<_> = scan
        .frames
        .iter()
        .filter(|r| !r.status.is_verified() && (direction == Direction::Users || r.id == id))
        .map(|r| json!({"record":r.id,"status":format!("{:?}",r.status)}))
        .collect();
    report.coverage["scan"] = json!({"anchor":id,"first_record":scan.frames.first().map(|r|r.id),
        "last_record":scan.frames.last().map(|r|r.id),"count":scan.frames.len(),
        "truncated":scan.truncated,"selected":format!("{:?}",selected.status)});
    if !unverified.is_empty() {
        report.partial(json!({"code":"unverified_reference_usage","records":unverified}));
    }
    if scan.truncated && direction == Direction::Users {
        report.partial(json!({"code":"reference_window_truncated"}));
    }
    Ok(())
}
