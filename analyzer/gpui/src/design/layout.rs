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

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

/// Inner width of the measured inspector, in the same text-scaled logical
/// pixels as the workspace. A docked pane and a drawer use the same rules.
#[derive(Clone, Copy, Debug)]
pub struct InspectorLayout {
    pub content: f32,
}

impl InspectorLayout {
    pub fn new(panel: f32) -> Self {
        let inset = f32::from(super::metrics().padding) * 2. / super::current().text_size.factor();
        Self {
            content: (panel - inset).max(0.),
        }
    }

    /// Space for a chart inside a grid cell, in physical layout units.
    pub fn column_width(self, columns: u16, gap: f32) -> f32 {
        let width = self.content * super::current().text_size.factor();
        let count = f32::from(columns.max(1));
        ((width + gap) / count - gap).max(0.)
    }

    /// Prefer balanced rows over leaving a single item on the last line.
    pub fn columns(self, min_width: f32, count: usize) -> u16 {
        let fit = ((self.content / min_width) as usize).clamp(1, count.max(1));
        count.div_ceil(count.div_ceil(fit).max(1)).max(1) as u16
    }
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
    inspector: PaneWidth,
    timing: PaneWidth,
    pub center_min: Pixels,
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
        let scale = text.factor();
        let center_min = px(372. * scale).ceil();
        let docking = if width < px(620. * scale) {
            Docking::Drawers
        } else if width < px(845. * scale) {
            Docking::InspectorOnly
        } else {
            Docking::Both
        };
        // Keep compact starting widths, but allow a drag into all of the
        // space the work surface and the opposite sidebar do not need.
        let pane = |panel: Panel, min: f32, initial_cap: f32, fraction: f32| {
            let min = px(min * scale).ceil();
            let max = if docking.docks(panel) {
                width - center_min
            } else {
                width - px(44.)
            }
            .floor()
            .max(min);
            let initial = (width * fraction)
                .round()
                .min(px(initial_cap * scale))
                .clamp(min, max);
            PaneWidth { min, initial, max }
        };
        Self {
            records: pane(Panel::Records, 190., 304., 0.21),
            inspector: pane(Panel::Inspector, 211., 310., 0.23),
            timing: pane(Panel::Inspector, 211., 480., 0.30),
            center_min,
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

    /// Zero means the side has never been opened. Only visible, docked
    /// sidebars share a budget, so hiding one frees all its space.
    pub fn sidebars(
        self,
        view: AnalysisView,
        widths: [Pixels; 2],
        both: bool,
    ) -> (PaneWidth, PaneWidth) {
        let mut left = self.records;
        let mut right = if view == AnalysisView::Timing {
            self.timing
        } else {
            self.inspector
        };
        for (pane, width) in [(&mut left, widths[0]), (&mut right, widths[1])] {
            if width > px(0.) {
                pane.initial = width.max(pane.min);
            }
        }
        if both && self.docking == Docking::Both {
            let budget = left.max;
            let l = left.initial;
            let r = right.initial;
            if l + r > budget {
                // A narrower window or larger type can invalidate both fixed
                // widths. Fit only their excess over the two required minima.
                let spare = budget - left.min - right.min;
                let share = (l - left.min) / (l - left.min + r - right.min);
                left.max = left.min + (spare * share).round();
                right.max = budget - left.max;
            } else {
                left.max = budget - r;
                right.max = budget - l;
            }
        }
        left.initial = left.initial.min(left.max);
        right.initial = right.initial.min(right.max);
        (left, right)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_uses_its_own_width_and_balances_the_last_row() {
        let columns = |width, count| InspectorLayout::new(width).columns(124., count);
        assert_eq!(columns(0., 0), 1);
        assert_eq!(columns(211., 6), 1);
        assert_eq!(columns(310., 6), 2);
        assert_eq!(columns(480., 4), 2);
        assert_eq!(columns(710., 8), 4);
        assert_eq!(columns(1100., 3), 3);
        for width in [211., 310., 480., 710., 1100.] {
            let layout = InspectorLayout::new(width);
            for items in 1..=32 {
                let columns = layout.columns(124., items) as usize;
                assert!((1..=items).contains(&columns));
                assert!(columns == 1 || columns as f32 * 124. <= layout.content);
                assert_eq!(
                    items.div_ceil(columns),
                    items.div_ceil((layout.content / 124.).floor() as usize)
                );
            }
        }
    }

    #[test]
    fn records_are_opt_in_and_evidence_belongs_beside_its_view() {
        let pages = AnalysisView::ALL.map(Panels::for_view);
        assert!(pages.iter().all(|p| !p.records && p.timeline));
        assert_eq!(pages.map(|p| p.inspector), [false, true, false, true, true]);
    }

    #[test]
    fn large_desktop_can_show_full_packet_names_and_deep_fields_together() {
        let layout = Workspace::new(px(3360.), TextSize::Standard);
        let (records, tree) = layout.sidebars(AnalysisView::Timing, [px(0.); 2], true);
        assert_eq!(records.initial, px(304.));
        assert_eq!(tree.initial, px(480.));
        assert!(records.max >= px(800.));
        let widths = [px(800.), tree.initial];
        let (_, tree) = layout.sidebars(AnalysisView::Timing, widths, true);
        assert!(tree.max >= px(1400.));
        let widths = [px(800.), px(1400.)];
        let (records, tree) = layout.sidebars(AnalysisView::Timing, widths, true);
        assert_eq!([records.initial, tree.initial], widths);
        assert_eq!(records.max, px(1588.));
        assert_eq!(tree.max, px(2188.));
    }

    #[test]
    fn hiding_either_sidebar_gives_its_space_to_the_other() {
        let layout = Workspace::new(px(1440.), TextSize::Standard);
        let sizes = [px(248.), px(362.)];
        let (left, right) = layout.sidebars(AnalysisView::Timing, sizes, false);
        assert_eq!(left.max, px(1068.));
        assert_eq!(right.max, px(1068.));
        let (left, right) = layout.sidebars(AnalysisView::Timing, sizes, true);
        assert_eq!([left.initial, right.initial], sizes);
        assert_eq!(left.max, px(706.));
        assert_eq!(right.max, px(820.));
    }

    #[test]
    fn first_reveal_uses_the_default_and_restores_the_opposite_side() {
        let layout = Workspace::new(px(1440.), TextSize::Standard);
        let (left, right) = layout.sidebars(AnalysisView::Timing, [px(0.), px(432.)], true);
        assert_eq!(left.initial, px(302.));
        assert_eq!(right.initial, px(432.));
        let (left, right) = layout.sidebars(AnalysisView::Timing, [px(415.), px(0.)], true);
        assert_eq!(left.initial, px(415.));
        assert_eq!(right.initial, px(432.));
    }

    #[test]
    fn shrinking_the_window_fits_both_preferred_widths_and_keeps_the_center() {
        for text in [TextSize::Standard, TextSize::Large, TextSize::ExtraLarge] {
            for width in [845., 930., 1057., 1120., 1270., 1440., 2048., 3360.] {
                let layout = Workspace::new(px(width), text);
                if layout.docking != Docking::Both {
                    continue;
                }
                for view in [
                    AnalysisView::Timing,
                    AnalysisView::Video,
                    AnalysisView::Audio,
                ] {
                    for (l, r) in [
                        (0., 0.),
                        (0., 1850.),
                        (1750., 0.),
                        (190., 211.),
                        (640., 1240.),
                        (2750., 1320.),
                    ] {
                        let (left, right) = layout.sidebars(view, [px(l), px(r)], true);
                        for pane in [left, right] {
                            assert!(pane.min <= pane.initial && pane.initial <= pane.max);
                        }
                        let available = px(width) - layout.center_min;
                        assert!(left.max + right.initial <= available);
                        assert!(right.max + left.initial <= available);
                    }
                }
            }
        }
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
                if layout.docking.docks(Panel::Inspector) {
                    assert!(px(width) - layout.inspector.max >= layout.center_min);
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
