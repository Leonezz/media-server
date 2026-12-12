//! Build one syntax tree while tracking the currently open scopes.
use std::{borrow::Cow, fmt};

use tokio_util::bytes::Bytes;

use super::{
    BitCoding, BitOrder, BitPos, BitSpan, FieldDescriptor, FieldSpec, InspectLabel, InspectReport,
    NodeId, NodeStatus, ScopeSpec, SyntaxDiagnostic, SyntaxNode, SyntaxTree, SyntaxValue,
};

#[derive(Debug, Default)]
pub(crate) struct SyntaxTreeBuilder {
    tree: SyntaxTree,
    scope_stack: Vec<NodeId>,
}

impl SyntaxTreeBuilder {
    pub(crate) fn with_root(root_scope: ScopeSpec, bit_order: BitOrder) -> Self {
        let mut this = Self {
            tree: SyntaxTree {
                nodes: Vec::with_capacity(32),
                ..Default::default()
            },
            scope_stack: Vec::with_capacity(8),
        };
        this.enter_scope(root_scope.descriptor(), None, BitPos::new(0, 0), bit_order);
        this
    }

    pub(crate) fn ebsp_escapes(&self) -> &[u32] {
        &self.tree.ebsp_escapes
    }

    pub(crate) fn ebsp_escapes_mut(&mut self) -> &mut Vec<u32> {
        &mut self.tree.ebsp_escapes
    }

    #[inline]
    fn current_parent(&self) -> Option<NodeId> {
        self.scope_stack.last().copied()
    }

    pub(in crate::inspect) fn current_scope_mut(&mut self) -> Option<&mut SyntaxNode> {
        let id = self.current_parent()?;
        self.tree.nodes.get_mut(id.index())
    }

    pub(in crate::inspect) fn last_field_mut(
        &mut self,
        field: FieldSpec,
    ) -> Option<&mut SyntaxNode> {
        let parent = self.current_parent()?;
        self.tree.nodes.last_mut().filter(|node| {
            node.parent == Some(parent)
                && node.status == NodeStatus::Ok
                && node.coding != BitCoding::Group
                && std::ptr::eq(node.desc, field.descriptor())
        })
    }

    #[inline]
    fn current_depth(&self) -> u16 {
        self.scope_stack.len() as u16
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_node(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        span: BitSpan,
        coding: BitCoding,
        value: SyntaxValue,
        meaning: Option<Cow<'static, str>>,
        status: NodeStatus,
    ) -> NodeId {
        let id = NodeId(self.tree.nodes.len() as u32);
        let parent = self.current_parent();
        let depth = self.current_depth();
        self.tree.nodes.push(SyntaxNode {
            id,
            parent,
            depth,
            desc,
            index,
            span,
            coding,
            value,
            meaning,
            status,
        });
        id
    }

    /// A mapping error preserves the raw wire value and anchors the diagnostic to its span.
    pub(crate) fn push_mapped<T: InspectLabel, E: fmt::Display>(
        &mut self,
        field: FieldSpec,
        span: BitSpan,
        coding: BitCoding,
        raw: SyntaxValue,
        result: Result<T, E>,
    ) -> Result<T, E> {
        let (meaning, status) = match &result {
            Ok(value) => (value.inspect_label(), NodeStatus::Ok),
            Err(_) => (None, NodeStatus::Invalid),
        };
        let id = self.push_node(field.descriptor(), None, span, coding, raw, meaning, status);
        if let Err(err) = &result {
            self.push_diagnostic(id, span, err.to_string());
        }
        result
    }

    pub(crate) fn push_diagnostic(&mut self, node_id: NodeId, span: BitSpan, message: String) {
        self.tree.diagnostics.push(SyntaxDiagnostic {
            node_id,
            span,
            message,
        });
    }

    #[inline]
    pub(crate) fn diagnostics_len(&self) -> usize {
        self.tree.diagnostics.len()
    }

    pub(crate) fn max_child_end_byte(&self) -> usize {
        self.tree
            .nodes
            .iter()
            .skip(1)
            .map(|n| n.span.end.byte as usize)
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn enter_scope(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        start: BitPos,
        bit_order: BitOrder,
    ) -> NodeId {
        let id = self.push_node(
            desc,
            index,
            BitSpan::empty(start, bit_order),
            BitCoding::Group,
            SyntaxValue::Group,
            None,
            NodeStatus::Ok,
        );
        self.scope_stack.push(id);
        id
    }

    pub(crate) fn exit_scope(
        &mut self,
        scope_id: NodeId,
        end: BitPos,
        effective_bits: u32,
        failed_status: Option<NodeStatus>,
    ) {
        while let Some(top) = self.scope_stack.pop() {
            if let Some(node) = self.tree.nodes.get_mut(top.index()) {
                node.span.end = end;
                if top == scope_id {
                    node.span.effective_bits = effective_bits;
                }
                if let Some(st) = failed_status
                    && node.status == NodeStatus::Ok
                {
                    node.status = st;
                }
            }
            if top == scope_id {
                break;
            }
        }
    }

    pub(crate) fn latest_child_failure_since(&self, scope_id: NodeId) -> NodeStatus {
        for n in &self.tree.nodes[(scope_id.index() + 1)..] {
            if n.status == NodeStatus::Truncated {
                return NodeStatus::Truncated;
            }
            if n.status == NodeStatus::Invalid {
                return NodeStatus::Invalid;
            }
        }
        NodeStatus::Invalid
    }

    pub(crate) fn mount_at_current_scope(&mut self, base_byte_offset: u32, subtree: SyntaxTree) {
        if let Some(parent) = self.current_parent() {
            self.tree.mount_subtree(parent, base_byte_offset, subtree);
        }
    }

    pub(crate) fn attach_to_last_node(
        &mut self,
        label: &'static str,
        bytes: Bytes,
        tree: SyntaxTree,
    ) {
        let parent_node = self.tree.nodes.last().map(|n| n.id).unwrap_or(NodeId(0));
        self.tree.attach_decoded(parent_node, label, bytes, tree);
    }

    pub(crate) fn finish<T, E: fmt::Display>(
        mut self,
        end: BitPos,
        effective_bits: u32,
        parsed: Result<T, E>,
    ) -> InspectReport<T, E> {
        let err_status = if let Err(ref err) = parsed {
            let status = if self.tree.nodes.len() > 1 {
                self.latest_child_failure_since(NodeId(0))
            } else {
                NodeStatus::Invalid
            };
            if self.tree.diagnostics.is_empty() {
                let anchor = self.current_parent().unwrap_or(NodeId(0));
                let span = BitSpan::empty(end, BitOrder::Msb0);
                self.push_diagnostic(anchor, span, err.to_string());
            }
            Some(status)
        } else {
            None
        };

        self.exit_scope(NodeId(0), end, effective_bits, err_status);

        InspectReport {
            parsed,
            tree: self.tree,
        }
    }
}
