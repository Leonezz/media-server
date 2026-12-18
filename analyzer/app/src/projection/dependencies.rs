//! Dependency labels stay independent of the decoder and of the GUI. Show
//! observations in execution order and only link verified, expanded samples.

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
        Stage::Output => "Output",
        Stage::Deblocked => "After deblock",
        Stage::PreFilter => "Pre-filter",
        Stage::BeforeEdge(_) => "Before edge",
    }
}

fn stop(link: Link) -> &'static str {
    match link {
        Link::Node(_) => "Open",
        Link::Local => "Here",
        Link::LoadedOnly => "Unused",
        Link::Deferred => "Not selected",
        Link::OutsideCrop => "Coded padding",
        Link::DepthLimit => "Depth limit",
        Link::ProbeLimit => "Probe limit",
        Link::ByteLimit => "Byte limit",
        Link::ReplayLimit => "Replay limit",
        Link::Damaged => "Damaged",
        Link::MissingIndex => "No picture index",
        Link::DecodeFailed => "Decode failed",
        Link::PredictionFailed => "Prediction failed",
        Link::NoReconstruction => "No reconstruction",
        Link::NoFilters => "No filter stages",
        Link::Unverified => "Unverified",
        Link::MissingReference => "Missing reference",
        Link::InputMismatch => "Input mismatch",
    }
}

fn role(role: ReadRole) -> String {
    match role {
        ReadRole::Fir([x, y]) => format!("H {x} · V {y}"),
        ReadRole::AvcFull => "Full pel".into(),
        ReadRole::AvcHorizontal(k) => format!("Horizontal {k}"),
        ReadRole::AvcVertical(k) => format!("Vertical {k}"),
        ReadRole::AvcDiagonal([x, y]) => format!("Diagonal {x} × {y}"),
        ReadRole::AvcSharedRow([x, y]) => format!("H + diagonal {x} × {y}"),
        ReadRole::LoadedOnly => "Read only".into(),
        ReadRole::Top => "Top".into(),
        ReadRole::Left => "Left".into(),
        ReadRole::Corner => "Top left".into(),
        ReadRole::Center => "Center".into(),
        ReadRole::SaoNeighbor => "Edge neighbor".into(),
        ReadRole::Kernel => "Kernel input".into(),
    }
}

fn weight(weighting: Option<Weighting>, list: usize, component: Component) -> String {
    match weighting {
        Some(Weighting::Explicit(lists)) => {
            let Some(weights) = lists[list] else {
                return String::new();
            };
            let w = weights[component as usize];
            format!(
                " · Weight {} · log₂ denom {} · Offset {:+}",
                w.weight, w.log2_denom, w.offset
            )
        }
        Some(Weighting::Implicit(weights)) => format!(" · Implicit weight {} / 64", weights[list]),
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
                "Integer".to_string()
            } else {
                format!("Phase ({fx}, {fy})/{denominator}")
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
            let unit = if taps == 1 { "tap" } else { "taps" };
            (
                format!("L{list}[{slot}] → #{}", frame.0),
                format!(
                    "{phase} · {taps} {unit} · MV ({dx}, {dy})/4 · Interpolated {value}{weight}"
                ),
            )
        }
        InputKind::Intra {
            block,
            mode,
            default_value,
        } => {
            let desc = match default_value {
                Some(value) => format!("No neighbors · Default {value}"),
                None => format!("{count} neighbors gathered for the block · Pre-filter"),
            };
            (
                format!("Intra {}×{} · Mode {mode}", block.width, block.height),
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
            let axis = if vertical { "Vertical" } else { "Horizontal" };
            (
                format!("{axis} deblock · bS {strength}"),
                format!(
                    "Edge ({x}, {y}) · {count} kernel inputs · {before} → {after} ({:+})",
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
            edge_class.map_or_else(|| "SAO · Band".into(), |n| format!("SAO · Edge class {n}")),
            format!("Deblocked inputs · Offset {offset:+} · {before} → {after}"),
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
                Link::Node(i) => (format!("Sample {}", i + 1), Some(i)),
                Link::DepthLimit if graph.limits.depth == 0 => ("Direct only".to_owned(), None),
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
                (0, _) => "Lock".into(),
                (_, 0) => "Region".into(),
                (_, 1) => "1 hop".into(),
                (_, n) => format!("{n} hops"),
            };
            (
                format!("{}. #{}  ({x}, {y})", i + 1, node.address.frame.0),
                format!("{source} · {}", stage(node.address.stage)),
            )
        })
        .collect();
    let (x, y) = current.address.at;
    let title = format!(
        "#{} · POC {} · Coded {:?} ({x}, {y}) · {}-bit",
        current.address.frame.0, current.poc, graph.component, current.bit_depth
    );
    let equation = match (current.predictor, current.residual) {
        (Some(p), Some(r)) => format!("Prediction {p} · Residual {r:+} → {}", current.pre_filter),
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
            .map_or("Incomplete", |root| stop(root.link));
        notices.push(format!(
            "{reason} · {roots}/{} region samples inspected",
            graph.roots.len()
        ));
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
    let samples = if count == 1 { "sample" } else { "samples" };
    let scope = match graph.nodes.iter().map(|n| n.depth).max().unwrap_or(0) {
        0 => "Direct".into(),
        1 => "1 hop".into(),
        n => format!("{n} hops"),
    };
    let summary = if graph.focused {
        format!("Selected path · {scope}")
    } else {
        format!("{count} {samples} · {scope}")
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
