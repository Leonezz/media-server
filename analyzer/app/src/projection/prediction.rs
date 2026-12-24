//! Keep the recorded order and indices, even for duplicate candidates. Only
//! final motion can initiate a paired comparison with a predicted point.

use std::borrow::Cow;

use analyzer_core::{
    AnalysisSession, FrameId, PictureReferences, model::MotionVector, model::Prediction,
};
use analyzer_playback::prediction::{
    CandidateOrigin, Decision, MotionMethod, NeighborPredictor, PredictionTrace, PredictorRule,
    Weighting,
};
use rust_i18n::t;

use super::{ReferenceSlot, stage::direction};

pub struct PredictionReport {
    pub title: String,
    pub coding_unit: String,
    pub partition: String,
    pub motion: Option<DecisionGroup>,
    pub groups: Vec<DecisionGroup>,
}

pub struct DecisionGroup {
    pub title: String,
    pub rows: Vec<DecisionRow>,
}

pub struct DecisionRow {
    pub label: String,
    pub value: String,
    pub selected: bool,
    pub link: Option<DecisionLink>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionLink {
    Pair(ReferenceSlot, FrameId),
    Collocated(FrameId),
}

impl DecisionGroup {
    fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            rows: Vec::new(),
        }
    }

    fn row(&mut self, label: impl Into<String>, value: impl Into<String>) -> &mut DecisionRow {
        self.rows.push(DecisionRow {
            label: label.into(),
            value: value.into(),
            selected: false,
            link: None,
        });
        self.rows.last_mut().unwrap()
    }
}

fn origin(from: CandidateOrigin) -> String {
    match from {
        CandidateOrigin::Spatial("A0") => t!("mv_a0").into(),
        CandidateOrigin::Spatial("A1") => t!("mv_a1").into(),
        CandidateOrigin::Spatial("B0") => t!("mv_b0").into(),
        CandidateOrigin::Spatial("B1") => t!("mv_b1").into(),
        CandidateOrigin::Spatial("B2") => t!("mv_b2").into(),
        CandidateOrigin::Spatial(name) => name.into(),
        CandidateOrigin::Temporal => t!("mv_temporal").into(),
        CandidateOrigin::Combined { l0, l1 } => t!("mv_mix", first = l0, second = l1).into_owned(),
        CandidateOrigin::Zero => t!("mv_zero").into(),
    }
}

fn vector([x, y]: [i16; 2]) -> String {
    format!("({x}, {y})")
}

fn motion(list: usize, mv: MotionVector) -> String {
    format!("L{list}[{}] {}", mv.ref_idx, vector([mv.dx, mv.dy]))
}

fn neighbor_groups(
    groups: &mut Vec<DecisionGroup>,
    kind: MotionMethod,
    lists: &[Option<NeighborPredictor>; 2],
) {
    let rule = match kind {
        MotionMethod::Skip { forced_zero: true } => t!("mv_forced"),
        MotionMethod::Skip { .. } => t!("mv_predictor"),
        MotionMethod::SpatialDirect {
            zero_fallback: true,
            ..
        } => t!("mv_no_neighbor_zero"),
        MotionMethod::SpatialDirect { col_zero: true, .. } => {
            t!("mv_collocated_zero")
        }
        MotionMethod::SpatialDirect { .. } => t!("mv_spatial"),
        MotionMethod::TemporalDirect => t!("mv_from_collocated"),
        MotionMethod::Inter => "".into(),
    };
    if !rule.is_empty() {
        let mut group = DecisionGroup::new(t!("mv_inferred"));
        group.row(t!("mv_rule"), rule);
        groups.push(group);
    }
    for (list, predictor) in lists.iter().enumerate() {
        let Some(p) = predictor else { continue };
        let (label, selected) = match p.rule {
            PredictorRule::Directional(i) => (t!("mv_partition"), Some(i)),
            PredictorRule::UniqueMatch(i) => (t!("mv_unique"), Some(i)),
            PredictorRule::Left => (t!("mv_left"), Some(0)),
            PredictorRule::Median => (t!("mv_median"), None),
            PredictorRule::NoNeighbors => (t!("mv_none"), None),
            PredictorRule::SkipZero => (t!("mv_zero_test"), None),
            PredictorRule::DirectZero => (t!("mv_no_reference"), None),
        };
        let mut group = DecisionGroup::new(format!("L{list} · {label}"));
        let third = if p.neighbors[2]
            .is_some_and(|c| p.neighbors[0].is_some_and(|a| c.position.0 == a.position.0))
        {
            t!("mv_d")
        } else {
            "C".into()
        };
        for (i, (name, neighbor)) in ["A".into(), "B".into(), third]
            .into_iter()
            .zip(p.neighbors)
            .enumerate()
        {
            if i == 2 && p.rule == PredictorRule::SkipZero {
                continue;
            }
            let text = neighbor.map_or_else(
                || t!("overview_unavailable").into(),
                |n| {
                    let (x, y) = n.position;
                    let value = n
                        .motion
                        .map_or_else(|| t!("mv_unused").into(), |mv| motion(list, mv));
                    format!("({x}, {y}) · {value}")
                },
            );
            group.row(name, text).selected = selected == Some(i);
        }
        if !matches!(p.rule, PredictorRule::SkipZero | PredictorRule::DirectZero) {
            group.row("MVP", vector(p.predictor));
        }
        if let Some(d) = p.difference {
            group.row("MVD", vector(d));
        }
        groups.push(group);
    }
}

fn method(trace: &PredictionTrace) -> Cow<'static, str> {
    let skip = trace.block.mode == Prediction::Skip;
    match &trace.unit.decision {
        Decision::Pcm => "PCM".into(),
        Decision::Palette { .. } => t!("mv_palette"),
        Decision::Intra { .. } => t!("mv_intra"),
        Decision::NeighborPrediction { kind, .. } => match kind {
            MotionMethod::Inter => t!("mv_inter"),
            MotionMethod::Skip { .. } => t!("mv_p_skip"),
            MotionMethod::SpatialDirect { .. } if skip => t!("mv_skip_spatial"),
            MotionMethod::SpatialDirect { .. } => t!("mv_direct_space"),
            MotionMethod::TemporalDirect if skip => t!("mv_skip_time"),
            MotionMethod::TemporalDirect => t!("mv_direct_time"),
        },
        Decision::Amvp { .. } => "AMVP".into(),
        Decision::Merge { .. } if skip => t!("mv_skip_merge"),
        Decision::Merge { .. } => t!("mv_merge"),
    }
}

fn selected_motion(picture: &PictureReferences, trace: &PredictionTrace) -> Option<DecisionGroup> {
    let mut result = DecisionGroup::new(t!("mv_selected"));
    for (list, mv) in trace.unit.motion.iter().enumerate() {
        let Some(mv) = mv else { continue };
        let slot = ReferenceSlot {
            slice: trace.block.slice_index,
            list,
            index: mv.slot(),
        };
        let target = slot.target(picture)?;
        result
            .row(
                format!("L{list}[{}]", slot.index),
                format!(
                    "{} → ({:+}, {:+}) px",
                    vector([mv.dx, mv.dy]),
                    mv.display_pixels()[0],
                    mv.display_pixels()[1]
                ),
            )
            .link = Some(DecisionLink::Pair(slot, target));
    }
    Some(result)
}

fn decision_groups(trace: &PredictionTrace) -> Vec<DecisionGroup> {
    let mut groups = Vec::new();
    match &trace.unit.decision {
        Decision::Palette {
            entries,
            reused,
            escape,
            transpose,
        } => {
            let mut g = DecisionGroup::new(t!("mv_palette"));
            g.row(t!("palette_entries"), entries.to_string());
            g.row(t!("palette_reused"), reused.to_string());
            let state = |enabled| {
                if enabled {
                    t!("filter_enabled")
                } else {
                    t!("overview_track_disabled")
                }
            };
            g.row(t!("palette_escape"), state(*escape));
            g.row(t!("palette_transpose"), state(*transpose));
            groups.push(g);
        }
        Decision::Pcm => {
            let mut g = DecisionGroup::new(t!("mv_pcm"));
            g.row(t!("video_prediction"), t!("mv_bypass"));
            groups.push(g);
        }
        Decision::Intra {
            mode,
            most_probable,
            selected,
        } => {
            let mut g = DecisionGroup::new(t!("mv_luma"));
            let label = |m| {
                let name = trace
                    .block
                    .evidence
                    .modes
                    .direction(trace.unit.rect.width, m)
                    .map(direction)
                    .unwrap_or_else(|| t!("video_unknown"));
                format!("{m} · {name}")
            };
            g.row(t!("mv_mode"), label(*mode));
            for (i, &value) in most_probable.iter().enumerate() {
                g.row(format!("MPM [{i}]"), label(value)).selected = *selected == Some(i);
            }
            if !most_probable.is_empty() && selected.is_none() {
                g.row(t!("mv_choice"), t!("mv_remaining"));
            }
            groups.push(g);
        }
        Decision::Merge {
            selected,
            candidates,
            suppressed_l1,
            integer_mv,
        } => {
            let mut g = DecisionGroup::new(t!("mv_candidates"));
            for (i, c) in candidates.iter().enumerate() {
                let vectors = c
                    .motion
                    .into_iter()
                    .enumerate()
                    .filter_map(|(list, mv)| Some(motion(list, mv?)))
                    .collect::<Vec<_>>();
                g.row(format!("[{i}] {}", origin(c.origin)), vectors.join(" · "))
                    .selected = *selected == i;
            }
            for (list, &integer) in integer_mv.iter().enumerate() {
                if integer && trace.unit.motion[list].is_some() {
                    g.row(
                        format!("L{list} · {}", t!("mv_constraint")),
                        t!("mv_integer_merge"),
                    );
                }
            }
            if *suppressed_l1 {
                g.row(t!("mv_constraint"), t!("mv_no_l1"));
            }
            groups.push(g);
        }
        Decision::Amvp {
            lists,
            suppressed_l1,
        } => {
            for (list, p) in lists.iter().enumerate() {
                let Some(p) = p else { continue };
                let mut g = DecisionGroup::new(t!("mv_predictors", list = list).into_owned());
                for (i, (from, v)) in p.candidates.into_iter().enumerate() {
                    g.row(format!("[{i}] {}", origin(from)), vector(v)).selected = p.selected == i;
                }
                let [x, y] = p.difference;
                let suffix = if p.inferred_zero {
                    t!("mv_inferred_tag")
                } else {
                    "".into()
                };
                let label = if p.integer_mv {
                    t!("mv_integer_mvd")
                } else {
                    "MVD".into()
                };
                g.row(label, format!("({x}, {y}){suffix}"));
                if list == 1 && *suppressed_l1 {
                    g.row(t!("mv_constraint"), t!("mv_no_l1"));
                }
                groups.push(g);
            }
        }
        Decision::NeighborPrediction { kind, lists } => neighbor_groups(&mut groups, *kind, lists),
    }
    groups
}

fn collocated_group(picture: &PictureReferences, trace: &PredictionTrace) -> Option<DecisionGroup> {
    let mut group = DecisionGroup::new(t!("mv_inputs"));
    for c in &trace.unit.collocated {
        let slot = ReferenceSlot {
            slice: trace.block.slice_index,
            list: c.list,
            index: c.index,
        };
        let owner = slot.target(picture)?;
        let (x, y) = c.position;
        let mut value = c
            .motion
            .map_or_else(|| t!("mv_no_motion").into(), |(l, mv)| motion(l, mv));
        if let Some(poc) = c.reference_poc {
            value.push_str(&t!("mv_poc", poc = poc));
        }
        group
            .row(
                format!("L{}[{}]", c.list, c.index),
                format!("({x}, {y}) · {value}"),
            )
            .link = Some(DecisionLink::Collocated(owner));
        if let Some(s) = c.scaling {
            group.row(
                t!("mv_scale"),
                format!("td {} · tb {} · {}/256", s.td, s.tb, s.factor),
            );
        }
        if let Some((list, pred)) = c.predictor {
            group.row(
                t!("mv_list_predictor", list = list).into_owned(),
                vector(pred),
            );
        }
    }
    Some(group)
}

fn weights(weighting: Weighting) -> Option<DecisionGroup> {
    match weighting {
        Weighting::Default => None,
        Weighting::Explicit(_) | Weighting::ExplicitPlane { .. } => {
            let mut g = DecisionGroup::new(t!("mv_explicit"));
            for list in 0..2 {
                for plane in analyzer_playback::reconstruction::Component::ALL {
                    let Some(w) = weighting.explicit_weight(list, plane) else {
                        continue;
                    };
                    g.row(
                        format!("L{list} · {plane:?}"),
                        t!("mv_weight", weight = w.weight, denominator = w.log2_denom, offset = w.offset : {:+}).into_owned(),
                    );
                }
            }
            (!g.rows.is_empty()).then_some(g)
        }
        Weighting::Implicit([w0, w1]) => {
            let mut g = DecisionGroup::new(t!("mv_implicit"));
            g.row("L0 · L1", format!("{w0} / 64 · {w1} / 64"));
            Some(g)
        }
    }
}

pub fn project_prediction(
    session: &AnalysisSession,
    trace: &PredictionTrace,
) -> Option<PredictionReport> {
    let picture = session.picture_references(trace.frame)?;
    let block = trace.block;
    if picture.skipped_rasl() || picture.slices.get(block.slice_index)?.sub_unit_id != trace.slice {
        return None;
    }
    let unit = &trace.unit;
    let area = unit.rect;
    let codec = session.frame(trace.frame)?.codec.short_name();
    let coding = block.evidence.grid_label;
    let prefix = block
        .evidence
        .unit_label
        .map_or_else(String::new, |name| format!("{name} "));
    let size = block.unit_size;
    let motion = selected_motion(picture, trace)?;
    let mut groups = decision_groups(trace);
    if !unit.collocated.is_empty() {
        groups.push(collocated_group(picture, trace)?);
    }
    groups.extend(weights(unit.weighting));
    let sub = unit
        .sub_index
        .map_or_else(String::new, |i| t!("mv_sub", index = i).into_owned());
    Some(PredictionReport {
        title: format!("{codec} · {}", method(trace)),
        coding_unit: format!(
            "{coding} #{} · {}{size}×{size} · {}",
            block.address, prefix, unit.partition
        ),
        partition: t!(
            "mv_part",
            subpart = sub,
            part = unit.index,
            width = area.width,
            height = area.height,
            x = area.x,
            y = area.y
        )
        .into_owned(),
        motion: (!motion.rows.is_empty()).then_some(motion),
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::weights;
    use analyzer_playback::{
        prediction::{Weight, Weighting},
        reconstruction::Component,
    };
    #[test]
    fn independent_weight_appears_only_on_the_plane_and_list_actually_used() {
        let w = Weight {
            weight: 5,
            offset: -2,
            log2_denom: 2,
        };
        let weighting = Weighting::ExplicitPlane {
            component: Component::Cr,
            lists: [None, Some(w)],
        };
        let group = weights(weighting).unwrap();
        assert_eq!(group.rows.len(), 1);
        assert_eq!(group.rows[0].label, "L1 · Cr");
        assert_eq!(weighting.explicit_weight(1, Component::Cr), Some(w));
        assert_eq!(weighting.explicit_weight(0, Component::Cr), None);
        assert_eq!(weighting.explicit_weight(1, Component::Y), None);
    }
}
