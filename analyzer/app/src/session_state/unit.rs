//! Context-dependent fields use the same disclosure and selection as ordinary
//! fields. The tab owns the request. A worker only borrows its lifetime.
use std::sync::{Arc, Weak};

use analyzer_core::{AnalysisSession, ExpansionError, InspectView, inspect::UnitRegion};
use analyzer_playback::{FrameError, UnitInspector};
use wire_codec::{BitHit, BitPos, InspectFocus, NodeId, SyntaxValue};

use super::SessionState;
use crate::{AnalysisView, FieldPosition, InspectorTab};

enum Reveal {
    Open,
    Bit(BitPos),
    Restore(FieldPosition),
}

impl Reveal {
    fn resolve(&self, view: &InspectView) -> Option<NodeId> {
        match self {
            Reveal::Open => None,
            Reveal::Bit(pos) => match view.tree.node_at_bit(*pos) {
                BitHit::Node(id) => Some(id),
                _ => None,
            },
            Reveal::Restore(field) => view
                .tree
                .find_by_path(&field.path)
                .filter(|n| view.tree.node_path(n.id) == field.path)
                .map(|n| n.id),
        }
    }
}

pub(super) struct UnitRequest {
    owner: Arc<()>,
    parent: Weak<InspectView>,
    source: analyzer_core::SourceId,
    revision: u64,
    region: UnitRegion,
    node: NodeId,
    reveal: Reveal,
    inspect: UnitInspector,
}

impl UnitRequest {
    fn matches(&self, tab: &SessionState) -> bool {
        let Some(view) = &tab.inspect_view else {
            return false;
        };
        self.source == tab.session.source_id
            && (self.revision == tab.session.revision
                || tab.session.extends_revision(self.revision))
            && self.parent.ptr_eq(&Arc::downgrade(view))
            && tab.selection.selected_node_id == Some(self.node)
            && (tab.analysis_view == AnalysisView::Timing
                || (tab.analysis_view == AnalysisView::Bitstream
                    && tab.inspector_tab == InspectorTab::SyntaxHex))
            && ((tab.collapsed_paths.is_empty()
                && tab.syntax_scope.layers == crate::SyntaxLayers::ALL)
                || tab
                    .syntax_rows()
                    .iter()
                    .any(|r| !r.enclosing && r.id == self.node))
    }
}

/// A private replay and tree edit. Neither operation runs in the reducer.
pub struct UnitJob {
    owner: Weak<()>,
    session: Arc<AnalysisSession>,
    view: Arc<InspectView>,
    region: UnitRegion,
    focus: Option<usize>,
    inspect: UnitInspector,
}

pub(super) enum Failure {
    Read(FrameError),
    Expand(ExpansionError),
}

pub(super) struct UnitFailure {
    node: NodeId,
    message: String,
    // A temporary loss of reference data must not turn a pinned field into
    // a pin on its parent. A new user selection supersedes this intent.
    pub(super) restore: Option<FieldPosition>,
}

impl Failure {
    pub(super) fn message(self) -> String {
        match self {
            Self::Read(e) => rust_i18n::t!(
                "bitstream_field_unavailable",
                frame = e.frame_id().0,
                reason = e.summary()
            )
            .into_owned(),
            Self::Expand(e) => {
                super::inspection::report_expand_failure("inspect.expand_unit", &e);
                rust_i18n::t!("bitstream_field_missing").into_owned()
            }
        }
    }
}

pub(super) fn read_page(
    session: &AnalysisSession,
    view: &InspectView,
    region: UnitRegion,
    inspect: UnitInspector,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<InspectView>, Failure> {
    if cancelled() {
        return Ok(None);
    }
    let unit = session
        .sub_unit(region.unit)
        .ok_or(Failure::Expand(ExpansionError::NoMatch))?;
    let detail = inspect(session, unit, focus, cancelled).map_err(Failure::Read);
    if cancelled() {
        return Ok(None);
    }
    view.with_unit_page(session, region, detail?)
        .map(Some)
        .map_err(Failure::Expand)
}

pub struct UnitResult {
    owner: Weak<()>,
    page: Result<InspectView, Failure>,
}

impl UnitJob {
    pub fn cancelled(&self) -> bool {
        self.owner.strong_count() == 0
    }

    pub fn run(self) -> Option<UnitResult> {
        let page = read_page(
            &self.session,
            &self.view,
            self.region,
            self.inspect,
            self.focus.map(InspectFocus::Byte),
            &mut || self.cancelled(),
        )
        .transpose()?;
        if self.cancelled() {
            return None;
        }
        Some(UnitResult {
            owner: self.owner,
            page,
        })
    }
}

impl SessionState {
    pub(super) fn containing_unit(
        &self,
        view: &InspectView,
        mut node: NodeId,
    ) -> Option<UnitRegion> {
        loop {
            if let Some(region) = view.unit_region(&self.session, node) {
                return Some(region);
            }
            node = view.tree.get(node)?.parent?;
        }
    }

    pub(crate) fn deferred_node(&self, view: &InspectView, id: NodeId) -> Option<UnitRegion> {
        let node = view.tree.get(id)?;
        let region = match node.value {
            SyntaxValue::OmittedRange { .. } => self.containing_unit(view, id)?,
            // Some readers can only identify a bounded byte range until
            // its reference state is available. Require the same exact
            // indexed unit and registered provider as for a parsed group.
            SyntaxValue::Group | SyntaxValue::BytesRange { .. } => {
                let region = view.unit_region(&self.session, id)?;
                // A broken reference must not hide fields the ordinary reader
                // already knows. Keep its children and ordinary disclosure.
                if view.unit_loaded(region.unit)
                    || self
                        .unit_failure
                        .as_ref()
                        .is_some_and(|failure| failure.node == id)
                {
                    return None;
                }
                region
            }
            _ => return None,
        };
        self.playback.unit_inspector(&self.session, region.unit)?;
        Some(region)
    }

    pub fn unit_loading(&self, id: NodeId) -> bool {
        self.unit_request.as_ref().is_some_and(|r| r.node == id)
    }

    pub fn unit_problem(&self, id: NodeId) -> Option<&str> {
        if let Some(failure) = &self.unit_failure
            && failure.node == id
        {
            return Some(&failure.message);
        }
        let view = self.inspect_view.as_ref()?;
        view.unit_error(view.unit_region(&self.session, id)?.unit)
    }

    pub(crate) fn cancel_unit_request(&mut self) {
        self.unit_request = None;
    }

    /// Appending rows keeps node IDs stable but changes the parent arena.
    /// A worker that cloned the old parent must not overwrite the new rows.
    pub(super) fn rebind_unit_request(&mut self) {
        if let (Some(request), Some(view)) = (&mut self.unit_request, &self.inspect_view) {
            request.owner = Arc::new(());
            request.parent = Arc::downgrade(view);
            request.revision = self.session.revision;
        }
    }

    pub(super) fn expand_unit_node(&mut self, id: NodeId) -> bool {
        if self.unit_loading(id) {
            self.cancel_unit_request();
            return true;
        }
        let Some(view) = &self.inspect_view else {
            return false;
        };
        let Some(region) = self.deferred_node(view, id) else {
            return false;
        };
        let reveal = if id == region.branch {
            Reveal::Open
        } else {
            Reveal::Bit(view.tree.nodes[id.index()].span.start)
        };
        self.request_unit(region, id, reveal)
    }

    /// Search and saved positions may select an already parsed child inside
    /// a closed branch. Reveal that exact path, even for a zero-bit symbol.
    pub(super) fn reveal_unit_field(&mut self) {
        if self.unit_request.is_some() {
            return;
        }
        let (Some(view), Some(id)) = (&self.inspect_view, self.selection.selected_node_id) else {
            return;
        };
        let Some(region) = self.containing_unit(view, id) else {
            return;
        };
        if id == region.branch || self.deferred_node(view, region.branch).is_none() {
            return;
        }
        let field = FieldPosition {
            target: view.target,
            path: view.tree.node_path(id),
            byte: self.selection.selected_byte_offset,
            context_byte: Some(view.tree.nodes[id.index()].span.start.byte as usize),
            pending_bit: None,
            embedded_packet: self.mounted_tag(id).map(|(packet, _)| packet),
        };
        self.request_unit(region, region.branch, Reveal::Restore(field));
    }

    pub(super) fn request_unit_at(
        &mut self,
        hit: NodeId,
        pos: BitPos,
        restore: Option<&FieldPosition>,
    ) -> bool {
        let Some(view) = &self.inspect_view else {
            return false;
        };
        let Some(region) = self.containing_unit(view, hit) else {
            return false;
        };
        if self
            .unit_failure
            .as_ref()
            .is_some_and(|failure| failure.node == region.branch)
        {
            return false;
        }
        let node = &view.tree.nodes[hit.index()];
        let loaded = view.unit_loaded(region.unit);
        if loaded
            && !matches!(node.value, SyntaxValue::OmittedRange { .. })
            && !(view.tree.output_budget_exhausted
                && matches!(
                    node.value,
                    SyntaxValue::Group | SyntaxValue::BytesRange { .. }
                ))
        {
            return false;
        }
        let reveal = restore.map_or(Reveal::Bit(pos), |f| Reveal::Restore(f.clone()));
        self.request_unit(region, if loaded { hit } else { region.branch }, reveal)
    }

    fn request_unit(&mut self, region: UnitRegion, node: NodeId, reveal: Reveal) -> bool {
        let Some(inspect) = self.playback.unit_inspector(&self.session, region.unit) else {
            return false;
        };
        self.select_syntax_node(node);
        let Some(view) = &self.inspect_view else {
            return false;
        };
        self.collapsed_paths
            .remove(&(view.target, view.tree.node_path(node)));
        self.selection.selected_byte_offset = match &reveal {
            Reveal::Open => None,
            Reveal::Bit(pos) => Some(pos.byte as usize),
            Reveal::Restore(field) => field.byte,
        };
        self.unit_failure = None;
        self.unit_request = Some(UnitRequest {
            owner: Arc::new(()),
            parent: Arc::downgrade(view),
            source: self.session.source_id,
            revision: self.session.revision,
            region,
            node,
            reveal,
            inspect,
        });
        true
    }

    /// Cancel requests hidden by folding an ancestor, switching panes or
    /// publishing a new snapshot, even if the row number did not change.
    pub fn reconcile_unit_request(&mut self) {
        if self.unit_request.as_ref().is_some_and(|r| !r.matches(self)) {
            self.cancel_unit_request();
        }
    }

    pub fn unit_job(&self) -> Option<UnitJob> {
        let r = self.unit_request.as_ref().filter(|r| r.matches(self))?;
        let offset = match &r.reveal {
            Reveal::Open => None,
            Reveal::Bit(pos) => Some(pos.byte as usize),
            Reveal::Restore(field) => field.context_byte,
        };
        Some(UnitJob {
            owner: Arc::downgrade(&r.owner),
            session: self.session.clone(),
            view: self.inspect_view.clone()?,
            region: r.region,
            focus: offset.map(|b| b - r.region.start as usize),
            inspect: r.inspect,
        })
    }

    /// Resolve the original bit or semantic path in the replacement arena.
    /// A previous node id may now refer to a completely different field.
    pub fn finish_unit(&mut self, result: UnitResult) -> bool {
        if !self
            .unit_request
            .as_ref()
            .is_some_and(|r| result.owner.ptr_eq(&Arc::downgrade(&r.owner)) && r.matches(self))
        {
            return false;
        }
        let r = self.unit_request.take().expect("matched request");
        match result.page {
            Ok(view) => {
                let attachment = matches!(r.reveal, Reveal::Open)
                    .then(|| {
                        view.tree.attachments.iter().find_map(|item| {
                            view.tree
                                .get(item.parent_node)
                                .filter(|n| n.parent == Some(r.region.branch))
                                .map(|n| n.id)
                        })
                    })
                    .flatten();
                let selection = r.reveal.resolve(&view);
                let byte = self.selection.selected_byte_offset;
                self.inspect_view = Some(Arc::new(view));
                self.select_syntax_node(selection.unwrap_or(r.region.branch));
                self.selection.selected_byte_offset = byte;
                self.ensure_field_visible();
                self.refresh_watches();
                if let Some(node) = attachment {
                    self.open_syntax_attachment(node, 0);
                }
            }
            Err(failure) => {
                let mut restore = None;
                // Even with missing prerequisites, a requested field or byte
                // may be present in the reader's original tree.
                if let Some(view) = &self.inspect_view
                    && let Some(id) = r.reveal.resolve(view)
                {
                    let byte = self.selection.selected_byte_offset;
                    self.select_syntax_node(id);
                    self.selection.selected_byte_offset = byte;
                } else if let Reveal::Restore(field) = r.reveal {
                    restore = Some(field);
                }
                self.unit_failure = Some(UnitFailure {
                    node: r.node,
                    message: failure.message(),
                    restore,
                });
            }
        }
        true
    }

    /// While a page is in flight, the selected row is only a temporary
    /// parent. History must retain what the user actually asked to reveal.
    pub(super) fn field_position(&self, view: &InspectView, id: NodeId) -> FieldPosition {
        let mut field = FieldPosition {
            target: view.target,
            path: view.tree.node_path(id),
            byte: self.selection.selected_byte_offset,
            context_byte: None,
            pending_bit: None,
            embedded_packet: self.mounted_tag(id).map(|(packet, _)| packet),
        };
        if let Some(r) = self.unit_request.as_ref().filter(|r| r.node == id) {
            match &r.reveal {
                Reveal::Restore(saved) => return saved.clone(),
                Reveal::Bit(pos) => {
                    field.context_byte = Some(pos.byte as usize);
                    field.pending_bit = Some(pos.bit);
                }
                Reveal::Open => {
                    field.context_byte = Some(view.tree.nodes[id.index()].span.start.byte as usize)
                }
            }
        } else if let Some(failure) = &self.unit_failure
            && failure.node == id
            && let Some(saved) = &failure.restore
            && !self.is_path_collapsed(view.target, &field.path)
        {
            return saved.clone();
        } else if (view.has_unit_pages() || self.unit_failure.is_some())
            && let Some(region) = self.containing_unit(view, id)
            && (view.unit_loaded(region.unit)
                || self
                    .unit_failure
                    .as_ref()
                    .is_some_and(|failure| failure.node == region.branch))
            && (id != region.branch || !self.is_path_collapsed(view.target, &field.path))
        {
            let branch = &view.tree.nodes[region.branch.index()];
            let span = view.tree.nodes[id.index()].span;
            field.context_byte =
                Some((span.start.byte as usize).min(branch.span.byte_range().end - 1));
        }
        field
    }
}
