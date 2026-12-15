//! Presentation-only state for the five views. Session selection and Back /
//! Forward stay in analyzer-app. Layout and focus never change the semantic selection.
use analyzer_app::{AnalysisView, AppCommand};
use analyzer_core::EntityAnchor;
use gpui::{
    App, AppContext as _, Context, Div, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    StatefulInteractiveElement as _, Styled as _, Window, assets::IconName, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    resizable::{ResizableState, h_resizable, resizable_panel},
    separator::Separator,
    tab::{Tab, TabBar},
    tooltip::Tooltip,
};

use super::AnalyzerWorkbench;
use crate::{design::colors, views::overview, widgets::guide::GuideStrip};

struct ViewLayout {
    side: bool,
    axis: bool,
    split: Entity<ResizableState>,
    inspector: bool,
    inspector_split: Entity<ResizableState>,
}

impl ViewLayout {
    fn new(view: AnalysisView, cx: &mut App) -> Self {
        Self {
            side: matches!(view, AnalysisView::Timing | AnalysisView::Bitstream),
            axis: true,
            split: cx.new(|_| ResizableState::default()),
            inspector: matches!(view, AnalysisView::Video | AnalysisView::Audio),
            inspector_split: cx.new(|_| ResizableState::default()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drawer {
    Records,
    Inspector,
}

/// The window retains only visibility and split geometry while no file is
/// open. No focus, file subscription, renderer or cached row is kept here.
pub(in crate::layout) struct LayoutPreferences {
    views: [ViewLayout; 5],
    pub(super) bitstream: [Entity<ResizableState>; 2],
}

impl LayoutPreferences {
    pub(in crate::layout) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            views: AnalysisView::ALL.map(|view| ViewLayout::new(view, cx)),
            bitstream: std::array::from_fn(|_| cx.new(|_| ResizableState::default())),
        }
    }
}

pub(super) struct ViewShell {
    layout: Entity<LayoutPreferences>,
    nav: FocusHandle,
    overview: FocusHandle,
    axis: FocusHandle,
    drawer: Option<Drawer>,
    guide: Option<Entity<GuideStrip>>,
    pub(super) focus_only: bool,
    pub(super) filter_open: bool,
}

impl ViewShell {
    pub(super) fn new(
        layout: Entity<LayoutPreferences>,
        cx: &mut Context<AnalyzerWorkbench>,
    ) -> Self {
        Self {
            layout,
            nav: cx.focus_handle(),
            overview: cx.focus_handle(),
            axis: cx.focus_handle(),
            drawer: None,
            guide: None,
            focus_only: false,
            filter_open: false,
        }
    }

    pub(super) fn reset_layout(&mut self, view: AnalysisView, cx: &mut Context<AnalyzerWorkbench>) {
        self.reset_transient();
        self.layout.update(cx, |prefs, cx| {
            prefs.views[view as usize] = ViewLayout::new(view, cx)
        });
    }

    fn panels<'a>(&self, view: AnalysisView, cx: &'a App) -> &'a ViewLayout {
        &self.layout.read(cx).views[view as usize]
    }

    fn change_panels(
        &self,
        view: AnalysisView,
        cx: &mut App,
        change: impl FnOnce(&mut ViewLayout),
    ) {
        self.layout
            .update(cx, |prefs, _| change(&mut prefs.views[view as usize]));
    }

    pub(super) fn dismiss_drawer(&mut self) -> bool {
        self.drawer.take().is_some()
    }

    pub(super) fn dismiss(&mut self) -> bool {
        std::mem::take(&mut self.focus_only) || std::mem::take(&mut self.filter_open)
    }

    pub(super) fn reset_transient(&mut self) {
        self.drawer = None;
        self.filter_open = false;
        self.focus_only = false;
    }
}

#[derive(Clone, Copy)]
struct VisiblePanels {
    side: bool,
    drawer: bool,
    inspector: bool,
    inspector_drawer: bool,
    compact_inspector: bool,
    axis: bool,
    filter: bool,
}

// Reserve room for the media surface before docking either sidebar. A
// prediction graph, second picture or trace needs more width than one frame.
fn compact_inspector(width: Pixels, side: bool, comparing: bool) -> bool {
    let surface = if comparing { 1000. } else { 570. };
    width
        < px(surface
            + 303. * crate::design::current().text_size.factor()
            + if side { 395. } else { 0. })
}

/// Clamp the fixed pane as the window shrinks. GPUI keeps the last
/// dragged width even if the adjacent pane has reached its minimum.
fn side_widths(width: Pixels, timing: bool, inspector: bool) -> (Pixels, Pixels) {
    let reserve = if inspector { px(795.) } else { px(305.) };
    let max = (width - reserve).clamp(px(290.), px(780.));
    let initial = if timing {
        (width * 0.43).min(px(520.))
    } else {
        px(395.)
    };
    (initial.clamp(px(290.), max), max)
}

fn use_drawer(view: AnalysisView, width: Pixels) -> bool {
    width
        < px(if view == AnalysisView::Timing {
            620.
        } else {
            845.
        })
}

impl AnalyzerWorkbench {
    pub(super) fn show_view(
        &mut self,
        view: AnalysisView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.services.engine.read(cx);
        if !store.active_tab().view_available(view) {
            self.services.engine.update(cx, |store, cx| {
                store.engine.set_status(
                    format!("No {} frames in this source", view.label().to_lowercase()),
                    false,
                );
                cx.notify();
            });
            return;
        }
        self.services
            .dispatch(AppCommand::SetAnalysisView(view), Some(window), cx);
        window.focus(&self.focus_handle, cx);
    }

    pub(super) fn toggle_guide(&mut self, cx: &mut Context<Self>) {
        if self.views.guide.take().is_none() {
            self.views.guide = Some(cx.new(|cx| GuideStrip::new(self.services.clone(), cx)));
        }
        cx.notify();
    }

    pub(super) fn toggle_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.views.drawer = None;
        self.views.focus_only = !self.views.focus_only;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn visible_panels(&self, view: AnalysisView, width: Pixels, cx: &App) -> VisiblePanels {
        let layout = self.views.panels(view, cx);
        let side = !self.views.focus_only && view != AnalysisView::Overview;
        let compact = use_drawer(view, width);
        let media = side && matches!(view, AnalysisView::Audio | AnalysisView::Video);
        let store = self.services.engine.read(cx);
        let comparing = store.engine.secondary_tab().is_some()
            || (view == AnalysisView::Video
                && (store.active_tab().video_focus.graph.is_some()
                    || store.active_pair().is_some()
                    || store.active_prediction().is_some()));
        let compact_inspector = compact_inspector(width, layout.side && !compact, comparing);
        VisiblePanels {
            side: side && layout.side && !compact,
            drawer: side && compact && self.views.drawer == Some(Drawer::Records),
            inspector: media && !compact_inspector && layout.inspector,
            inspector_drawer: media
                && compact_inspector
                && self.views.drawer == Some(Drawer::Inspector),
            compact_inspector,
            axis: layout.axis && (!self.views.focus_only || view == AnalysisView::Timing),
            filter: !self.views.focus_only && self.views.filter_open,
        }
    }

    fn main_focus(&self, view: AnalysisView, cx: &App) -> FocusHandle {
        match view {
            AnalysisView::Overview => self.views.overview.clone(),
            AnalysisView::Timing => self.records.focus_handle(cx),
            AnalysisView::Bitstream => self.bitstream.focus_handle(cx),
            AnalysisView::Video | AnalysisView::Audio => self.stage.focus_handle(cx),
        }
    }

    pub(super) fn focus_region(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.services.engine.read(cx);
        let view = store.active_tab().analysis_view;
        let panels = self.visible_panels(view, window.viewport_size().width, cx);
        let mut regions = vec![self.views.nav.clone()];
        let timing = view == AnalysisView::Timing;
        if timing && panels.axis {
            regions.push(self.views.axis.clone());
        }
        if !timing && (panels.side || panels.drawer) {
            regions.push(self.records.focus_handle(cx));
        }
        regions.push(self.main_focus(view, cx));
        if view == AnalysisView::Bitstream
            && store.active_tab().inspector_tab == analyzer_app::InspectorTab::SyntaxHex
            && store.active_tab().inspect_view.is_some()
        {
            regions.push(self.bitstream.read(cx).hex_focus.clone());
        }
        if timing && (panels.side || panels.drawer) {
            regions.push(self.stage.focus_handle(cx));
        }
        if panels.inspector || panels.inspector_drawer {
            regions.push(self.inspector.focus_handle(cx));
        }
        if !timing && panels.axis {
            regions.push(self.views.axis.clone());
        }
        let at = regions
            .iter()
            .rposition(|handle| handle.contains_focused(window, cx));
        let index = if forward {
            at.map_or(0, |i| (i + 1) % regions.len())
        } else {
            (at.unwrap_or_default() + regions.len() - 1) % regions.len()
        };
        window.focus(&regions[index], cx);
        cx.notify();
    }

    fn view_bar(
        &self,
        view: AnalysisView,
        visible: VisiblePanels,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let keys = store.single_keys;
        let width = window.viewport_size().width;
        let icons_only = width < px(640.) * crate::design::current().text_size.factor();
        let compact = width < px(1020.) * crate::design::current().text_size.factor();
        let tabs = AnalysisView::ALL.into_iter().enumerate().map(|(i, item)| {
            let available = tab.view_available(item);
            let (icon, description) = match item {
                AnalysisView::Overview => {
                    (IconName::LayoutDashboard, "Source, tracks and diagnostics")
                }
                AnalysisView::Timing => (IconName::ChartGantt, "Records, timestamps and order"),
                AnalysisView::Bitstream => (IconName::Binary, "Syntax tree and bytes"),
                AnalysisView::Video => (IconName::Film, "Picture, references and pixels"),
                AnalysisView::Audio => (IconName::AudioLines, "Samples, spectrum and playback"),
            };
            let hint = if available {
                let key = if keys {
                    format!("   {}", i + 1)
                } else {
                    String::new()
                };
                format!("{} · {}{key}", item.label(), description)
            } else {
                format!(
                    "{} unavailable · No {} frames in this source",
                    item.label(),
                    item.label().to_lowercase()
                )
            };
            Tab::new()
                .prefix(Icon::new(icon).small())
                .when(!icons_only, |tab| tab.label(item.label()))
                .aria_label(hint.clone())
                .disabled(!available)
                .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx))
                .on_click(cx.listener(move |this, _, window, cx| this.show_view(item, window, cx)))
        });
        let marked = tab.position_marked();
        let count = tab.position_count();
        let side_is_detail = view == AnalysisView::Timing;
        let side_open = visible.side || visible.drawer;
        let side_label = if side_is_detail {
            "Selection"
        } else {
            "Records"
        };
        let focus = self.views.focus_only;
        let active_filter =
            !tab.filter.filter_input.is_empty() || !tab.filter.hidden_tracks.is_empty();
        div()
            .w_full()
            .h(crate::design::metrics().toolbar + px(2.))
            .flex_none()
            .flex()
            .items_center()
            .px_2()
            .gap_1()
            .bg(colors::bg_panel())
            .track_focus(&self.views.nav)
            .border_b_1()
            .border_color(if self.views.nav.is_focused(window) {
                colors::accent()
            } else {
                colors::border()
            })
            .child(
                TabBar::new("analysis-views")
                    .underline()
                    .small()
                    .min_w_0()
                    .flex_1()
                    .selected_index(view as usize)
                    .children(tabs),
            )
            .child(
                Button::new("context-guide")
                    .xsmall()
                    .ghost()
                    .icon(IconName::BookOpen)
                    .when(
                        width >= px(1170.) * crate::design::current().text_size.factor(),
                        |b| b.label("Guide"),
                    )
                    .selected(self.views.guide.is_some())
                    .toggled(self.views.guide.is_some())
                    .accessibility_label("Context guide")
                    .tooltip("Explain the current selection · F1")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_guide(cx))),
            )
            .child(
                Button::new("position-mark")
                    .xsmall()
                    .ghost()
                    .icon(if marked {
                        IconName::BookmarkCheck
                    } else {
                        IconName::Bookmark
                    })
                    .when(!compact, |b| {
                        b.label(if marked { "Marked" } else { "Mark" })
                    })
                    .selected(marked)
                    .toggled(marked)
                    .tooltip(match (marked, keys) {
                        (true, true) => "Remove this position · M",
                        (false, true) => "Remember this analysis position · M",
                        (true, false) => "Remove this position",
                        (false, false) => "Remember this analysis position",
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.services
                            .dispatch(AppCommand::TogglePositionMark, Some(w), cx)
                    })),
            )
            .when(count > 0, |bar| {
                bar.child(
                    Button::new("next-position")
                        .xsmall()
                        .ghost()
                        .label(count.to_string())
                        .icon(IconName::ChevronRight)
                        .tooltip(if keys {
                            "Next marked position · ⇧M"
                        } else {
                            "Next marked position"
                        })
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.services
                                .dispatch(AppCommand::NextPositionMark, Some(w), cx)
                        })),
                )
            })
            .child(Separator::vertical().h(px(16.)))
            .child(
                Button::new("record-filter")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Funnel)
                    .selected(active_filter || visible.filter)
                    .toggled(visible.filter)
                    .tooltip("Filter records · ⌘F")
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.views.filter_open {
                            this.views.filter_open = false;
                            w.focus(&this.focus_handle, cx);
                            cx.notify();
                        } else {
                            this.on_focus_filter(&crate::actions::FocusFilter, w, cx);
                        }
                    })),
            )
            .when(view != AnalysisView::Overview, |bar| {
                bar.child(
                    Button::new("side-panel")
                        .xsmall()
                        .ghost()
                        .selected(side_open)
                        .toggled(side_open)
                        .icon(if side_is_detail {
                            IconName::PanelRight
                        } else {
                            IconName::PanelLeft
                        })
                        .when(!compact, |b| b.label(side_label))
                        .tooltip(format!("Show or hide {side_label}"))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.views.focus_only = false;
                            if use_drawer(view, w.viewport_size().width) {
                                this.views.drawer = (!side_open).then_some(Drawer::Records);
                            } else {
                                this.views.drawer = None;
                                this.views.change_panels(view, cx, |p| p.side = !side_open);
                            }
                            w.focus(&this.focus_handle, cx);
                            cx.notify();
                        })),
                )
            })
            .when(
                matches!(view, AnalysisView::Video | AnalysisView::Audio),
                |bar| {
                    let open = visible.inspector || visible.inspector_drawer;
                    bar.child(
                        Button::new("media-inspector")
                            .xsmall()
                            .ghost()
                            .icon(IconName::PanelRight)
                            .when(!compact, |button| button.label("Inspector"))
                            .selected(open)
                            .toggled(open)
                            .tooltip("Inspect measurements for the current frame")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.views.focus_only = false;
                                this.views.drawer = None;
                                if visible.compact_inspector {
                                    this.views.drawer = (!open).then_some(Drawer::Inspector);
                                } else {
                                    this.views.change_panels(view, cx, |p| p.inspector = !open);
                                }
                                if open {
                                    w.focus(&this.focus_handle, cx);
                                } else {
                                    w.focus(&this.inspector.focus_handle(cx), cx);
                                }
                                cx.notify();
                            })),
                    )
                },
            )
            .child(
                Button::new("axis")
                    .xsmall()
                    .ghost()
                    .icon(IconName::PanelBottom)
                    .when(!compact, |b| b.label("Timeline"))
                    .selected(visible.axis)
                    .toggled(visible.axis)
                    .tooltip("Show or hide the shared timeline")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.views.focus_only = false;
                        this.views
                            .change_panels(view, cx, |p| p.axis = !visible.axis);
                        w.focus(&this.focus_handle, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("focus-view")
                    .xsmall()
                    .ghost()
                    .icon(if focus {
                        IconName::Minimize
                    } else {
                        IconName::Maximize
                    })
                    .when(!compact, |b| {
                        b.label(if focus { "Restore" } else { "Focus" })
                    })
                    .selected(focus)
                    .toggled(focus)
                    .tooltip(if keys {
                        "Temporarily hide other panels · F · Esc to restore"
                    } else {
                        "Temporarily hide other panels · Esc to restore"
                    })
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_focus(w, cx))),
            )
    }

    fn timeline_region(&self, window: &Window) -> Div {
        region(&self.views.axis, window)
            .flex_none()
            .w_full()
            .child(self.timeline.clone())
    }

    fn content(
        &self,
        view: AnalysisView,
        visible: VisiblePanels,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let timing = view == AnalysisView::Timing;
        let main = match view {
            AnalysisView::Overview => {
                overview::render(&self.services, window, cx).into_any_element()
            }
            AnalysisView::Timing => self.records.clone().into_any_element(),
            AnalysisView::Bitstream => self.bitstream.clone().into_any_element(),
            _ if tab.media_gap() => self.gap(view, cx).into_any_element(),
            _ => self.stage.clone().into_any_element(),
        };
        let primary = region(&self.main_focus(view, cx), window)
            .when(
                view == AnalysisView::Bitstream
                    && tab.inspector_tab == analyzer_app::InspectorTab::SyntaxHex
                    && tab.inspect_view.is_some(),
                |el| el.border_color(gpui::transparent_black()),
            )
            .size_full()
            .child(main);
        let inspector = || {
            region(&self.inspector.focus_handle(cx), window)
                .size_full()
                .child(self.inspector.clone())
        };
        let primary = if visible.inspector {
            div().size_full().child(
                h_resizable(("inspector-split", view as usize))
                    .with_state(&self.views.panels(view, cx).inspector_split)
                    .child(
                        resizable_panel()
                            .size_range(px(300.)..px(8000.))
                            .child(primary),
                    )
                    .child(
                        resizable_panel()
                            .size(px(303.) * crate::design::current().text_size.factor())
                            .size_range(px(250.)..px(490.))
                            .fixed()
                            .child(inspector()),
                    ),
            )
        } else {
            primary
        };
        let side = || {
            if timing {
                region(&self.stage.focus_handle(cx), window)
                    .size_full()
                    .child(self.stage.clone())
            } else {
                region(&self.records.focus_handle(cx), window)
                    .size_full()
                    .child(self.records.clone())
            }
        };
        let mut content = div()
            .relative()
            .flex_1()
            .min_h_0()
            // Reserve the tabs, headings and at least two record rows when
            // text is enlarged or multiple optional toolbars are visible.
            .when(timing, |el| el.min_h(gpui::rems(6.5)))
            .w_full()
            .overflow_hidden();
        if visible.side {
            let (initial, max) =
                side_widths(window.viewport_size().width, timing, visible.inspector);
            let list = resizable_panel()
                .size(initial)
                .size_range(px(290.)..max)
                .fixed()
                .child(side());
            let body = resizable_panel()
                .size_range(px(300.)..px(8000.))
                .child(primary);
            let split = h_resizable(("workbench-split", view as usize))
                .with_state(&self.views.panels(view, cx).split);
            content = content.child(if timing {
                split.child(body).child(list)
            } else {
                split.child(list).child(body)
            });
        } else {
            content = content.child(primary);
        }
        let right = timing || visible.inspector_drawer;
        content.when(visible.drawer || visible.inspector_drawer, |body| {
            let drawer_width = (window.viewport_size().width - px(42.))
                .min(px(if visible.inspector_drawer { 350. } else { 480. }));
            let close = || {
                cx.listener(|this, _: &gpui::ClickEvent, w, cx| {
                    this.views.drawer = None;
                    w.focus(&this.focus_handle, cx);
                    cx.notify();
                })
            };
            body.child(
                div()
                    .id("drawer-scrim")
                    .absolute()
                    .inset_0()
                    .bg(crate::design::ca(0x00000066))
                    .on_click(close()),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .when(right, |el| el.right_0())
                    .when(!right, |el| el.left_0())
                    .w(drawer_width)
                    .occlude()
                    .shadow_lg()
                    .bg(colors::bg_panel())
                    .child(if visible.inspector_drawer {
                        inspector()
                    } else {
                        side()
                    }),
            )
            .child(
                div()
                    .absolute()
                    .top(px(6.))
                    .when(right, |el| el.right(drawer_width + px(5.)))
                    .when(!right, |el| el.left(drawer_width + px(5.)))
                    .occlude()
                    .rounded_md()
                    .shadow_sm()
                    .bg(colors::bg_panel())
                    .child(
                        Button::new("close-workbench-drawer")
                            .small()
                            .ghost()
                            .icon(IconName::X)
                            .tooltip("Close drawer · Esc")
                            .on_click(close()),
                    ),
            )
        })
    }

    fn gap(&self, view: AnalysisView, cx: &Context<Self>) -> Div {
        let tab = self.services.engine.read(cx).active_tab();
        let hint = tab.presentation_position().map_or_else(
            || "The current record has no matching presentation time.".to_owned(),
            |(_, time)| {
                format!(
                    "No confirmed {} coverage at {}.",
                    view.label().to_lowercase(),
                    analyzer_app::format_micros(time)
                )
            },
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Icon::new(IconName::Clock).text_color(colors::warning()))
            .child(format!("{} unavailable at this position", view.label()))
            .child(
                div()
                    .text_sm()
                    .text_color(colors::text_secondary())
                    .child(hint),
            )
            .when(view == AnalysisView::Audio, |el| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(colors::warning())
                        .child("No verified audio here. Levels and playback are unavailable."),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_wrap()
                    .gap_2()
                    .children(
                        ["Previous", "Next"]
                            .into_iter()
                            .zip(tab.gap_neighbors())
                            .filter_map(|(label, id)| {
                                let id = id?;
                                let time = analyzer_app::format_micros(
                                    tab.session.frame_time(id)?.micros(),
                                );
                                Some(
                                    Button::new(("gap-neighbor", id.0 as usize))
                                        .small()
                                        .outline()
                                        .label(format!("{label} #{} · {time}", id.0))
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.services.dispatch(
                                                AppCommand::SelectAnchor(EntityAnchor::Frame(id)),
                                                Some(w),
                                                cx,
                                            );
                                            w.focus(&this.focus_handle, cx);
                                        })),
                                )
                            }),
                    ),
            )
    }

    pub(super) fn render_workspace(&self, window: &Window, cx: &Context<Self>) -> Div {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let view = tab.analysis_view;
        let shell = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(colors::deck());
        let width = window.viewport_size().width;
        let visible = self.visible_panels(view, width, cx);
        shell
            .child(self.view_bar(view, visible, window, cx))
            .children(self.views.guide.iter().cloned())
            .when(visible.filter, |el| el.child(self.filter_bar.clone()))
            .when(view == AnalysisView::Timing, |el| {
                el.child(
                    div()
                        .id("timing-tools")
                        .w_full()
                        .min_h_0()
                        .flex_shrink_1()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .when(visible.axis, |region| {
                            region.child(self.timeline_region(window))
                        })
                        .child(crate::views::timing::render(
                            &self.services,
                            visible.filter,
                            window,
                            cx,
                        )),
                )
            })
            .child(self.content(view, visible, window, cx))
            .when(visible.axis && view != AnalysisView::Timing, |el| {
                el.child(self.timeline_region(window))
            })
    }
}

fn region(handle: &FocusHandle, window: &Window) -> Div {
    div()
        .track_focus(handle)
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        // Focusing a region on mouse-down must not move its content. A new
        // viewport geometry between press and release cancels a pixel probe.
        .border_1()
        .border_color(if handle.is_focused(window) {
            colors::accent()
        } else {
            gpui::transparent_black()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_side_widths_leave_room_for_the_main_pane() {
        for width in [620., 780., 900., 1280., 1440.] {
            let (initial, max) = side_widths(px(width), true, false);
            assert!(initial <= max && initial >= px(290.));
            assert!(px(width) - max >= px(300.));
            let (_, cap) = side_widths(px(width + 500.), false, true);
            assert!(px(width + 500.) - cap >= px(790.));
        }
    }

    #[test]
    fn small_windows_move_optional_content_out_of_the_main_pane() {
        assert!(!compact_inspector(px(1024.), false, false));
        assert!(compact_inspector(px(1024.), true, false));
        assert!(compact_inspector(px(1200.), false, true));
        assert!(!compact_inspector(px(1440.), false, true));
        assert!(use_drawer(AnalysisView::Bitstream, px(844.)));
        assert!(!use_drawer(AnalysisView::Bitstream, px(845.)));
        assert!(use_drawer(AnalysisView::Timing, px(619.)));
        assert!(!use_drawer(AnalysisView::Timing, px(620.)));
    }
}
