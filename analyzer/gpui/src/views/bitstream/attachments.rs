//! Attachments have a separate tree and byte domain. Node IDs restart at
//! zero, so a control from a previous view must not act on its replacement.
use super::*;
use rust_i18n::t;

#[derive(Clone)]
pub(super) struct TreeOwner {
    session: analyzer_app::SessionId,
    view: Weak<InspectView>,
}

impl TreeOwner {
    pub(super) fn new(tab: &SessionState) -> Self {
        Self {
            session: tab.id,
            view: tab
                .inspect_view
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default(),
        }
    }

    fn matches(&self, tab: &SessionState) -> bool {
        tab.id == self.session
            && tab
                .inspect_view
                .as_ref()
                .is_some_and(|view| self.view.ptr_eq(&Arc::downgrade(view)))
    }

    pub(super) fn current(&self, services: &AppServices, cx: &App) -> bool {
        services
            .engine
            .read(cx)
            .engine
            .try_active_tab()
            .is_some_and(|tab| self.matches(tab))
    }
}

fn choices(tab: &SessionState) -> Vec<(String, AppCommand)> {
    let (Some(view), Some(node)) = (&tab.inspect_view, tab.selection.selected_node_id) else {
        return Vec::new();
    };
    // The ordinal is local to the selected field, even when another field
    // earlier in the tree also has an attachment.
    view.tree
        .attachments_for(node)
        .enumerate()
        .map(|(index, child)| {
            let label = t!(
                "bitstream_attachment_open",
                name = child.label,
                size = child.bytes.len()
            )
            .into_owned();
            (label, AppCommand::OpenSyntaxAttachment { node, index })
        })
        .collect()
}

pub(super) fn controls(services: &AppServices, tab: &SessionState) -> Option<gpui::Div> {
    let view = tab.inspect_view.as_ref()?;
    let depth = tab.attachment_depth();
    let choices = choices(tab);
    if depth == 0 && choices.is_empty() {
        return None;
    }
    let owner = TreeOwner::new(tab);
    let mut row = div().flex_none().flex().items_center().gap_1();
    if depth > 0 {
        let svc = services.clone();
        let parent = owner.clone();
        let label = if depth == 1 {
            t!("bitstream_attachment_original")
        } else {
            t!("bitstream_attachment_parent")
        };
        row = row
            .child(
                action("attachment-back")
                    .outline()
                    .icon(IconName::ArrowLeft)
                    .accessibility_label(label.clone())
                    .label(label)
                    .on_click(move |_, w, cx| {
                        if parent.current(&svc, cx) {
                            svc.dispatch(AppCommand::LeaveSyntaxAttachment, Some(w), cx);
                        }
                    }),
            )
            .child(
                crate::components::readout("attachment-name", view.label.clone())
                    .text_color(colors::field())
                    .child(view.label.clone()),
            );
    }
    for (index, (label, command)) in choices.into_iter().enumerate() {
        let svc = services.clone();
        let current = owner.clone();
        row = row.child(
            tool(("attachment-open", index))
                .icon(IconName::FileCode)
                .accessibility_label(label.clone())
                .label(label)
                .on_click(move |_, w, cx| {
                    if current.current(&svc, cx) {
                        svc.dispatch(command.clone(), Some(w), cx);
                    }
                }),
        );
    }
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{AnalysisView, PreparedSession, SessionId};
    use analyzer_inputs::{Inputs, demo};

    use crate::stores::EngineStore;

    fn fixture() -> (EngineStore, NodeId, usize) {
        let original = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let mut store =
            EngineStore::new(vec![("demo".into(), None, PreparedSession::new(original))]);
        store
            .engine
            .reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        let tab = store.engine.active_tab_mut();
        let byte = tab.inspect_view.as_ref().unwrap().raw_bytes.len() / 2;
        let leaf = tab.select_byte_offset(byte).unwrap();
        let outer = Arc::make_mut(tab.inspect_view.as_mut().unwrap());
        let root = outer.tree.root().unwrap().id;
        assert_ne!(root, leaf);

        // Attach an existing traced binary sample. Its root and some of its
        // field IDs coincide with the outer tree but its bytes are independent.
        let inner = Inputs::from_bytes("sample.aac", demo::DEMO_AAC_ADTS.into(), None).unwrap();
        let (child, _) = SessionState::new(SessionId(2), "inner".into(), None, false, inner);
        let child = child.inspect_view.unwrap();
        assert_ne!(child.raw_bytes, outer.raw_bytes);
        let bytes = child.raw_bytes.clone();
        let mut nested = child.tree.clone();
        let parent = nested.root().unwrap().id;
        nested.attach_decoded(parent, "nested", bytes.clone(), child.tree.clone());
        outer
            .tree
            .attach_decoded(root, "unrelated", bytes.clone(), child.tree.clone());
        outer
            .tree
            .attach_decoded(leaf, "first", bytes.clone(), nested);
        outer
            .tree
            .attach_decoded(leaf, "second", bytes, child.tree.clone());
        (store, leaf, byte)
    }

    #[test]
    fn leaf_disclosure_uses_local_bytes_and_back_restores_the_exact_original_selection() {
        let (mut store, leaf, byte) = fixture();
        let original = TreeOwner::new(store.active_tab());
        let row = store
            .active_tab()
            .syntax_rows()
            .into_iter()
            .find(|r| r.id == leaf)
            .unwrap();
        assert!(row.deferred && !row.has_children);
        store
            .engine
            .reduce(AppCommand::MoveWithinTree { expand: true });
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        assert!(!original.matches(tab));
        assert_eq!(tab.attachment_depth(), 1);
        assert_eq!(view.label, "first");
        assert_eq!(tab.inspector_data_mode, InspectorDataMode::ForceHex);
        let projection = tab.byte_projection(view);
        assert_eq!(projection.domain, ByteDomain::Local);
        assert_eq!(projection.alternative, None);
        assert_eq!(
            projection
                .source
                .slice_bytes(0..projection.source.len())
                .unwrap(),
            view.raw_bytes
        );
        assert!(projection.source.relative_file_position(0).is_none());
        let mut reveal = InspectorReveal::default();
        assert_eq!(reveal.update(tab, Some(0), None), Some(0));
        let active = TreeOwner::new(tab);
        // A branch keeps its ordinary children as well as its attachment.
        let root = tab.syntax_rows()[0];
        assert!(root.has_children && !root.deferred);
        let nested = choices(tab).pop().unwrap().1;
        store.engine.reduce(nested);
        assert_eq!(store.active_tab().attachment_depth(), 2);
        assert!(!active.matches(store.active_tab()));
        store.engine.reduce(AppCommand::LeaveSyntaxAttachment);
        assert!(active.matches(store.active_tab()));
        store.engine.reduce(AppCommand::LeaveSyntaxAttachment);
        let tab = store.active_tab();
        assert!(original.matches(tab));
        assert!(!active.matches(tab));
        assert_eq!(tab.selection.selected_node_id, Some(leaf));
        assert_eq!(tab.selection.selected_byte_offset, Some(byte));
        assert_eq!(reveal.update(tab, None, None), Some(byte));
    }

    #[test]
    fn selected_field_lists_only_its_own_attachments_in_wire_order() {
        let (mut store, leaf, _) = fixture();
        let options = choices(store.active_tab());
        assert_eq!(options.len(), 2);
        assert!(options[0].0.contains("first"));
        assert!(options[1].0.contains("second"));
        store.engine.reduce(options[1].1.clone());
        assert_eq!(
            store.active_tab().inspect_view.as_ref().unwrap().label,
            "second"
        );
        assert!(choices(store.active_tab()).is_empty());
        store.engine.reduce(AppCommand::LeaveSyntaxAttachment);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(leaf));
        assert_eq!(
            store.active_tab().inspect_view.as_ref().unwrap().label,
            "first"
        );
    }
}
