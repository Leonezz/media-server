//! The shell's geometry is a function of the available space. This module
//! doesn't resize GPUI elements, mutate saved pane widths or select records.
use analyzer_app::AnalysisView;
use gpui::{Pixels, px};

use super::TextSize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Records,
    Inspector,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Panels {
    pub records: bool,
    pub inspector: bool,
    pub timeline: bool,
}

impl Panels {
    pub fn for_view(view: AnalysisView) -> Self {
        Self {
            records: false,
            inspector: Self::has_inspector(view),
            timeline: true,
        }
    }

    pub fn has_inspector(view: AnalysisView) -> bool {
        matches!(
            view,
            AnalysisView::Timing | AnalysisView::Video | AnalysisView::Audio
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PaneWidth {
    pub min: Pixels,
    pub initial: Pixels,
    pub max: Pixels,
}

/// Which regions can stay beside the work surface at this text size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Docking {
    Both,
    InspectorOnly,
    Drawers,
}

impl Docking {
    pub fn docks(self, pane: Panel) -> bool {
        self == Self::Both || (self == Self::InspectorOnly && pane == Panel::Inspector)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Workspace {
    pub records: PaneWidth,
    pub inspector: PaneWidth,
    pub docking: Docking,
    pub compact: bool,
    pub narrow: bool,
    /// The tabs fit beside nine icon buttons after the captions have folded.
    pub split_navigation: bool,
    pub search: Pixels,
}

impl Workspace {
    pub const TREE_FRACTION: f32 = 0.47;

    pub fn new(width: Pixels, text: TextSize) -> Self {
        // Budget both sidebars together. Even dragging both to their limit
        // must leave enough room to operate the main view.
        let scale = text.factor();
        let docking = if width < px(620. * scale) {
            Docking::Drawers
        } else if width < px(845. * scale) {
            Docking::InspectorOnly
        } else {
            Docking::Both
        };
        let pane = |panel: Panel, min: f32, cap: f32, fraction: f32, share: f32| {
            let min = px(min * scale).ceil();
            let limit = if !docking.docks(panel) {
                width - px(44.)
            } else {
                (width - px(372. * scale)) * share
            };
            let max = limit.clamp(min, px(cap * scale)).floor();
            let initial = (width * fraction).round().clamp(min, max);
            PaneWidth { min, initial, max }
        };
        Self {
            records: pane(Panel::Records, 190., 304., 0.21, 0.49),
            inspector: pane(
                Panel::Inspector,
                211.,
                310.,
                0.23,
                if docking == Docking::InspectorOnly {
                    1.
                } else {
                    0.51
                },
            ),
            docking,
            compact: width < px(1080. * scale),
            narrow: width < px(690. * scale),
            split_navigation: width < px(580. * scale),
            search: (width * 0.23).clamp(px(157. * scale), px(252. * scale)),
        }
    }

    pub fn current(width: Pixels) -> Self {
        Self::new(width, super::current().text_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_opt_in_and_evidence_belongs_beside_its_view() {
        let pages = AnalysisView::ALL.map(Panels::for_view);
        assert!(pages.iter().all(|p| !p.records && p.timeline));
        assert_eq!(pages.map(|p| p.inspector), [false, true, false, true, true]);
    }

    #[test]
    fn a_short_window_keeps_the_compact_toolbar_on_one_line_when_it_fits() {
        let view = Workspace::new(px(761.), TextSize::ExtraLarge);
        assert!(view.narrow && !view.split_navigation);
        assert!(Workspace::new(px(712.), TextSize::ExtraLarge).split_navigation);
        assert!(Workspace::new(px(579.), TextSize::Standard).split_navigation);
    }

    #[test]
    fn narrow_layout_does_not_spend_the_surface_budget_twice() {
        for text in [TextSize::Standard, TextSize::Large, TextSize::ExtraLarge] {
            for width in [
                320., 584., 619., 620., 700., 775., 844., 845., 980., 1120., 1270., 1440., 2048.,
            ] {
                let layout = Workspace::new(px(width), text);
                for pane in [layout.records, layout.inspector] {
                    assert!(pane.min <= pane.initial && pane.initial <= pane.max);
                }
                let mut remaining = px(width);
                if layout.docking.docks(Panel::Records) {
                    remaining -= layout.records.max;
                }
                if layout.docking.docks(Panel::Inspector) {
                    remaining -= layout.inspector.max;
                    assert!(remaining >= px(372. * text.factor() - 0.01));
                }
            }
        }
        let policy = |w| Workspace::new(px(w), TextSize::Standard).docking;
        assert_eq!(policy(619.), Docking::Drawers);
        assert_eq!(policy(620.), Docking::InspectorOnly);
        assert_eq!(policy(844.), Docking::InspectorOnly);
        assert_eq!(policy(845.), Docking::Both);
        let desktop = Workspace::new(px(1230.), TextSize::Standard);
        assert_eq!(desktop.docking, Docking::Both);
        assert_eq!(desktop.records.initial, px(258.));
        assert_eq!(desktop.inspector.initial, px(283.));
        assert_eq!(desktop.search, px(252.));
    }
}
