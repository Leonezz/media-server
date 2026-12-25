//! Dependency labels stay independent of the decoder and of the GUI. Show
//! observations in execution order and only link verified, expanded samples.

use std::borrow::Cow;

use analyzer_playback::{
    dependencies::{DependencyGraph, InputIndex, InputKind, Link, ReadRole, Stage},
    prediction::Weighting,
    reconstruction::Component,
};
use rust_i18n::t;

/// A compact projection of the verified graph. Node numbers are local to
/// this trace. Multiple inputs may reference the same sample.
pub struct RegionDependencyReport {
    pub steps: Vec<RegionStep>,
    pub notices: Vec<String>,
}

pub struct RegionStep {
    pub picture: analyzer_core::presentation::PictureId,
    pub sample: String,
    pub detail: String,
}

pub fn project_region_dependencies(
    graph: &analyzer_playback::dependencies::regions::RegionGraph,
) -> RegionDependencyReport {
    use analyzer_playback::dependencies::regions::Boundary;
    let mut notices = Vec::new();
    let mut steps = Vec::with_capacity(graph.nodes.len());
    for (i, node) in graph.nodes.iter().enumerate() {
        let mut inputs = Vec::new();
        for edge in node.operations.iter().flat_map(|op| &op.edges) {
            match edge.link {
                Link::Node(n) if !inputs.contains(&n) => inputs.push(n),
                link if link.incomplete() && link != Link::DepthLimit => {
                    let message = stop(link).into_owned();
                    if !notices.contains(&message) {
                        notices.push(message)
                    }
                }
                _ => {}
            }
        }
        if node.issue.is_some() {
            let message = stop(Link::Unverified).into_owned();
            if !notices.contains(&message) {
                notices.push(message)
            }
        }
        let stage = match node.address.stage {
            Boundary::Display => t!("dep_output"),
            Boundary::Reference => t!("dep_reference_sample"),
            Boundary::PreFilter => t!("dep_unfiltered"),
            Boundary::Prediction => t!("dep_prior_prediction"),
        };
        let (x, y) = node.address.at;
        let sample = format!(
            "{} · {:?} ({x},{y}) = {}",
            i + 1,
            node.address.component,
            node.value
        );
        let mut detail = format!("{} · {}", t!("dep_layers", count = node.depth), stage);
        if !inputs.is_empty() {
            let ids = inputs
                .into_iter()
                .map(|n| (n + 1).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            detail.push_str(&format!(" ← {ids}"));
        }
        steps.push(RegionStep {
            picture: node.address.picture,
            sample,
            detail,
        });
    }
    RegionDependencyReport { steps, notices }
}

pub struct DependencyReport {
    pub title: String,
    pub path: String,
    pub summary: String,
    pub notices: Vec<String>,
    pub nodes: Vec<(String, String)>,
    pub groups: Vec<DependencyGroup>,
}

pub struct DependencyGroup {
    pub title: String,
    pub detail: String,
    pub rows: Vec<DependencyRow>,
}

pub struct DependencyRow {
    pub position: String,
    pub value: u16,
    pub role: String,
    pub status: String,
    pub target: Option<usize>,
    pub follow: Option<InputIndex>,
    pub extended: bool,
}

fn stage(stage: Stage) -> Cow<'static, str> {
    match stage {
        Stage::Output => t!("dep_output"),
        Stage::Deblocked => t!("dep_deblocked"),
        Stage::PreFilter => t!("dep_unfiltered"),
        Stage::BeforeEdge(_) => t!("dep_before_edge"),
    }
}

fn stop(link: Link) -> Cow<'static, str> {
    match link {
        Link::Node(_) => t!("dep_expand"),
        Link::Local => t!("dep_location"),
        Link::LoadedOnly => t!("dep_unused"),
        Link::Deferred => t!("dep_collapsed"),
        Link::OutsideCrop => t!("dep_padding"),
        Link::DepthLimit => t!("dep_depth_limit"),
        Link::ProbeLimit => t!("dep_sample_limit"),
        Link::ByteLimit => t!("dep_byte_limit"),
        Link::ReplayLimit => t!("dep_replay_limit"),
        Link::Damaged => t!("dep_corrupt"),
        Link::MissingIndex => t!("dep_no_index"),
        Link::DecodeFailed => t!("dep_decode_failed"),
        Link::PredictionFailed => t!("dep_prediction_failed"),
        Link::NoReconstruction => t!("dep_no_reconstruction"),
        Link::NoFilters => t!("dep_no_filters"),
        Link::Unverified => t!("dep_unverified"),
        Link::MissingReference => t!("dep_missing_ref"),
        Link::InputMismatch => t!("dep_mismatch"),
    }
}

fn role(role: ReadRole) -> String {
    match role {
        ReadRole::Fir([x, y]) => format!("H {x} · V {y}"),
        ReadRole::IntegerSample => t!("dep_integer").into(),
        ReadRole::HorizontalTap(k) => t!("dep_horizontal", taps = k).into_owned(),
        ReadRole::VerticalTap(k) => t!("dep_vertical", taps = k).into_owned(),
        ReadRole::DiagonalTap([x, y]) => t!("dep_diagonal", width = x, height = y).into_owned(),
        ReadRole::SharedRow([x, y]) => t!("dep_combined", width = x, height = y).into_owned(),
        ReadRole::LoadedOnly => t!("dep_read_only").into(),
        ReadRole::Top => t!("dep_above").into(),
        ReadRole::Left => t!("dep_left").into(),
        ReadRole::Corner => t!("dep_upper_left").into(),
        ReadRole::Center => t!("dep_center").into(),
        ReadRole::SaoNeighbor => t!("dep_edge_neighbor").into(),
        ReadRole::Kernel => t!("dep_input").into(),
        ReadRole::PriorPrediction => t!("dep_prior_prediction").into(),
    }
}

fn weight(weighting: Option<Weighting>, list: usize, component: Component) -> String {
    match weighting {
        Some(mode @ (Weighting::Explicit(_) | Weighting::ExplicitPlane { .. })) => {
            let Some(w) = mode.explicit_weight(list, component) else {
                return String::new();
            };
            t!("dep_weight", weight = w.weight, denominator = w.log2_denom, offset = w.offset : {:+}).into_owned()
        }
        Some(Weighting::Implicit(weights)) => {
            t!("dep_implicit", weight = weights[list]).into_owned()
        }
        _ => String::new(),
    }
}

fn group(graph: &DependencyGraph, node: usize, operation: usize) -> DependencyGroup {
    let current = &graph.nodes[node];
    let op = &current.operations[operation];
    let count = op.edges.len();
    let (title, detail) = match op.kind {
        InputKind::Inter {
            list,
            slot,
            frame,
            before_filter,
            phase: [fx, fy],
            denominator,
            interpolated,
            fractional_bits,
            motion_qpel: [dx, dy],
            ..
        } => {
            let taps = op
                .edges
                .iter()
                .filter(|e| e.link != Link::LoadedOnly)
                .count();
            let phase = if fx == 0 && fy == 0 {
                t!("dep_integer").into_owned()
            } else {
                t!("dep_phase", x = fx, y = fy, scale = denominator).into_owned()
            };
            let value = if fractional_bits == 0 {
                interpolated.to_string()
            } else {
                let scale = 1 << fractional_bits;
                format!(
                    "{interpolated} / {scale} = {}",
                    f64::from(interpolated) / f64::from(scale)
                )
            };
            let weight = weight(current.weighting, list, graph.component);

            (
                if before_filter {
                    format!("L{list}[{slot}] · {}", t!("dep_block_copy"))
                } else {
                    format!("L{list}[{slot}] → #{}", frame.0)
                },
                t!(
                    "dep_interpolation",
                    stage = phase,
                    taps = taps,
                    dx = dx,
                    dy = dy,
                    value = value,
                    weight = weight
                )
                .into_owned(),
            )
        }
        InputKind::Intra {
            block,
            mode,
            default_value,
        } => {
            let desc = match default_value {
                Some(value) => t!("dep_fallback", value = value).into_owned(),
                None => t!("dep_neighbors", count = count).into_owned(),
            };
            (
                t!(
                    "dep_intra",
                    mode = mode,
                    width = block.width,
                    height = block.height
                )
                .into_owned(),
                desc,
            )
        }
        InputKind::Deblock {
            vertical,
            edge: (x, y),
            strength,
            before,
            after,
            ..
        } => {
            let axis = if vertical { t!("dep_v") } else { t!("dep_h") };
            (
                t!("dep_deblock", direction = axis, strength = strength).into_owned(),
                t!("dep_edge", x = x, y = y, inputs = count, before = before, after = after, delta = i32::from(after) - i32::from(before) : {:+}).into_owned(),
            )
        }
        InputKind::Sao {
            edge_class,
            offset,
            before,
            after,
        } => (
            edge_class.map_or_else(
                || t!("dep_band").into(),
                |n| t!("dep_edge_class", class = n).into_owned(),
            ),
            t!("dep_sao_input", offset = offset : {:+}, before = before, after = after)
                .into_owned(),
        ),
    };
    let rows = op
        .edges
        .iter()
        .enumerate()
        .map(|(i, edge)| {
            let read = edge.read;
            let (x, y) = read.at;
            let position = match read.extended_from {
                Some((a, b)) => format!("({a}, {b}) → ({x}, {y})"),
                None => format!("({x}, {y})"),
            };
            let (status, target) = match edge.link {
                Link::Node(i) => (t!("dep_sample", value = i + 1).into_owned(), Some(i)),
                Link::DepthLimit if graph.limits.depth == 0 => {
                    (t!("dep_direct_only").into_owned(), None)
                }
                other => (stop(other).into_owned(), None),
            };
            let can_follow = current.issue.is_none() && edge.link.can_follow(current.depth);
            DependencyRow {
                position,
                value: read.value,
                role: role(read.role),
                status,
                target,
                follow: can_follow.then_some(InputIndex {
                    node,
                    operation,
                    edge: i,
                }),
                extended: read.extended_from.is_some(),
            }
        })
        .collect();
    DependencyGroup {
        title,
        detail,
        rows,
    }
}

pub fn project_dependencies(graph: &DependencyGraph, selected: usize) -> Option<DependencyReport> {
    let current = graph.nodes.get(selected)?;
    let nodes = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(i, node)| {
            let (x, y) = node.address.at;
            let source = match (i, node.depth) {
                (0, _) => t!("dep_pinned").into(),
                (_, 0) => t!("dep_region").into(),
                (_, 1) => t!("dep_one_layer").into(),
                (_, n) => t!("dep_layers", count = n).into_owned(),
            };
            (
                format!("{}. #{}  ({x}, {y})", i + 1, node.address.frame.0),
                format!("{source} · {}", stage(node.address.stage)),
            )
        })
        .collect();
    let (x, y) = current.address.at;
    let title = t!("dep_sample_info", x = x, y = y, frame = current.address.frame.0, poc = current.poc, plane = graph.component : {:?}, depth = current.bit_depth).into_owned();
    let equation = match (current.predictor, current.residual) {
        (Some(p), Some(r)) => {
            t!("dep_prediction", prediction = p, residual = r : {:+}, result = current.pre_filter)
                .into_owned()
        }
        _ => format!("PCM {}", current.pre_filter),
    };
    let path = if current.address.stage == Stage::PreFilter {
        equation
    } else {
        format!(
            "{equation} → {} {}",
            stage(current.address.stage),
            current.value
        )
    };
    let roots = graph
        .roots
        .iter()
        .filter(|root| matches!(root.link, Link::Node(_)))
        .count();
    let mut notices = Vec::new();
    if let Some(reason) = current.issue {
        notices.push(reason.into());
    }
    if !graph.focused && roots < graph.roots.len() {
        let reason = graph
            .roots
            .iter()
            .find(|root| root.link.incomplete())
            .map_or(t!("dep_partial"), |root| stop(root.link));
        notices.push(
            t!(
                "dep_checked",
                reason = reason,
                checked = roots,
                total = graph.roots.len()
            )
            .into_owned(),
        );
    }
    // Depth is the user's requested boundary. Report unexpected stops and
    // budget limits separately, without hiding a later verification failure.
    let mut limit = None;
    let mut failure = graph.nodes.iter().find_map(|n| n.issue).map(Cow::Borrowed);
    for link in graph.roots.iter().map(|r| r.link).chain(
        graph
            .nodes
            .iter()
            .flat_map(|n| &n.operations)
            .flat_map(|op| &op.edges)
            .map(|e| e.link),
    ) {
        match link {
            Link::ProbeLimit | Link::ByteLimit => {
                limit.get_or_insert(stop(link));
            }
            Link::DepthLimit | Link::OutsideCrop => {}
            link if link.incomplete() => {
                failure.get_or_insert(stop(link));
            }
            _ => {}
        }
    }
    for reason in [failure, limit].into_iter().flatten() {
        if !notices.iter().any(|s| s.starts_with(reason.as_ref())) {
            notices.push(reason.into());
        }
    }
    let count = graph.nodes.len();
    let scope = match graph.nodes.iter().map(|n| n.depth).max().unwrap_or(0) {
        0 => t!("dep_direct").into(),
        1 => t!("dep_one_layer").into(),
        n => t!("dep_layers", count = n).into_owned(),
    };
    let summary = if graph.focused {
        t!("dep_selected_path", path = scope).into_owned()
    } else {
        t!("dep_count", count = count, details = scope).into_owned()
    };
    let groups = (0..current.operations.len())
        .map(|i| group(graph, selected, i))
        .collect();
    Some(DependencyReport {
        title,
        path,
        summary,
        notices,
        nodes,
        groups,
    })
}
