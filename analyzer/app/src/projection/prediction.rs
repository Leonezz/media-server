//! Keep the recorded order and indices, even for duplicate candidates. Only
//! final motion can initiate a paired comparison with a predicted point.

use crate::tr;
use analyzer_core::{
    AnalysisSession, FrameId, PictureReferences,
    model::{BlockDetails, MotionVector, Prediction},
    prediction::{
        AvcMethod, AvcPredictor, AvcRule, CandidateOrigin, Decision, PredictionTrace, Weighting,
    },
};

use super::{ReferenceSlot, stage::avc_direction};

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
        CandidateOrigin::Spatial("A0") => tr!(mv_a0).into(),
        CandidateOrigin::Spatial("A1") => tr!(mv_a1).into(),
        CandidateOrigin::Spatial("B0") => tr!(mv_b0).into(),
        CandidateOrigin::Spatial("B1") => tr!(mv_b1).into(),
        CandidateOrigin::Spatial("B2") => tr!(mv_b2).into(),
        CandidateOrigin::Spatial(name) => name.into(),
        CandidateOrigin::Temporal => tr!(mv_temporal).into(),
        CandidateOrigin::Combined { l0, l1 } => tr!(mv_mix, l0, l1),
        CandidateOrigin::Zero => tr!(mv_zero).into(),
    }
}

fn vector([x, y]: [i16; 2]) -> String {
    format!("({x}, {y})")
}

fn motion(list: usize, mv: MotionVector) -> String {
    format!("L{list}[{}] {}", mv.ref_idx, vector([mv.dx, mv.dy]))
}

fn intra_label(avc: bool, size: u32, mode: u8) -> String {
    let name = if avc {
        if size == 16 && mode == 3 {
            tr!(mv_plane)
        } else {
            avc_direction(mode).unwrap_or(tr!(video_unknown))
        }
    } else {
        match mode {
            0 => tr!(mv_planar),
            1 => "DC",
            10 => tr!(dep_h),
            26 => tr!(dep_v),
            _ => tr!(mv_angular),
        }
    };
    format!("{mode} · {name}")
}

fn avc_groups(groups: &mut Vec<DecisionGroup>, kind: AvcMethod, lists: &[Option<AvcPredictor>; 2]) {
    let rule = match kind {
        AvcMethod::Skip { forced_zero: true } => tr!(mv_forced),
        AvcMethod::Skip { .. } => tr!(mv_predictor),
        AvcMethod::SpatialDirect {
            zero_fallback: true,
            ..
        } => tr!(mv_no_neighbor_zero),
        AvcMethod::SpatialDirect { col_zero: true, .. } => {
            tr!(mv_collocated_zero)
        }
        AvcMethod::SpatialDirect { .. } => tr!(mv_spatial),
        AvcMethod::TemporalDirect => tr!(mv_from_collocated),
        AvcMethod::Inter => "",
    };
    if !rule.is_empty() {
        let mut group = DecisionGroup::new(tr!(mv_inferred));
        group.row(tr!(mv_rule), rule);
        groups.push(group);
    }
    for (list, predictor) in lists.iter().enumerate() {
        let Some(p) = predictor else { continue };
        let (label, selected) = match p.rule {
            AvcRule::Directional(i) => (tr!(mv_partition), Some(i)),
            AvcRule::UniqueMatch(i) => (tr!(mv_unique), Some(i)),
            AvcRule::Left => (tr!(mv_left), Some(0)),
            AvcRule::Median => (tr!(mv_median), None),
            AvcRule::NoNeighbors => (tr!(mv_none), None),
            AvcRule::SkipZero => (tr!(mv_zero_test), None),
            AvcRule::DirectZero => (tr!(mv_no_reference), None),
        };
        let mut group = DecisionGroup::new(format!("L{list} · {label}"));
        let third = if p.neighbors[2]
            .is_some_and(|c| p.neighbors[0].is_some_and(|a| c.position.0 == a.position.0))
        {
            tr!(mv_d)
        } else {
            "C"
        };
        for (i, (name, neighbor)) in ["A", "B", third].into_iter().zip(p.neighbors).enumerate() {
            if i == 2 && p.rule == AvcRule::SkipZero {
                continue;
            }
            let text = neighbor.map_or_else(
                || tr!(overview_unavailable).into(),
                |n| {
                    let (x, y) = n.position;
                    let value = n
                        .motion
                        .map_or_else(|| tr!(mv_unused).into(), |mv| motion(list, mv));
                    format!("({x}, {y}) · {value}")
                },
            );
            group.row(name, text).selected = selected == Some(i);
        }
        if !matches!(p.rule, AvcRule::SkipZero | AvcRule::DirectZero) {
            group.row("MVP", vector(p.predictor));
        }
        if let Some(d) = p.difference {
            group.row("MVD", vector(d));
        }
        groups.push(group);
    }
}

fn method(trace: &PredictionTrace) -> &'static str {
    let skip = trace.block.mode == Prediction::Skip;
    match &trace.unit.decision {
        Decision::Pcm => "PCM",
        Decision::Intra { .. } => tr!(mv_intra),
        Decision::Avc { kind, .. } => match kind {
            AvcMethod::Inter => tr!(mv_inter),
            AvcMethod::Skip { .. } => tr!(mv_p_skip),
            AvcMethod::SpatialDirect { .. } if skip => tr!(mv_skip_spatial),
            AvcMethod::SpatialDirect { .. } => tr!(mv_direct_space),
            AvcMethod::TemporalDirect if skip => tr!(mv_skip_time),
            AvcMethod::TemporalDirect => tr!(mv_direct_time),
        },
        Decision::Amvp(_) => "AMVP",
        Decision::Merge { .. } if skip => tr!(mv_skip_merge),
        Decision::Merge { .. } => tr!(mv_merge),
    }
}

fn selected_motion(picture: &PictureReferences, trace: &PredictionTrace) -> Option<DecisionGroup> {
    let mut result = DecisionGroup::new(tr!(mv_selected));
    for (list, mv) in trace.unit.motion.iter().enumerate() {
        let Some(mv) = mv else { continue };
        let slot = ReferenceSlot {
            slice: trace.block.slice_index,
            list,
            index: usize::from(mv.ref_idx),
        };
        let target = slot.target(picture)?;
        result
            .row(
                format!("L{list}[{}]", slot.index),
                format!(
                    "{} → ({:+}, {:+}) px",
                    vector([mv.dx, mv.dy]),
                    f32::from(mv.dx) / 4.,
                    f32::from(mv.dy) / 4.
                ),
            )
            .link = Some(DecisionLink::Pair(slot, target));
    }
    Some(result)
}

fn decision_groups(trace: &PredictionTrace, avc: bool) -> Vec<DecisionGroup> {
    let mut groups = Vec::new();
    match &trace.unit.decision {
        Decision::Pcm => {
            let mut g = DecisionGroup::new(tr!(mv_pcm));
            g.row(tr!(video_prediction), tr!(mv_bypass));
            groups.push(g);
        }
        Decision::Intra {
            mode,
            most_probable,
            selected,
        } => {
            let mut g = DecisionGroup::new(tr!(mv_luma));
            let label = |m| intra_label(avc, trace.unit.rect.width, m);
            g.row(tr!(mv_mode), label(*mode));
            for (i, &value) in most_probable.iter().enumerate() {
                g.row(format!("MPM [{i}]"), label(value)).selected = *selected == Some(i);
            }
            if !most_probable.is_empty() && selected.is_none() {
                g.row(tr!(mv_choice), tr!(mv_remaining));
            }
            groups.push(g);
        }
        Decision::Merge {
            selected,
            candidates,
            suppressed_l1,
        } => {
            let mut g = DecisionGroup::new(tr!(mv_candidates));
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
            if *suppressed_l1 {
                g.row(tr!(mv_constraint), tr!(mv_no_l1));
            }
            groups.push(g);
        }
        Decision::Amvp(lists) => {
            for (list, p) in lists.iter().enumerate() {
                let Some(p) = p else { continue };
                let mut g = DecisionGroup::new(tr!(mv_predictors, list));
                for (i, (from, v)) in p.candidates.into_iter().enumerate() {
                    g.row(format!("[{i}] {}", origin(from)), vector(v)).selected = p.selected == i;
                }
                let [x, y] = p.difference;
                let suffix = if p.inferred_zero {
                    tr!(mv_inferred_tag)
                } else {
                    ""
                };
                g.row("MVD", format!("({x}, {y}){suffix}"));
                groups.push(g);
            }
        }
        Decision::Avc { kind, lists } => avc_groups(&mut groups, *kind, lists),
    }
    groups
}

fn collocated_group(picture: &PictureReferences, trace: &PredictionTrace) -> Option<DecisionGroup> {
    let mut group = DecisionGroup::new(tr!(mv_inputs));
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
            .map_or_else(|| tr!(mv_no_motion).into(), |(l, mv)| motion(l, mv));
        if let Some(poc) = c.reference_poc {
            value.push_str(&tr!(mv_poc, poc));
        }
        group
            .row(
                format!("L{}[{}]", c.list, c.index),
                format!("({x}, {y}) · {value}"),
            )
            .link = Some(DecisionLink::Collocated(owner));
        if let Some(s) = c.scaling {
            group.row(
                tr!(mv_scale),
                format!("td {} · tb {} · {}/256", s.td, s.tb, s.factor),
            );
        }
        if let Some((list, pred)) = c.predictor {
            group.row(tr!(mv_list_predictor, list), vector(pred));
        }
    }
    Some(group)
}

fn weights(weighting: Weighting) -> Option<DecisionGroup> {
    match weighting {
        Weighting::Default => None,
        Weighting::Explicit(lists) => {
            let mut g = DecisionGroup::new(tr!(mv_explicit));
            for (list, planes) in lists.into_iter().enumerate() {
                let Some(planes) = planes else { continue };
                for (plane, w) in ["Y", "Cb", "Cr"].into_iter().zip(planes) {
                    g.row(
                        format!("L{list} · {plane}"),
                        tr!(mv_weight, w.weight, w.log2_denom, w.offset),
                    );
                }
            }
            (!g.rows.is_empty()).then_some(g)
        }
        Weighting::Implicit([w0, w1]) => {
            let mut g = DecisionGroup::new(tr!(mv_implicit));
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
    let avc = matches!(block.details, BlockDetails::Avc { .. });
    let codec = if avc { "AVC" } else { "HEVC" };
    let coding = if avc { "MB" } else { "CTU" };
    let size = block.unit_size;
    let motion = selected_motion(picture, trace)?;
    let mut groups = decision_groups(trace, avc);
    if !unit.collocated.is_empty() {
        groups.push(collocated_group(picture, trace)?);
    }
    groups.extend(weights(unit.weighting));
    let sub = unit.sub_index.map_or_else(String::new, |i| tr!(mv_sub, i));
    Some(PredictionReport {
        title: format!("{codec} · {}", method(trace)),
        coding_unit: format!(
            "{coding} #{} · {}{size}×{size} · {}",
            block.address,
            if avc { "" } else { "CU " },
            unit.partition
        ),
        partition: tr!(
            mv_part,
            sub,
            unit.index,
            area.width,
            area.height,
            area.x,
            area.y
        ),
        motion: (!motion.rows.is_empty()).then_some(motion),
        groups,
    })
}
