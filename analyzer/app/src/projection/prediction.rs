//! Keep the recorded order and indices, even for duplicate candidates. Only
//! final motion can initiate a paired comparison with a predicted point.

use std::borrow::Cow;

use analyzer_core::{
    AnalysisSession, FrameId, PictureReferences, model::MotionVector, model::Prediction,
};
use analyzer_playback::{
    model::BlockDetails,
    prediction::{
        AvcMethod, AvcPredictor, AvcRule, CandidateOrigin, Decision, PredictionTrace, Weighting,
    },
};
use rust_i18n::t;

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

fn intra_label(avc: bool, size: u32, mode: u8) -> String {
    let name = if avc {
        if size == 16 && mode == 3 {
            t!("mv_plane")
        } else {
            avc_direction(mode).unwrap_or(t!("video_unknown"))
        }
    } else {
        match mode {
            0 => t!("mv_planar"),
            1 => "DC".into(),
            10 => t!("dep_h"),
            26 => t!("dep_v"),
            _ => t!("mv_angular"),
        }
    };
    format!("{mode} · {name}")
}

fn avc_groups(groups: &mut Vec<DecisionGroup>, kind: AvcMethod, lists: &[Option<AvcPredictor>; 2]) {
    let rule = match kind {
        AvcMethod::Skip { forced_zero: true } => t!("mv_forced"),
        AvcMethod::Skip { .. } => t!("mv_predictor"),
        AvcMethod::SpatialDirect {
            zero_fallback: true,
            ..
        } => t!("mv_no_neighbor_zero"),
        AvcMethod::SpatialDirect { col_zero: true, .. } => {
            t!("mv_collocated_zero")
        }
        AvcMethod::SpatialDirect { .. } => t!("mv_spatial"),
        AvcMethod::TemporalDirect => t!("mv_from_collocated"),
        AvcMethod::Inter => "".into(),
    };
    if !rule.is_empty() {
        let mut group = DecisionGroup::new(t!("mv_inferred"));
        group.row(t!("mv_rule"), rule);
        groups.push(group);
    }
    for (list, predictor) in lists.iter().enumerate() {
        let Some(p) = predictor else { continue };
        let (label, selected) = match p.rule {
            AvcRule::Directional(i) => (t!("mv_partition"), Some(i)),
            AvcRule::UniqueMatch(i) => (t!("mv_unique"), Some(i)),
            AvcRule::Left => (t!("mv_left"), Some(0)),
            AvcRule::Median => (t!("mv_median"), None),
            AvcRule::NoNeighbors => (t!("mv_none"), None),
            AvcRule::SkipZero => (t!("mv_zero_test"), None),
            AvcRule::DirectZero => (t!("mv_no_reference"), None),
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
            if i == 2 && p.rule == AvcRule::SkipZero {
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
        if !matches!(p.rule, AvcRule::SkipZero | AvcRule::DirectZero) {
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
        Decision::Intra { .. } => t!("mv_intra"),
        Decision::Avc { kind, .. } => match kind {
            AvcMethod::Inter => t!("mv_inter"),
            AvcMethod::Skip { .. } => t!("mv_p_skip"),
            AvcMethod::SpatialDirect { .. } if skip => t!("mv_skip_spatial"),
            AvcMethod::SpatialDirect { .. } => t!("mv_direct_space"),
            AvcMethod::TemporalDirect if skip => t!("mv_skip_time"),
            AvcMethod::TemporalDirect => t!("mv_direct_time"),
        },
        Decision::Amvp(_) => "AMVP".into(),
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
            let label = |m| intra_label(avc, trace.unit.rect.width, m);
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
            if *suppressed_l1 {
                g.row(t!("mv_constraint"), t!("mv_no_l1"));
            }
            groups.push(g);
        }
        Decision::Amvp(lists) => {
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
                g.row("MVD", format!("({x}, {y}){suffix}"));
                groups.push(g);
            }
        }
        Decision::Avc { kind, lists } => avc_groups(&mut groups, *kind, lists),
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
        Weighting::Explicit(lists) => {
            let mut g = DecisionGroup::new(t!("mv_explicit"));
            for (list, planes) in lists.into_iter().enumerate() {
                let Some(planes) = planes else { continue };
                for (plane, w) in ["Y", "Cb", "Cr"].into_iter().zip(planes) {
                    g.row(
                        format!("L{list} · {plane}"),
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
    let sub = unit
        .sub_index
        .map_or_else(String::new, |i| t!("mv_sub", index = i).into_owned());
    Some(PredictionReport {
        title: format!("{codec} · {}", method(trace)),
        coding_unit: format!(
            "{coding} #{} · {}{size}×{size} · {}",
            block.address,
            if avc { "" } else { "CU " },
            unit.partition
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
