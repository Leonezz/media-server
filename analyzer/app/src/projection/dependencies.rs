//! Dependency labels stay independent of the decoder and of the GUI. Show
//! observations in execution order and only link verified, expanded samples.

use crate::tr;
use analyzer_core::{
    dependencies::{DependencyGraph, InputIndex, InputKind, Link, ReadRole, Stage},
    prediction::Weighting,
    reconstruction::Component,
};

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

fn stage(stage: Stage) -> &'static str {
    match stage {
        Stage::Output => tr!(dep_output),
        Stage::Deblocked => tr!(dep_deblocked),
        Stage::PreFilter => tr!(dep_unfiltered),
        Stage::BeforeEdge(_) => tr!(dep_before_edge),
    }
}

fn stop(link: Link) -> &'static str {
    match link {
        Link::Node(_) => tr!(dep_expand),
        Link::Local => tr!(dep_location),
        Link::LoadedOnly => tr!(dep_unused),
        Link::Deferred => tr!(dep_collapsed),
        Link::OutsideCrop => tr!(dep_padding),
        Link::DepthLimit => tr!(dep_depth_limit),
        Link::ProbeLimit => tr!(dep_sample_limit),
        Link::ByteLimit => tr!(dep_byte_limit),
        Link::ReplayLimit => tr!(dep_replay_limit),
        Link::Damaged => tr!(dep_corrupt),
        Link::MissingIndex => tr!(dep_no_index),
        Link::DecodeFailed => tr!(dep_decode_failed),
        Link::PredictionFailed => tr!(dep_prediction_failed),
        Link::NoReconstruction => tr!(dep_no_reconstruction),
        Link::NoFilters => tr!(dep_no_filters),
        Link::Unverified => tr!(dep_unverified),
        Link::MissingReference => tr!(dep_missing_ref),
        Link::InputMismatch => tr!(dep_mismatch),
    }
}

fn role(role: ReadRole) -> String {
    match role {
        ReadRole::Fir([x, y]) => format!("H {x} · V {y}"),
        ReadRole::AvcFull => tr!(dep_integer).into(),
        ReadRole::AvcHorizontal(k) => tr!(dep_horizontal, k),
        ReadRole::AvcVertical(k) => tr!(dep_vertical, k),
        ReadRole::AvcDiagonal([x, y]) => tr!(dep_diagonal, x, y),
        ReadRole::AvcSharedRow([x, y]) => tr!(dep_combined, x, y),
        ReadRole::LoadedOnly => tr!(dep_read_only).into(),
        ReadRole::Top => tr!(dep_above).into(),
        ReadRole::Left => tr!(dep_left).into(),
        ReadRole::Corner => tr!(dep_upper_left).into(),
        ReadRole::Center => tr!(dep_center).into(),
        ReadRole::SaoNeighbor => tr!(dep_edge_neighbor).into(),
        ReadRole::Kernel => tr!(dep_input).into(),
    }
}

fn weight(weighting: Option<Weighting>, list: usize, component: Component) -> String {
    match weighting {
        Some(Weighting::Explicit(lists)) => {
            let Some(weights) = lists[list] else {
                return String::new();
            };
            let w = weights[component as usize];
            tr!(dep_weight, w.weight, w.log2_denom, w.offset)
        }
        Some(Weighting::Implicit(weights)) => tr!(dep_implicit, weights[list]),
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
                tr!(dep_integer).to_string()
            } else {
                tr!(dep_phase, fx, fy, denominator)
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
                format!("L{list}[{slot}] → #{}", frame.0),
                tr!(dep_interpolation, phase, taps, dx, dy, value, weight),
            )
        }
        InputKind::Intra {
            block,
            mode,
            default_value,
        } => {
            let desc = match default_value {
                Some(value) => tr!(dep_fallback, value),
                None => tr!(dep_neighbors, count),
            };
            (tr!(dep_intra, mode, block.width, block.height), desc)
        }
        InputKind::Deblock {
            vertical,
            edge: (x, y),
            strength,
            before,
            after,
            ..
        } => {
            let axis = if vertical { tr!(dep_v) } else { tr!(dep_h) };
            (
                tr!(dep_deblock, axis, strength),
                tr!(
                    dep_edge,
                    x,
                    y,
                    count,
                    before,
                    after,
                    i32::from(after) - i32::from(before)
                ),
            )
        }
        InputKind::Sao {
            edge_class,
            offset,
            before,
            after,
        } => (
            edge_class.map_or_else(|| tr!(dep_band).into(), |n| tr!(dep_edge_class, n)),
            tr!(dep_sao_input, offset, before, after),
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
                Link::Node(i) => (tr!(dep_sample, i + 1), Some(i)),
                Link::DepthLimit if graph.limits.depth == 0 => {
                    (tr!(dep_direct_only).to_owned(), None)
                }
                other => (stop(other).to_owned(), None),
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
                (0, _) => tr!(dep_pinned).into(),
                (_, 0) => tr!(dep_region).into(),
                (_, 1) => tr!(dep_one_layer).into(),
                (_, n) => tr!(dep_layers, n),
            };
            (
                format!("{}. #{}  ({x}, {y})", i + 1, node.address.frame.0),
                format!("{source} · {}", stage(node.address.stage)),
            )
        })
        .collect();
    let (x, y) = current.address.at;
    let title = tr!(
        dep_sample_info,
        x,
        y,
        current.address.frame.0,
        current.poc,
        graph.component,
        current.bit_depth
    );
    let equation = match (current.predictor, current.residual) {
        (Some(p), Some(r)) => tr!(dep_prediction, p, r, current.pre_filter),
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
            .map_or(tr!(dep_partial), |root| stop(root.link));
        notices.push(tr!(dep_checked, reason, roots, graph.roots.len()));
    }
    // Depth is the user's requested boundary. Report unexpected stops and
    // budget limits separately, without hiding a later verification failure.
    let mut limit = None;
    let mut failure = graph.nodes.iter().find_map(|n| n.issue);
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
        if !notices.iter().any(|s| s.starts_with(reason)) {
            notices.push(reason.into());
        }
    }
    let count = graph.nodes.len();
    let scope = match graph.nodes.iter().map(|n| n.depth).max().unwrap_or(0) {
        0 => tr!(dep_direct).into(),
        1 => tr!(dep_one_layer).into(),
        n => tr!(dep_layers, n),
    };
    let summary = if graph.focused {
        tr!(dep_selected_path, scope)
    } else {
        tr!(dep_count, count, scope)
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
