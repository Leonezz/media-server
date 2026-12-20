//! Explicit, cancellable replay for the detailed bitstream inspector.
//! A job belongs to one source revision, selection and enclosing view.

use std::sync::{Arc, Weak};

use analyzer_app::{SessionId, SessionState};
use analyzer_core::{InspectView, SourceId, SubUnitId};
use gpui::Context;

use super::EngineStore;

pub(super) struct Pending {
    tab: SessionId,
    source: SourceId,
    revision: u64,
    unit: SubUnitId,
    parent: Weak<InspectView>,
    // Dropping the only strong token interrupts the worker. A late result
    // cannot acquire a replacement request's identity, even at the same unit.
    owner: Arc<()>,
}

impl Pending {
    fn new(tab: &SessionState, unit: SubUnitId) -> Option<Self> {
        Some(Self {
            tab: tab.id,
            source: tab.session.source_id,
            revision: tab.session.revision,
            unit,
            parent: Arc::downgrade(tab.inspect_view.as_ref()?),
            owner: Arc::new(()),
        })
    }

    fn matches(&self, tab: &SessionState) -> bool {
        tab.id == self.tab
            && tab.session.source_id == self.source
            && tab.session.revision == self.revision
            && tab
                .inspect_view
                .as_ref()
                .is_some_and(|view| self.parent.ptr_eq(&Arc::downgrade(view)))
            && tab.syntax_unit() == Some(self.unit)
    }
}

impl EngineStore {
    pub(crate) fn inspecting_unit(&self) -> bool {
        self.unit_syntax.is_some()
    }

    pub(super) fn reconcile_unit_syntax(&mut self) {
        if let Some(job) = &self.unit_syntax
            && self
                .engine
                .try_active_tab()
                .is_none_or(|tab| !job.matches(tab))
        {
            self.unit_syntax = None;
        }
    }

    pub(crate) fn toggle_unit_syntax(&mut self, cx: &mut Context<Self>) {
        if self.unit_syntax.take().is_some() {
            cx.notify();
            return;
        }
        if self.active_tab().detailed_unit().is_some() {
            self.engine.active_tab_mut().leave_unit_syntax();
            cx.notify();
            return;
        }
        let tab = self.active_tab();
        let Some(unit) = tab.syntax_unit() else {
            return;
        };
        let Some(inspect) = crate::playback().unit_inspector(&tab.session, unit) else {
            return;
        };
        let Some(pending) = Pending::new(tab, unit) else {
            return;
        };
        let token = Arc::downgrade(&pending.owner);
        let session = tab.session.clone();
        self.unit_syntax = Some(pending);
        cx.spawn(async move |this, cx| {
            let stop = token.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let selected = session.sub_unit(unit)?;
                    Some(inspect(&session, selected, &mut || {
                        stop.strong_count() == 0
                    }))
                })
                .await;
            // Closing the workbench drops the token along with the store.
            if token.strong_count() == 0 {
                return;
            }
            let update = this.update(cx, |store, cx| {
                let Some(pending) = store.unit_syntax.take() else {
                    return;
                };
                if store
                    .engine
                    .try_active_tab()
                    .is_some_and(|tab| pending.matches(tab))
                {
                    let tab = store.engine.active_tab_mut();
                    match result {
                        Some(Ok(view)) => {
                            tab.show_unit_syntax(unit, view);
                        }
                        Some(Err(error)) => tab.inspect_error = Some(error.to_string()),
                        None => {
                            tab.inspect_error =
                                Some(rust_i18n::t!("bitstream_unit_missing").into_owned())
                        }
                    }
                }
                cx.notify();
            });
            if update.is_err() {
                tracing::debug!(
                    operation = "picture.inspect",
                    "inspector closed before delivery"
                );
            }
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{AppCommand, PreparedSession};
    use analyzer_core::{EntityAnchor, FrameId};
    use analyzer_inputs::Inputs;

    fn fixture() -> EngineStore {
        open(include_bytes!("../../../../decode/tests/vp9-refs.ivf"))
    }

    fn open(bytes: &'static [u8]) -> EngineStore {
        let session = Inputs::from_bytes("refs.ivf", bytes.into(), None).unwrap();
        EngineStore::new(vec![("test".into(), None, PreparedSession::new(session))])
    }

    #[test]
    fn sequence_configuration_is_not_mistaken_for_the_only_coded_unit() {
        let mut store = open(include_bytes!("../../../../decode/tests/av1.ivf"));
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(0))));
        let tab = store.active_tab();
        let graph = tab.session.presentation();
        let frame_unit = graph.action(graph.displays()[0].trigger).unwrap().units[0];
        assert_ne!(tab.session.frames[0].sub_units[0], frame_unit);
        assert_eq!(tab.syntax_unit(), Some(frame_unit));
        let config = tab.session.frames[0].sub_units[1];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(config)));
        let tab = store.active_tab();
        assert!(
            crate::playback()
                .unit_inspector(&tab.session, config)
                .is_none()
        );
    }

    #[test]
    fn a_byte_selects_one_member_of_an_ambiguous_superframe() {
        let mut store = fixture();
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(1))));
        let tab = store.engine.active_tab_mut();
        let analyzer_core::ByteBacking::StreamSlice { layer_range, .. } =
            &tab.inspect_view.as_ref().unwrap().backing
        else {
            panic!("expected a bounded sample")
        };
        let base = layer_range.start;
        let units = tab.session.frames[1].sub_units.clone();
        // The default codec layer highlights the first coded member.
        // The enclosing IVF length field has no unique picture.
        assert_eq!(tab.syntax_unit(), Some(units[0]));
        tab.select_byte_offset(0).unwrap();
        assert_eq!(tab.syntax_unit(), None);
        for &id in &units {
            let offset = tab.session.sub_unit(id).unwrap().byte_range.start - base;
            tab.select_byte_offset(offset).unwrap();
            let indexed = tab.session.presentation().action_for_unit(id).is_some();
            assert_eq!(tab.syntax_unit(), indexed.then_some(id));
        }

        // The same byte click must supersede an earlier explicit anchor.
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(units[0])));
        let tab = store.engine.active_tab_mut();
        let second = tab.session.sub_unit(units[1]).unwrap().byte_range.clone();
        tab.select_byte_offset(second.start - base).unwrap();
        assert_eq!(tab.syntax_unit(), Some(units[1]));
        tab.select_byte_offset(0).unwrap();
        assert_eq!(tab.syntax_unit(), None);
    }

    #[test]
    fn trace_and_restore_keep_separate_coordinate_spaces() {
        let mut store = fixture();
        let first = store.active_tab().session.frames[1].sub_units[0];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(first)));
        let tab = store.engine.active_tab_mut();
        assert_eq!(tab.syntax_unit(), Some(first));
        let parent = tab.inspect_view.clone().unwrap();
        let selected = tab.selection.selected_node_id;
        let unit = tab.session.sub_unit(first).unwrap();
        let inspect = crate::playback()
            .unit_inspector(&tab.session, first)
            .unwrap();
        let view = inspect(&tab.session, unit, &mut || false).unwrap();
        let range = unit.byte_range.clone();
        assert!(tab.show_unit_syntax(first, view));
        assert_eq!(tab.detailed_unit(), Some(first));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.raw_bytes.len(), range.len());
        let Some(wire_codec::BitHit::Node(node)) = view
            .tree
            .find_by_path("header_size_in_bytes")
            .map(|node| view.tree.node_at_bit(node.span.start))
        else {
            panic!("no header size")
        };
        assert!(tab.visible_syntax_nodes().contains(&node));
        assert_eq!(tab.selection.selected_byte_offset, None);
        tab.leave_unit_syntax();
        assert!(Arc::ptr_eq(&parent, tab.inspect_view.as_ref().unwrap()));
        assert_eq!(tab.selection.selected_node_id, selected);
        assert_eq!(tab.detailed_unit(), None);
    }

    #[test]
    fn a_return_to_the_same_unit_does_not_accept_an_old_job() {
        let mut store = fixture();
        let first = store.active_tab().session.frames[1].sub_units[0];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(first)));
        let job = Pending::new(store.active_tab(), first).unwrap();
        let token = Arc::downgrade(&job.owner);
        assert!(job.matches(store.active_tab()));
        store.unit_syntax = Some(job);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(2))));
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(first)));
        store.reconcile_unit_syntax();
        assert_eq!(store.active_tab().syntax_unit(), Some(first));
        assert_eq!(token.strong_count(), 0);
    }
}
