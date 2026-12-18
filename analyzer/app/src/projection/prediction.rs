//! Keep the recorded order and indices, even for duplicate candidates. Only
//! final motion can initiate a paired comparison with a predicted point.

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
        CandidateOrigin::Spatial("A0") => "A0 · below left".into(),
        CandidateOrigin::Spatial("A1") => "A1 · left".into(),
        CandidateOrigin::Spatial("B0") => "B0 · above right".into(),
        CandidateOrigin::Spatial("B1") => "B1 · above".into(),
        CandidateOrigin::Spatial("B2") => "B2 · above left".into(),
        CandidateOrigin::Spatial(name) => name.into(),
        CandidateOrigin::Temporal => "Temporal".into(),
        CandidateOrigin::Combined { l0, l1 } => format!("Mix {l0} + {l1}"),
        CandidateOrigin::Zero => "Zero".into(),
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
            "Plane"
        } else {
            avc_direction(mode).unwrap_or("Unknown")
        }
    } else {
        match mode {
            0 => "Planar",
            1 => "DC",
            10 => "Horizontal",
            26 => "Vertical",
            _ => "Angular",
        }
    };
    format!("{mode} · {name}")
}

fn avc_groups(groups: &mut Vec<DecisionGroup>, kind: AvcMethod, lists: &[Option<AvcPredictor>; 2]) {
    let rule = match kind {
        AvcMethod::Skip { forced_zero: true } => "Forced zero motion",
        AvcMethod::Skip { .. } => "Use the predicted vector",
        AvcMethod::SpatialDirect {
            zero_fallback: true,
            ..
        } => "No neighboring reference · zero motion",
        AvcMethod::SpatialDirect { col_zero: true, .. } => {
            "Collocated zero · zero motion for slot 0"
        }
        AvcMethod::SpatialDirect { .. } => "Spatial prediction from neighboring references",
        AvcMethod::TemporalDirect => "Temporal prediction from the collocated block",
        AvcMethod::Inter => "",
    };
    if !rule.is_empty() {
        let mut group = DecisionGroup::new("Inferred motion");
        group.row("Rule", rule);
        groups.push(group);
    }
    for (list, predictor) in lists.iter().enumerate() {
        let Some(p) = predictor else { continue };
        let (label, selected) = match p.rule {
            AvcRule::Directional(i) => ("Partition direction", Some(i)),
            AvcRule::UniqueMatch(i) => ("Single matching reference", Some(i)),
            AvcRule::Left => ("Left neighbor", Some(0)),
            AvcRule::Median => ("Component median", None),
            AvcRule::NoNeighbors => ("No available neighbors", None),
            AvcRule::SkipZero => ("Skip zero test", None),
            AvcRule::DirectZero => ("No neighboring reference", None),
        };
        let mut group = DecisionGroup::new(format!("L{list} · {label}"));
        let third = if p.neighbors[2]
            .is_some_and(|c| p.neighbors[0].is_some_and(|a| c.position.0 == a.position.0))
        {
            "D (C unavailable)"
        } else {
            "C"
        };
        for (i, (name, neighbor)) in ["A", "B", third].into_iter().zip(p.neighbors).enumerate() {
            if i == 2 && p.rule == AvcRule::SkipZero {
                continue;
            }
            let text = neighbor.map_or_else(
                || "Unavailable".into(),
                |n| {
                    let (x, y) = n.position;
                    let value = n
                        .motion
                        .map_or_else(|| "List unused".into(), |mv| motion(list, mv));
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
        Decision::Intra { .. } => "Intra",
        Decision::Avc { kind, .. } => match kind {
            AvcMethod::Inter => "Inter",
            AvcMethod::Skip { .. } => "P Skip",
            AvcMethod::SpatialDirect { .. } if skip => "Skip · Spatial Direct",
            AvcMethod::SpatialDirect { .. } => "Spatial Direct",
            AvcMethod::TemporalDirect if skip => "Skip · Temporal Direct",
            AvcMethod::TemporalDirect => "Temporal Direct",
        },
        Decision::Amvp(_) => "AMVP",
        Decision::Merge { .. } if skip => "Skip · Merge",
        Decision::Merge { .. } => "Merge",
    }
}

fn selected_motion(picture: &PictureReferences, trace: &PredictionTrace) -> Option<DecisionGroup> {
    let mut result = DecisionGroup::new("Selected motion · quarter pixels → pixels");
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
            let mut g = DecisionGroup::new("PCM samples");
            g.row("Prediction", "Bypassed");
            groups.push(g);
        }
        Decision::Intra {
            mode,
            most_probable,
            selected,
        } => {
            let mut g = DecisionGroup::new("Luma prediction");
            let label = |m| intra_label(avc, trace.unit.rect.width, m);
            g.row("Mode", label(*mode));
            for (i, &value) in most_probable.iter().enumerate() {
                g.row(format!("MPM [{i}]"), label(value)).selected = *selected == Some(i);
            }
            if !most_probable.is_empty() && selected.is_none() {
                g.row("Selection", "Remaining mode");
            }
            groups.push(g);
        }
        Decision::Merge {
            selected,
            candidates,
            suppressed_l1,
        } => {
            let mut g = DecisionGroup::new("Merge candidates");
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
                g.row("Restriction", "Small partition · L1 disabled");
            }
            groups.push(g);
        }
        Decision::Amvp(lists) => {
            for (list, p) in lists.iter().enumerate() {
                let Some(p) = p else { continue };
                let mut g = DecisionGroup::new(format!("L{list} · motion vector predictors"));
                for (i, (from, v)) in p.candidates.into_iter().enumerate() {
                    g.row(format!("[{i}] {}", origin(from)), vector(v)).selected = p.selected == i;
                }
                let [x, y] = p.difference;
                let suffix = if p.inferred_zero { " · inferred" } else { "" };
                g.row("MVD", format!("({x}, {y}){suffix}"));
                groups.push(g);
            }
        }
        Decision::Avc { kind, lists } => avc_groups(&mut groups, *kind, lists),
    }
    groups
}

fn collocated_group(picture: &PictureReferences, trace: &PredictionTrace) -> Option<DecisionGroup> {
    let mut group = DecisionGroup::new("Collocated inputs · temporal derivation");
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
            .map_or_else(|| "No motion".into(), |(l, mv)| motion(l, mv));
        if let Some(poc) = c.reference_poc {
            value.push_str(&format!(" · ref POC {poc}"));
        }
        group
            .row(
                format!("L{}[{}]", c.list, c.index),
                format!("({x}, {y}) · {value}"),
            )
            .link = Some(DecisionLink::Collocated(owner));
        if let Some(s) = c.scaling {
            group.row(
                "Distance scale",
                format!("td {} · tb {} · {}/256", s.td, s.tb, s.factor),
            );
        }
        if let Some((list, pred)) = c.predictor {
            group.row(format!("L{list} predictor"), vector(pred));
        }
    }
    Some(group)
}

fn weights(weighting: Weighting) -> Option<DecisionGroup> {
    match weighting {
        Weighting::Default => None,
        Weighting::Explicit(lists) => {
            let mut g = DecisionGroup::new("Explicit weighting parameters");
            for (list, planes) in lists.into_iter().enumerate() {
                let Some(planes) = planes else { continue };
                for (plane, w) in ["Y", "Cb", "Cr"].into_iter().zip(planes) {
                    g.row(
                        format!("L{list} · {plane}"),
                        format!(
                            "Weight {} · log₂ denom {} · offset {:+}",
                            w.weight, w.log2_denom, w.offset
                        ),
                    );
                }
            }
            (!g.rows.is_empty()).then_some(g)
        }
        Weighting::Implicit([w0, w1]) => {
            let mut g = DecisionGroup::new("Implicit bi-prediction weights");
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
        .map_or_else(String::new, |i| format!(" · Sub [{i}]"));
    Some(PredictionReport {
        title: format!("{codec} · {}", method(trace)),
        coding_unit: format!(
            "{coding} #{} · {}{size}×{size} · {}",
            block.address,
            if avc { "" } else { "CU " },
            unit.partition
        ),
        partition: format!(
            "Part [{}]{sub} · {}×{} @ ({}, {})",
            unit.index, area.width, area.height, area.x, area.y
        ),
        motion: (!motion.rows.is_empty()).then_some(motion),
        groups,
    })
}
