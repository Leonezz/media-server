//! Maintain the origin of output limits while mounting and replacing syntax.
//! Wire keeps a single budget notice for a coordinate space, so the notice
//! alone cannot identify which codec units lost information.
use super::{InspectMessage, InspectView, PayloadKind, UnitRegion};
use wire_codec::{NodeId, SyntaxTree};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OutputLoss {
    exhausted: bool,
    failed: bool,
}

impl OutputLoss {
    fn of(tree: &SyntaxTree) -> Self {
        Self {
            exhausted: tree.output_budget_exhausted,
            failed: tree.omitted_child_failure,
        }
    }
}

/// Sparse ownership for tree-wide flags that have no diagnostic node.
/// No storage is allocated on the ordinary, unclipped path.
#[derive(Clone, Debug, Default)]
pub(super) struct ScopedLimits(Vec<(NodeId, OutputLoss)>);

impl ScopedLimits {
    fn add(&mut self, owner: NodeId, loss: OutputLoss) {
        if loss == OutputLoss::default() {
            return;
        }
        if let Some((_, current)) = self.0.iter_mut().find(|(node, _)| *node == owner) {
            current.exhausted |= loss.exhausted;
            current.failed |= loss.failed;
        } else {
            self.0.push((owner, loss));
        }
    }

    fn keep_record(&mut self, record: OutputLoss) {
        if self.0.is_empty() {
            self.add(NodeId(0), record);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    // A lazy expansion can add its own record limits as well as mount an
    // independently limited child. Keep only the former at the record root.
    pub(super) fn begin_append(&mut self, tree: &mut SyntaxTree) -> OutputLoss {
        let previous = OutputLoss::of(tree);
        self.keep_record(previous);
        tree.output_budget_exhausted = false;
        tree.omitted_child_failure = false;
        previous
    }

    pub(super) fn finish_append(
        &mut self,
        tree: &mut SyntaxTree,
        first: usize,
        previous: OutputLoss,
    ) {
        let mut record = OutputLoss::of(tree);
        for (_, child) in self.0.iter().filter(|(id, _)| id.index() >= first) {
            record.exhausted &= !child.exhausted;
            record.failed &= !child.failed;
        }
        self.add(NodeId(0), record);
        tree.output_budget_exhausted |= previous.exhausted;
        tree.omitted_child_failure |= previous.failed;
    }

    pub(super) fn replace(
        &mut self,
        ids: &[Option<NodeId>],
        region: UnitRegion,
        whole: Option<NodeId>,
        tree: &mut SyntaxTree,
        source: &SyntaxTree,
    ) {
        self.keep_record(OutputLoss::of(tree));
        if !self.0.is_empty() {
            self.0.retain_mut(|(owner, _)| {
                if whole.is_some() && (whole == Some(*owner) || *owner == region.branch) {
                    return false;
                }
                // A partial branch cannot replace the record's own omissions.
                *owner = match ids.get(owner.index()).copied().flatten() {
                    Some(new) => new,
                    None if whole.is_some() => return false,
                    None => region.branch,
                };
                true
            });
            tree.output_budget_exhausted = self.0.iter().any(|(_, l)| l.exhausted);
            tree.omitted_child_failure = self.0.iter().any(|(_, l)| l.failed);
            if !tree.output_budget_exhausted {
                tree.diagnostics.retain(|d| !d.is_budget_notice());
            }
        }
        self.add(region.branch, OutputLoss::of(source));
    }

    pub(super) fn failed_since(&self, first: usize) -> impl Iterator<Item = NodeId> + '_ {
        self.0
            .iter()
            .filter(move |(owner, loss)| loss.failed && owner.index() >= first)
            .map(|(owner, _)| *owner)
    }
}

impl InspectView {
    /// Append a codec unit in the same byte domain as its record. Relay
    /// its diagnostic only when the record has no error of its own.
    pub fn mount_unit(&mut self, parent: NodeId, unit: SyntaxTree, error: Option<InspectMessage>) {
        self.limits.keep_record(OutputLoss::of(&self.tree));
        let loss = OutputLoss::of(&unit);
        let root = self.tree.mount_subtree(parent, 0, unit);
        if self.error_message.is_none() && error.is_some() {
            self.error_message = error;
            self.error_node = root;
        }
        if let Some(root) = root {
            self.limits.add(root, loss);
            if self.payload_kind == PayloadKind::Binary && !self.tree.ebsp_escapes.is_empty() {
                self.payload_kind = PayloadKind::EbspNal;
            }
        }
    }

    /// Mount a record view and translate the owners of any omitted syntax
    /// along with the wire node ids. Record messages remain local to the child.
    pub fn mount_record(&mut self, parent: NodeId, offset: u32, mut child: Self) -> Option<NodeId> {
        child.limits.keep_record(OutputLoss::of(&child.tree));
        self.limits.keep_record(OutputLoss::of(&self.tree));
        let root = self.tree.mount_subtree(parent, offset, child.tree)?;
        // The successful mount already shifted every child id by this root.
        self.limits.0.extend(
            child
                .limits
                .0
                .into_iter()
                .map(|(id, loss)| (NodeId(root.0 + id.0), loss)),
        );
        Some(root)
    }
}
