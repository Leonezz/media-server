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
    focus: Option<usize>,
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
            focus: match tab.detailed_unit() {
                Some(_) => Some(tab.unit_focus_byte()?),
                None => None,
            },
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
            && tab.unit_focus_byte() == self.focus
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
        self.request_unit_syntax(cx);
    }

    pub(crate) fn focus_unit_syntax(&mut self, cx: &mut Context<Self>) {
        if self.unit_syntax.is_none() && self.active_tab().unit_focus_byte().is_some() {
            self.request_unit_syntax(cx);
        }
    }

    fn request_unit_syntax(&mut self, cx: &mut Context<Self>) {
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
        let focus = pending.focus;
        let session = tab.session.clone();
        self.unit_syntax = Some(pending);
        cx.spawn(async move |this, cx| {
            let stop = token.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let selected = session.sub_unit(unit)?;
                    Some(inspect(&session, selected, focus, &mut || {
                        stop.strong_count() == 0
                    }))
                })
                .await;
            // Closing the workbench drops the token along with the store.
            if token.strong_count() == 0 {
                return;
            }
            let update = this.update(cx, |store, cx| {
                if !store
                    .unit_syntax
                    .as_ref()
                    .is_some_and(|active| token.ptr_eq(&Arc::downgrade(&active.owner)))
                {
                    return;
                }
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
                            if !tab.show_unit_syntax(unit, view, focus) {
                                tab.inspect_error =
                                    Some(rust_i18n::t!("bitstream_unit_missing").into_owned());
                            }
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
        let mut store = open(include_bytes!("../../../../decode/tests/vp8.ivf"));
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
        let view = inspect(&tab.session, unit, None, &mut || false).unwrap();
        let range = unit.byte_range.clone();
        let foreign = open(include_bytes!("../../../../decode/tests/vp8.ivf"));
        let other = &foreign.active_tab().session;
        let wrong = inspect(other, other.sub_unit(first).unwrap(), None, &mut || false).unwrap();
        assert!(!tab.show_unit_syntax(first, wrong, None));
        let mut newer = tab.session.as_ref().clone();
        newer.revision += 1;
        assert!(!view.belongs_to(&newer));
        assert!(tab.show_unit_syntax(first, view, None));
        assert_eq!(tab.detailed_unit(), Some(first));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.raw_bytes.len(), range.len());
        let Some(wire_codec::BitHit::Node(node)) = view
            .tree
            .find_by_path("frame_tag.first_partition_size")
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
    fn a_late_byte_replays_only_its_unit_and_preserves_the_original_parent() {
        let mut store = open(include_bytes!("../../../../decode/tests/vp8-segments.ivf"));
        let id = store.active_tab().session.frames[0].sub_units[0];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(id)));
        let tab = store.engine.active_tab_mut();
        let parent = tab.inspect_view.clone().unwrap();
        let original = tab.selection.selected_node_id;
        let inspect = crate::playback().unit_inspector(&tab.session, id).unwrap();
        let unit = tab.session.sub_unit(id).unwrap();
        let size = unit.byte_range.len();
        assert!(inspect(&tab.session, unit, Some(size), &mut || false).is_err());
        let first = inspect(&tab.session, unit, None, &mut || false).unwrap();
        assert!(first.tree.output_budget_exhausted);
        assert!(tab.show_unit_syntax(id, first, None));
        let byte = size - 16;
        let old = tab.select_byte_offset(byte).unwrap();
        assert_ne!(
            tab.inspect_view
                .as_ref()
                .unwrap()
                .tree
                .get(old)
                .unwrap()
                .coding,
            wire_codec::BitCoding::Arithmetic
        );
        let request = Pending::new(tab, id).unwrap();
        assert_eq!(request.focus, Some(byte));
        let read = |tab: &SessionState, offset| {
            inspect(
                &tab.session,
                tab.session.sub_unit(id).unwrap(),
                Some(offset),
                &mut || false,
            )
            .unwrap()
        };
        let old_result = read(tab, byte);
        tab.select_byte_offset(byte + 1).unwrap();
        assert!(!request.matches(tab));
        assert!(!tab.show_unit_syntax(id, old_result, Some(byte)));
        let selected = byte + 1;
        let result = read(tab, selected);
        assert!(result.tree.has_omitted_ranges());
        assert!(tab.show_unit_syntax(id, result, Some(selected)));
        assert_eq!(tab.selection.selected_byte_offset, Some(selected));
        assert_eq!(tab.unit_focus_byte(), None);
        let tree = &tab.inspect_view.as_ref().unwrap().tree;
        let n = tree.get(tab.selection.selected_node_id.unwrap()).unwrap();
        assert_eq!(n.coding, wire_codec::BitCoding::Arithmetic);
        assert!(n.span.contains_bit(wire_codec::BitPos::from_byte(selected)));
        assert!(tab.visible_syntax_nodes().contains(&n.id));
        tab.select_byte_offset(0).unwrap();
        assert_eq!(tab.unit_focus_byte(), Some(0));
        assert!(tab.show_unit_syntax(id, read(tab, 0), Some(0)));
        tab.leave_unit_syntax();
        assert!(Arc::ptr_eq(tab.inspect_view.as_ref().unwrap(), &parent));
        assert_eq!(tab.selection.selected_node_id, original);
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
