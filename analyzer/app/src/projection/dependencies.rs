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
        Stage::Output => "输出",
        Stage::Deblocked => "去块后",
        Stage::PreFilter => "滤波前",
        Stage::BeforeEdge(_) => "边界处理前",
    }
}

fn stop(link: Link) -> &'static str {
    match link {
        Link::Node(_) => "展开",
        Link::Local => "当前位置",
        Link::LoadedOnly => "未参与计算",
        Link::Deferred => "未展开",
        Link::OutsideCrop => "编码填充区",
        Link::DepthLimit => "已到深度上限",
        Link::ProbeLimit => "达到采样上限",
        Link::ByteLimit => "达到字节上限",
        Link::ReplayLimit => "达到重放上限",
        Link::Damaged => "数据损坏",
        Link::MissingIndex => "缺少图像索引",
        Link::DecodeFailed => "解码失败",
        Link::PredictionFailed => "预测失败",
        Link::NoReconstruction => "无重建数据",
        Link::NoFilters => "无滤波数据",
        Link::Unverified => "尚未验证",
        Link::MissingReference => "缺少参考帧",
        Link::InputMismatch => "输入不匹配",
    }
}

fn role(role: ReadRole) -> String {
    match role {
        ReadRole::Fir([x, y]) => format!("H {x} · V {y}"),
        ReadRole::AvcFull => "整像素".into(),
        ReadRole::AvcHorizontal(k) => format!("水平 {k}"),
        ReadRole::AvcVertical(k) => format!("垂直 {k}"),
        ReadRole::AvcDiagonal([x, y]) => format!("对角 {x} × {y}"),
        ReadRole::AvcSharedRow([x, y]) => format!("水平与对角 {x} × {y}"),
        ReadRole::LoadedOnly => "仅读取".into(),
        ReadRole::Top => "上方".into(),
        ReadRole::Left => "左侧".into(),
        ReadRole::Corner => "左上".into(),
        ReadRole::Center => "中心".into(),
        ReadRole::SaoNeighbor => "边缘相邻点".into(),
        ReadRole::Kernel => "滤波输入".into(),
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
                " · 权重 {} · 分母对数 log₂ {} · 偏移 {:+}",
                w.weight, w.log2_denom, w.offset
            )
        }
        Some(Weighting::Implicit(weights)) => format!(" · 隐式权重 {} / 64", weights[list]),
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
                "整像素".to_string()
            } else {
                format!("相位 ({fx}, {fy})/{denominator}")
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
                format!("{phase} · {taps} 个抽头 · MV ({dx}, {dy})/4 · 插值 {value}{weight}"),
            )
        }
        InputKind::Intra {
            block,
            mode,
            default_value,
        } => {
            let desc = match default_value {
                Some(value) => format!("无相邻点 · 默认值 {value}"),
                None => format!("块周围取 {count} 个相邻点 · 滤波前"),
            };
            (
                format!("帧内 {}×{} · 模式 {mode}", block.width, block.height),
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
            let axis = if vertical { "垂直" } else { "水平" };
            (
                format!("{axis}去块滤波 · bS {strength}"),
                format!(
                    "边界 ({x}, {y}) · {count} 个输入 · {before} → {after} ({:+})",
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
            edge_class.map_or_else(
                || "SAO · 带状偏移".into(),
                |n| format!("SAO · 边缘分类 {n}"),
            ),
            format!("去块后输入 · 偏移 {offset:+} · {before} → {after}"),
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
                Link::Node(i) => (format!("采样 {}", i + 1), Some(i)),
                Link::DepthLimit if graph.limits.depth == 0 => ("仅直接输入".to_owned(), None),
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
                (0, _) => "锁定点".into(),
                (_, 0) => "区域".into(),
                (_, 1) => "1 层".into(),
                (_, n) => format!("{n} 层"),
            };
            (
                format!("{}. #{}  ({x}, {y})", i + 1, node.address.frame.0),
                format!("{source} · {}", stage(node.address.stage)),
            )
        })
        .collect();
    let (x, y) = current.address.at;
    let title = format!(
        "#{} · POC {} · 编码坐标 {:?} ({x}, {y}) · {}-bit",
        current.address.frame.0, current.poc, graph.component, current.bit_depth
    );
    let equation = match (current.predictor, current.residual) {
        (Some(p), Some(r)) => format!("预测 {p} · 残差 {r:+} → {}", current.pre_filter),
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
            .map_or("不完整", |root| stop(root.link));
        notices.push(format!(
            "{reason} · 已检查区域内 {roots}/{} 个采样点",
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
    let scope = match graph.nodes.iter().map(|n| n.depth).max().unwrap_or(0) {
        0 => "直接输入".into(),
        1 => "1 层".into(),
        n => format!("{n} 层"),
    };
    let summary = if graph.focused {
        format!("选中路径 · {scope}")
    } else {
        format!("{count} 个采样点 · {scope}")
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
