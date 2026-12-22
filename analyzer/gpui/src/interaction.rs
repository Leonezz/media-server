//! Reusable interactions. The caller owns focus handles and persistent
//! preferences. These transitions cannot navigate, load media or mutate data.
use crate::design::layout::{Docking, Panel, Panels};
use analyzer_app::AnalysisView;

/// On a Mac, pinch is a distinct event. Even a modified trackpad scroll
/// moves the viewport, just like a drag of the scrollbar.
pub fn timeline_scroll_zoom(event: &gpui::ScrollEvent) -> bool {
    !cfg!(target_os = "macos") && (event.modifiers.control || event.modifiers.platform)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transient {
    pub drawer: Option<Panel>,
    pub focus_only: bool,
    pub filter_open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisiblePanels {
    pub records: bool,
    pub inspector: bool,
    pub drawer: Option<Panel>,
    pub timeline: bool,
    pub filter: bool,
}

impl VisiblePanels {
    pub fn open(self, pane: Panel) -> bool {
        self.drawer == Some(pane)
            || match pane {
                Panel::Records => self.records,
                Panel::Inspector => self.inspector,
            }
    }
}

impl Transient {
    pub fn visible(self, view: AnalysisView, prefs: Panels, docking: Docking) -> VisiblePanels {
        let dock = |pane| !self.focus_only && docking.docks(pane);
        VisiblePanels {
            records: dock(Panel::Records) && prefs.records,
            inspector: dock(Panel::Inspector) && Panels::has_inspector(view) && prefs.inspector,
            drawer: self.drawer.filter(|panel| {
                !docking.docks(*panel)
                    && !self.focus_only
                    && (*panel == Panel::Records || Panels::has_inspector(view))
            }),
            timeline: !self.focus_only && prefs.timeline,
            filter: !self.focus_only && self.filter_open,
        }
    }

    pub fn toggle_panel(
        &mut self,
        view: AnalysisView,
        prefs: &mut Panels,
        docking: Docking,
        pane: Panel,
    ) {
        if pane == Panel::Inspector && !Panels::has_inspector(view) {
            return;
        }
        let opening = !self.visible(view, *prefs, docking).open(pane);
        self.focus_only = false;
        self.drawer = (!docking.docks(pane) && opening).then_some(pane);
        if docking.docks(pane) {
            match pane {
                Panel::Records => prefs.records = opening,
                Panel::Inspector => prefs.inspector = opening,
            }
        }
    }

    pub fn toggle_focus(&mut self) {
        self.drawer = None;
        self.focus_only = !self.focus_only;
    }

    pub fn dismiss(&mut self) -> bool {
        self.drawer.take().is_some()
            || std::mem::take(&mut self.focus_only)
            || std::mem::take(&mut self.filter_open)
    }
}

/// A region is a visible F6 destination, not every control in its subtree.
pub fn cycle_region(current: Option<usize>, count: usize, forward: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let active = current.filter(|&i| i < count);
    Some(if forward {
        active.map_or(0, |i| (i + 1) % count)
    } else {
        active
            .unwrap_or_default()
            .checked_sub(1)
            .unwrap_or(count - 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_drawers_and_focus_never_destroy_the_docked_layout() {
        for view in AnalysisView::ALL {
            let saved = Panels::for_view(view);
            let mut prefs = saved;
            let mut state = Transient {
                filter_open: true,
                ..Default::default()
            };
            state.toggle_panel(view, &mut prefs, Docking::Drawers, Panel::Records);
            assert_eq!(
                state.visible(view, prefs, Docking::Drawers).drawer,
                Some(Panel::Records)
            );
            if saved.inspector {
                state.toggle_panel(view, &mut prefs, Docking::Drawers, Panel::Inspector);
                assert_eq!(
                    state.visible(view, prefs, Docking::Drawers).drawer,
                    Some(Panel::Inspector)
                );
            }
            assert!(state.dismiss());
            assert!(state.filter_open);
            state.toggle_focus();
            let focused = state.visible(view, prefs, Docking::Both);
            assert!(!focused.timeline && !focused.filter && !focused.inspector && !focused.records);
            assert!(state.dismiss());
            let restored = state.visible(view, prefs, Docking::Both);
            assert!(restored.timeline && restored.filter);
            assert_eq!(restored.inspector, saved.inspector);
            assert_eq!(saved, prefs);
            assert!(state.dismiss());
            assert!(!state.dismiss());
        }
    }

    #[test]
    fn a_medium_window_keeps_evidence_docked_under_the_temporary_record_drawer() {
        let view = AnalysisView::Video;
        let mut prefs = Panels::for_view(view);
        let mut state = Transient::default();
        let mode = Docking::InspectorOnly;
        state.toggle_panel(view, &mut prefs, mode, Panel::Records);
        let visible = state.visible(view, prefs, mode);
        assert_eq!(visible.drawer, Some(Panel::Records));
        assert!(!visible.records && visible.inspector);
        assert!(state.dismiss());
        assert!(state.visible(view, prefs, mode).inspector);
        state.toggle_panel(view, &mut prefs, mode, Panel::Inspector);
        assert!(!state.visible(view, prefs, Docking::Both).inspector);
        assert!(!prefs.records);
    }

    #[test]
    fn keyboard_wraps_in_both_directions_and_survives_removing_a_region() {
        assert_eq!(cycle_region(None, 0, true), None);
        assert_eq!(cycle_region(None, 3, true), Some(0));
        assert_eq!(cycle_region(None, 3, false), Some(2));
        assert_eq!(cycle_region(Some(1), 2, true), Some(0));
        assert_eq!(cycle_region(Some(0), 4, false), Some(3));
        assert_eq!(cycle_region(Some(6), 2, true), Some(0));
    }
}
