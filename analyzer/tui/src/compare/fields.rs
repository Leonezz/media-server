//! Inspect only materialized, unambiguous scalar fields in a common schema.
//! Selecting an indexed field in Bitstream also works on large, lazy tables.
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

use ratatui::text::Line;

use analyzer_app::SessionState;
use analyzer_core::{ByteBacking, InspectView, PayloadKind};
use wire_codec::{NodeId, NodeStatus, SyntaxNode, SyntaxValue};

use crate::ui::{ACCENT, DIM, WARNING, clean};

#[derive(Default)]
pub(super) struct Fields {
    a: Weak<InspectView>,
    b: Weak<InspectView>,
    selected: Option<NodeId>,
    lines: Vec<Line<'static>>,
}

impl Fields {
    pub(super) fn append(
        &mut self,
        rows: &mut Vec<Line<'static>>,
        a: &SessionState,
        b: &SessionState,
    ) {
        let (Some(left), Some(right)) = (&a.inspect_view, &b.inspect_view) else {
            rows.push(Line::styled("Syntax unavailable for this pair", DIM));
            return;
        };
        if [a, b].iter().any(|tab| tab.attachment_depth() != 0)
            || [left, right].iter().any(|view| {
                view.payload_kind == PayloadKind::TextUtf8
                    || matches!(
                        view.backing,
                        ByteBacking::Transport { .. } | ByteBacking::Redacted { .. }
                    )
            })
        {
            rows.push(Line::styled(
                "Syntax · select a media layer in both sources",
                DIM,
            ));
            return;
        }
        let owners = (Arc::downgrade(left), Arc::downgrade(right));
        let selected = a.selection.selected_node_id;
        if !self.a.ptr_eq(&owners.0) || !self.b.ptr_eq(&owners.1) || self.selected != selected {
            (self.a, self.b) = owners;
            self.selected = selected;
            self.lines = compare(left, right, selected);
        }
        rows.extend(self.lines.iter().cloned());
    }
}

fn scalar(node: &SyntaxNode) -> bool {
    node.status == NodeStatus::Ok
        && match node.value {
            SyntaxValue::Bool(_) | SyntaxValue::UInt(_) | SyntaxValue::Int(_) => true,
            SyntaxValue::Float(n) => n.is_finite(),
            _ => false,
        }
}

fn index<'a>(
    view: &'a InspectView,
    only: Option<(&SyntaxNode, &str)>,
) -> BTreeMap<String, Option<&'a SyntaxNode>> {
    let mut paths = BTreeMap::new();
    for node in view.tree.nodes.iter().skip(1) {
        if only.is_some_and(|(n, _)| (n.name(), n.index) != (node.name(), node.index)) {
            continue;
        }
        let path = view.tree.logical_node_path(node.id);
        if only.is_some_and(|(_, selected)| path != selected) {
            continue;
        }
        // Exact paths retain occurrence indices but ignore lazy range
        // wrappers. Never use a first suffix match for repeated fields.
        paths
            .entry(path)
            .and_modify(|entry| *entry = None)
            .or_insert_with(|| scalar(node).then_some(node));
    }
    paths
}

fn compare(a: &InspectView, b: &InspectView, selected: Option<NodeId>) -> Vec<Line<'static>> {
    const MAX_TREE: usize = 2048;
    const MAX_CHANGES: usize = 12;
    let root = |v: &InspectView| v.tree.root().map(SyntaxNode::name);
    if a.target != b.target || root(a) != root(b) {
        return vec![Line::styled("Syntax · different schemas", DIM)];
    }
    let selected = selected.and_then(|id| a.tree.get(id)).filter(|n| scalar(n));
    let large = a.tree.nodes.len().max(b.tree.nodes.len()) > MAX_TREE;
    if large && selected.is_none() {
        return vec![Line::styled(
            "Large syntax tree · select a field in A first",
            DIM,
        )];
    }
    let path = selected
        .filter(|_| large)
        .map(|n| a.tree.logical_node_path(n.id));
    let only = selected.zip(path.as_deref());
    let peers = index(b, only);
    let mut lines = Vec::new();
    let mut common = 0;
    let mut changed = 0;
    let mut picked = None;
    let mut more = false;
    for (path, node) in index(a, only) {
        let (Some(left), Some(Some(right))) = (node, peers.get(&path)) else {
            continue;
        };
        let chosen = selected.is_some_and(|n| n.id == left.id);
        let differs =
            left.value != right.value || left.span.effective_bits != right.span.effective_bits;
        common += 1;
        changed += usize::from(differs);
        if !chosen && (!differs || lines.len() >= MAX_CHANGES) {
            more |= differs;
            continue;
        }
        let reading = |node: &SyntaxNode| format!("{} ({}b)", node.value, node.span.effective_bits);
        let values = format!(
            "{} · A {} · B {}",
            clean(&path),
            reading(left),
            reading(right)
        );
        if chosen {
            picked = Some(Line::styled(format!("Selected · {values}"), ACCENT));
        } else {
            lines.push(Line::raw(values));
        }
    }
    if selected.is_some() && picked.is_none() {
        picked = Some(Line::styled("Selected field · no unique peer", WARNING));
    }
    if more {
        lines.push(Line::styled(
            "More changes · select a field in A to inspect it",
            DIM,
        ));
    }
    if let Some(line) = picked {
        lines.insert(0, line);
    }
    if common == 0 {
        if lines.is_empty() {
            lines.push(Line::styled("Syntax · no shared scalar fields", DIM));
        }
        return lines;
    }
    let scope = if large { "selected" } else { "shared scalars" };
    lines.insert(
        0,
        Line::styled(
            format!("Syntax · {changed} changed / {common} {scope}"),
            ACCENT,
        ),
    );
    lines
}
