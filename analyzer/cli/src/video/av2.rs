//! AV2 luma leaves and pre-refresh slot bindings for the selected producer.
use analyzer_playback::{
    Av2Blocks,
    model::{Av2Block, Av2Prediction},
};
use serde_json::{Value, json};

use super::{Operation, Request};
use crate::{ProbeError, output::Report};

pub(crate) const DENOMINATOR: u8 = 8;

pub(super) fn block(leaf: Av2Block) -> Value {
    // Keep both list positions. A known source with no single translation is
    // distinct from an unused list entry and from a zero displacement.
    // AVM reports the vector before reference scaling. A scaled predictor
    // therefore cannot be represented by one displacement on the screen.
    let references = leaf.references.map(|entry| {
        entry.map(|r| {
            let translation = r
                .translation
                .map(|v| json!({"delta":[v.dx_8, v.dy_8],"denominator":DENOMINATOR,"space":"pre_scale_luma"}));
            json!({"ref_idx":r.ref_idx,"slot":r.slot,"source_unit_id":r.source,
                "scaled":r.scaled,"translation":translation})
        })
    });
    json!({"rect":leaf.rect,"coded_rect":leaf.coded_rect,"superblock":leaf.superblock,
        "tile":leaf.tile,"unit_id":leaf.unit_id,"segment_id":leaf.segment_id,
        "q_index":leaf.q_index,"skip_mode":leaf.skip_mode,"skip_txfm":leaf.skip_txfm,
        "prediction":leaf.prediction.label(),"intra_mode":leaf.intra_mode,
        "avm_base_inter_mode":leaf.inter_mode,"references":references})
}

pub(super) fn rows(
    leaves: &dyn Av2Blocks,
    q: &Request,
    report: &mut Report,
) -> Result<(), ProbeError> {
    let mut missing_translation = false;
    let project = |leaf: Av2Block| {
        // Intra and palette have no motion to measure. A predictor such as
        // TIP may have no local slot, or a slot without a uniform vector.
        if q.operation == Operation::Motion
            && !matches!(
                leaf.prediction,
                Av2Prediction::Intra | Av2Prediction::Palette
            )
        {
            missing_translation |= leaf.references.iter().all(Option::is_none)
                || leaf
                    .references
                    .iter()
                    .flatten()
                    .any(|r| r.translation.is_none());
        }
        block(leaf)
    };
    report.data = if let Some((x, y)) = q.xy {
        let leaf = leaves.at(x, y).ok_or(ProbeError::Unavailable(
            "no AV2 luma block at this location",
        ))?;
        q.page.collect_with([leaf], project)
    } else {
        q.page.collect_with(leaves.visible(), project)
    };
    if missing_translation {
        report.partial(json!({"code":"av2_translation_unavailable"}));
    }
    Ok(())
}
