//! Composition, focus and view-local geometry. This shell has no knowledge
//! of packet layout, decode caches or presentation timestamps.
use super::AnalyzerWorkbench;
use crate::{
    components::{
        action, divider, icon_button, segmented, toggle, tool, toolbar_icon,
        workspace::{navigation_bar, view_tabs},
    },
    design::{
        colors,
        layout::{Panel, Panels, Workspace},
        metrics,
    },
    interaction::{Transient, VisiblePanels, cycle_region},
    platform::preferences::DesktopSettings,
    views::{overview, timing},
    widgets::guide::GuideStrip,
};
use analyzer_app::{AnalysisView, AppCommand, SessionState};
use analyzer_core::EntityAnchor;
use gpui::{
    App, AppContext as _, Context, Div, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    StatefulInteractiveElement as _, Styled as _, Window, assets::IconName, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::Button,
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{ResizableState, h_resizable, resizable_panel},
};
use rust_i18n::t;

struct ViewLayout {
    split: Entity<ResizableState>,
    // GPUI reports a hidden slot as zero. Keep its last width for the
    // next time it opens, independently of the widths on the other pages.
    saved: [Pixels; 2],
}

impl ViewLayout {
    fn new(cx: &mut App) -> Self {
        Self {
            split: cx.new(|_| ResizableState::default()),
            saved: [px(0.); 2],
        }
    }
}

/// Geometry survives closing the last source. No active document, focus
/// handle, renderer or subscription is retained by these preferences.
pub(in crate::layout) struct LayoutPreferences {
    views: [ViewLayout; 5],
    pub(super) bitstream: [Entity<ResizableState>; 2],
}
impl LayoutPreferences {
    pub(in crate::layout) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            views: AnalysisView::ALL.map(|_| ViewLayout::new(cx)),
            bitstream: std::array::from_fn(|_| cx.new(|_| ResizableState::default())),
        }
    }

    // The welcome screen can reset a split left by a closed source, too.
    pub(super) fn reset(&mut self, view: AnalysisView, cx: &mut App) {
        self.views[view as usize] = ViewLayout::new(cx);
        if view == AnalysisView::Bitstream {
            for split in &self.bitstream {
                split.update(cx, |state, _| *state = ResizableState::default());
            }
        }
    }
}

pub(super) struct ViewShell {
    layout: Entity<LayoutPreferences>,
    nav: FocusHandle,
    overview: FocusHandle,
    overview_bounds: crate::components::workspace::PanelBounds,
    timing: FocusHandle,
    timing_bounds: crate::components::workspace::PanelBounds,
    evidence_bounds: crate::components::workspace::PanelBounds,
    timing_viewport: timing::Viewport,
    axis: FocusHandle,
    guide: Option<Entity<GuideStrip>>,
    pub(super) state: Transient,
    preview: bool,
}

impl ViewShell {
    fn split(
        &self,
        view: AnalysisView,
        visible: VisiblePanels,
        cx: &mut App,
    ) -> (Entity<ResizableState>, [Pixels; 2]) {
        let layout = &self.layout.read(cx).views[view as usize];
        let split = layout.split.clone();
        let mut widths = layout.saved;
        if let &[left, _, right] = split.read(cx).sizes().as_slice() {
            if left > px(0.) {
                widths[0] = left;
            }
            if right > px(0.) {
                widths[1] = right;
            }
            // A newly revealed panel would otherwise inherit the group's
            // placeholder size. Recreate the slots with their own widths.
            if (left > px(0.), right > px(0.)) != (visible.records, visible.inspector) {
                self.layout
                    .update(cx, |layout, _| layout.views[view as usize].saved = widths);
                split.update(cx, |state, _| state.clear());
            }
        }
        (split, widths)
    }

    pub(super) fn new(
        layout: Entity<LayoutPreferences>,
        cx: &mut Context<AnalyzerWorkbench>,
    ) -> Self {
        Self {
            layout,
            nav: cx.focus_handle(),
            overview: cx.focus_handle(),
            overview_bounds: Default::default(),
            timing: cx.focus_handle(),
            timing_bounds: Default::default(),
            evidence_bounds: Default::default(),
            timing_viewport: Default::default(),
            axis: cx.focus_handle(),
            guide: None,
            state: Transient::default(),
            preview: false,
        }
    }
    pub(super) fn reset_layout(&mut self, view: AnalysisView, active: AnalysisView) {
        if view == active {
            self.reset_transient();
        }
        if view == AnalysisView::Timing {
            self.preview = false;
            self.timing_viewport = Default::default();
        }
    }
    pub(super) fn visible(&self, view: AnalysisView, width: Pixels, cx: &App) -> VisiblePanels {
        self.state.visible(
            view,
            cx.global::<DesktopSettings>().panels[view as usize],
            Workspace::current(width).docking,
        )
    }
    fn toggle(&mut self, view: AnalysisView, pane: Panel, width: Pixels, cx: &mut App) {
        let mut panels = cx.global::<DesktopSettings>().panels[view as usize];
        self.state
            .toggle_panel(view, &mut panels, Workspace::current(width).docking, pane);
        DesktopSettings::set_panels(view, panels, cx);
    }
    pub(super) fn reveal_panel(
        &mut self,
        view: AnalysisView,
        pane: Panel,
        width: Pixels,
        cx: &mut App,
    ) {
        if !self.visible(view, width, cx).open(pane) {
            self.toggle(view, pane, width, cx);
        }
    }

    pub(super) fn dismiss_drawer(&mut self) -> bool {
        self.state.drawer.take().is_some()
    }
    pub(super) fn dismiss(&mut self) -> bool {
        self.state.dismiss()
    }
    pub(super) fn reset_transient(&mut self) {
        self.state = Transient::default();
    }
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
                    analyzer_app::messages::Notice::new(|language| {
                        t!(
                            "workspace_unavailable",
                            locale = language,
                            view = view.label_in(language)
                        )
                    }),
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
        self.top_bar.update(cx, |top, cx| {
            top.guide_open = self.views.guide.is_some();
            cx.notify()
        });
        cx.notify();
    }
    pub(super) fn toggle_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.views.state.toggle_focus();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }
    fn main_focus(&self, view: AnalysisView, cx: &App) -> FocusHandle {
        match view {
            AnalysisView::Overview => self.views.overview.clone(),
            AnalysisView::Timing => self.views.timing.clone(),
            AnalysisView::Bitstream => self.bitstream.focus_handle(cx),
            AnalysisView::Video | AnalysisView::Audio => self.stage.focus_handle(cx),
        }
    }
    fn preview_active(&self, cx: &App) -> bool {
        self.views.preview
            || self
                .services
                .engine
                .read(cx)
                .engine
                .secondary_tab()
                .is_some()
    }
    fn inspector_focus(&self, view: AnalysisView, cx: &App) -> FocusHandle {
        if view != AnalysisView::Timing {
            self.inspector.focus_handle(cx)
        } else if self.preview_active(cx) {
            self.stage.focus_handle(cx)
        } else {
            self.bitstream.focus_handle(cx)
        }
    }
    pub(super) fn focus_region(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.services.engine.read(cx).active_tab();
        let view = tab.analysis_view;
        let panels = self.views.visible(view, window.viewport_size().width, cx);
        let mut regions = vec![self.views.nav.clone()];
        if panels.drawer == Some(Panel::Records) {
            regions.push(self.records.focus_handle(cx));
        } else if panels.drawer == Some(Panel::Inspector) {
            regions.push(self.inspector_focus(view, cx));
        } else {
            if panels.records {
                regions.push(self.records.focus_handle(cx));
            }
            regions.push(self.main_focus(view, cx));
            if view == AnalysisView::Bitstream
                && tab.inspector_tab == analyzer_app::InspectorTab::SyntaxHex
                && tab.inspect_view.is_some()
            {
                regions.push(self.bitstream.read(cx).hex_focus.clone());
            }
            if panels.inspector {
                regions.push(self.inspector_focus(view, cx));
            }
        }
        if panels.timeline {
            regions.push(self.views.axis.clone());
        }
        let at = regions
            .iter()
            .rposition(|handle| handle.contains_focused(window, cx));
        if let Some(index) = cycle_region(at, regions.len(), forward) {
            window.focus(&regions[index], cx);
            cx.notify();
        }
    }

    fn panel_button(
        &self,
        view: AnalysisView,
        visible: VisiblePanels,
        pane: Panel,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (id, icon, hint) = match pane {
            Panel::Records => ("record-panel", IconName::PanelLeft, t!("workbench_records")),
            Panel::Inspector => (
                "inspector-panel",
                IconName::PanelRight,
                t!("workbench_inspector"),
            ),
        };
        let open = visible.open(pane);
        let available = pane == Panel::Records || Panels::has_inspector(view);
        toggle(icon_button(id, icon, hint.clone()), open)
            .disabled(!available)
            .tooltip(if !available {
                t!("workbench_no_inspector").into_owned()
            } else if open {
                format!("{}{hint}", t!("filter_bar_hide"))
            } else {
                format!("{}{hint}", t!("workbench_show"))
            })
            .on_click(cx.listener(move |this, _, w, cx| {
                this.views.toggle(view, pane, w.viewport_size().width, cx);
                if open {
                    w.focus(&this.focus_handle, cx)
                } else if pane == Panel::Records {
                    w.focus(&this.records.focus_handle(cx), cx);
                } else {
                    w.focus(&this.inspector_focus(view, cx), cx);
                }
                cx.notify();
            }))
    }

    fn track_picker(&self, tab: &SessionState, compact: bool) -> Option<impl IntoElement + use<>> {
        let kind = tab.analysis_view.track_kind();
        if tab.analysis_view == AnalysisView::Overview {
            return None;
        }
        let active = kind.and_then(|kind| tab.media_track(kind));
        let tracks = tab
            .session
            .tracks
            .iter()
            .filter(|track| kind.is_none_or(|k| track.kind == k))
            .collect::<Vec<_>>();
        if tracks.len() < 2 && tab.filter.hidden_tracks.is_empty() {
            return None;
        }
        let visible = |id| !tab.filter.hidden_tracks.contains(&id);
        let current = if kind.is_some() {
            active
        } else {
            let mut shown = tracks.iter().filter(|t| visible(t.id));
            shown
                .next()
                .filter(|_| shown.next().is_none())
                .map(|t| t.id)
        };
        let caption = if let Some(track) = current.and_then(|id| tab.session.track(id)) {
            if compact {
                format!("T{}", track.id.0)
            } else {
                format!("T{} · {}", track.id.0, track.codec.short_name())
            }
        } else if tab.filter.hidden_tracks.is_empty() {
            t!("tracks_all").into_owned()
        } else {
            t!(
                "tracks_visible",
                count = tracks.iter().filter(|t| visible(t.id)).count(),
                total = tracks.len()
            )
            .into_owned()
        };
        let hint = if kind.is_some() {
            t!("tracks_choose")
        } else {
            t!("tracks_filter")
        };
        let view = tab.analysis_view;
        let session = tab.id;
        let services = self.services.clone();
        Some(
            Button::new("view-tracks")
                .xsmall()
                .outline()
                .flex_none()
                .label(caption)
                .dropdown_caret(true)
                .tooltip(hint.clone())
                .accessibility_label(hint)
                .dropdown_menu(move |mut menu, _, cx| {
                    let tab = services.engine.read(cx).active_tab();
                    let send = |cmd: AppCommand| {
                        let services = services.clone();
                        move |_: &gpui::ClickEvent, w: &mut Window, cx: &mut App| {
                            let tab = services.engine.read(cx).active_tab();
                            if tab.id == session && tab.analysis_view == view {
                                services.dispatch(cmd.clone(), Some(w), cx);
                            }
                        }
                    };
                    if kind.is_none() {
                        menu = menu
                            .item(
                                PopupMenuItem::new(t!("tracks_all"))
                                    .checked(tab.filter.hidden_tracks.is_empty())
                                    .on_click(send(AppCommand::FilterToTrack(None))),
                            )
                            .separator();
                    }
                    for track in tab
                        .session
                        .tracks
                        .iter()
                        .filter(|t| kind.is_none_or(|k| k == t.kind))
                    {
                        let id = track.id;
                        let mut label = format!("T{} · {}", id.0, track.codec.short_name());
                        if let Some(ch) = track.channels {
                            label.push_str(&format!(" · {ch} ch"));
                        }
                        if let Some(rate) = track.sample_rate {
                            label.push_str(&format!(" · {rate} Hz"));
                        }
                        if let Some(lang) = track
                            .container_info
                            .as_ref()
                            .and_then(|i| i.language.as_deref())
                            && lang != "und"
                        {
                            label.push_str(&format!(" · {lang}"));
                        }
                        if tab.filter.hidden_tracks.contains(&id) {
                            label.push_str(&t!("tracks_hidden"));
                        }
                        let command = if kind.is_some() {
                            AppCommand::SelectMediaTrack(id)
                        } else {
                            AppCommand::FilterToTrack(Some(id))
                        };
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .disabled(
                                    kind.is_some()
                                        && tab.session.nearest_presentation(id, i64::MIN).is_none(),
                                )
                                .checked(current == Some(id))
                                .on_click(send(command)),
                        );
                    }
                    menu
                }),
        )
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
        let layout = Workspace::current(window.viewport_size().width);
        let nav = &tab.navigation.history;
        let owner = cx.weak_entity();
        let tabs = view_tabs(
            view,
            layout,
            cx.global::<DesktopSettings>().single_keys,
            |item| tab.view_available(item),
            move |item, w, cx| {
                let _ = owner.update(cx, |this, cx| this.show_view(item, w, cx));
            },
        );
        let picker = self.track_picker(tab, layout.compact);
        let focus = self.views.state.focus_only;
        let active_filter =
            !tab.filter.filter_input.is_empty() || !tab.filter.hidden_tracks.is_empty();
        let locate = tab
            .inspected_frame()
            .map(|id| format!("#{}", id.0))
            .unwrap_or_else(|| t!("locate_go").into());
        let history = div()
            .flex_none()
            .flex()
            .items_center()
            .child(
                icon_button("nav-back", IconName::ArrowLeft, t!("workbench_back"))
                    .disabled(!nav.can_back())
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.services
                            .dispatch(AppCommand::NavigateBack, Some(w), cx)
                    })),
            )
            .child(
                icon_button("nav-forward", IconName::ArrowRight, t!("workbench_forward"))
                    .disabled(!nav.can_forward())
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.services
                            .dispatch(AppCommand::NavigateForward, Some(w), cx)
                    })),
            );
        let tools = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.))
            .text_color(colors::text_secondary())
            .child(
                toolbar_icon(
                    tool("locate"),
                    IconName::Crosshair,
                    locate,
                    !layout.docking.docks(Panel::Records),
                )
                .accessibility_label(t!("workbench_locate"))
                .tooltip(t!("workbench_locate_key"))
                .on_click(cx.listener(|this, _, w, cx| {
                    super::super::locate::open(this.services.clone(), false, w, cx)
                })),
            )
            .child(
                toggle(
                    icon_button("record-filter", IconName::Funnel, t!("workbench_filter")),
                    visible.filter || active_filter,
                )
                .on_click(cx.listener(|this, _, w, cx| {
                    if this.views.state.filter_open {
                        this.views.state.filter_open = false;
                        w.focus(&this.focus_handle, cx);
                        cx.notify();
                    } else {
                        this.on_focus_filter(&crate::actions::FocusFilter, w, cx);
                    }
                })),
            )
            .when(!layout.narrow, |el| el.child(divider()))
            .child(self.panel_button(view, visible, Panel::Records, cx))
            .child(self.panel_button(view, visible, Panel::Inspector, cx))
            .child(
                toggle(
                    icon_button("axis", IconName::PanelBottom, t!("workbench_timeline")),
                    visible.timeline,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.views.state.focus_only = false;
                    DesktopSettings::change(cx, |settings| {
                        settings.panels[view as usize].timeline = !visible.timeline
                    });
                    w.focus(&this.focus_handle, cx);
                    cx.notify();
                })),
            )
            .child(
                toolbar_icon(
                    tool("preferences"),
                    IconName::Settings2,
                    t!("prefs_title"),
                    layout.compact,
                )
                .accessibility_label(t!("prefs_title"))
                .tooltip(t!("workbench_preferences"))
                .on_click(|_, w, cx| w.dispatch_action(Box::new(crate::actions::Preferences), cx)),
            )
            .child(
                toggle(
                    icon_button(
                        "focus-view",
                        if focus {
                            IconName::Minimize
                        } else {
                            IconName::Maximize
                        },
                        if focus {
                            t!("workbench_exit_focus")
                        } else {
                            t!("prefs_focus")
                        },
                    ),
                    focus,
                )
                .on_click(cx.listener(|this, _, w, cx| this.toggle_focus(w, cx))),
            );
        let nav = navigation_bar()
            .track_focus(&self.views.nav)
            .when(self.views.nav.is_focused(window), |el| {
                el.border_color(colors::accent())
            });
        if layout.split_navigation {
            nav.flex_col()
                .gap_0()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(history)
                        .child(tools),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .child(tabs)
                        .children(picker),
                )
        } else {
            nav.child(history)
                .child(divider())
                .child(tabs)
                .children(picker)
                .child(tools)
        }
    }

    fn timing_inspector(&self, window: &Window, cx: &Context<Self>) -> Div {
        let paired = self
            .services
            .engine
            .read(cx)
            .engine
            .secondary_tab()
            .is_some();
        let owner = cx.weak_entity();
        let preview = self.preview_active(cx);
        let services = self.services.clone();
        let (width, height) = self.views.evidence_bounds.logical(window);
        let tab = services.engine.read(cx).active_tab();
        let label = tab
            .inspect_view
            .as_ref()
            .filter(|_| !preview)
            .map(|view| view.label.clone());
        let timing = if paired {
            None
        } else {
            crate::widgets::inspector::timing(&services, preview, width, height, cx)
        };
        let panel = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors::bg_panel())
            .child(
                div()
                    .min_h(metrics().toolbar + px(4.))
                    .flex_none()
                    .px(metrics().padding)
                    .border_b_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .when(!paired, |el| {
                        el.child(segmented(
                            "timing-evidence",
                            t!("workbench_inspector"),
                            preview,
                            &[
                                (t!("workbench_syntax"), false),
                                (t!("workbench_media"), true),
                            ],
                            move |preview, w, cx| {
                                let _ = owner.update(cx, |this, cx| {
                                    this.views.preview = preview;
                                    w.focus(&this.inspector_focus(AnalysisView::Timing, cx), cx);
                                    cx.notify();
                                });
                            },
                        ))
                    })
                    .when(paired, |el| el.child(t!("workbench_compare")))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(metrics().small)
                            .text_color(colors::text_secondary())
                            .when_some(label, |el, label| {
                                el.child(
                                    crate::components::readout("timing-source", label.clone())
                                        .truncate()
                                        .child(label.clone())
                                        .tooltip(move |w, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(
                                                label.clone(),
                                            )
                                            .build(w, cx)
                                        }),
                                )
                            }),
                    )
                    .child(
                        toolbar_icon(
                            tool("timing-details"),
                            IconName::ArrowUpRight,
                            t!("workbench_in_bitstream"),
                            width < 389.,
                        )
                        .on_click(move |_, w, cx| {
                            let anchor = services.engine.read(cx).active_tab().selection.anchor;
                            services.dispatch(
                                AppCommand::OpenInView {
                                    view: AnalysisView::Bitstream,
                                    anchor,
                                },
                                Some(w),
                                cx,
                            );
                        }),
                    ),
            )
            .children(timing)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .when(preview, |el| el.child(self.stage.clone()))
                    .when(!preview, |el| el.child(self.bitstream.clone())),
            );
        self.views.evidence_bounds.measure(panel)
    }

    fn content(
        &mut self,
        view: AnalysisView,
        visible: VisiblePanels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (layout, widths) = self.views.split(view, visible, cx);
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let geometry = Workspace::current(window.viewport_size().width);
        let main = match view {
            AnalysisView::Overview => self
                .views
                .overview_bounds
                .measure(div().size_full().child(overview::render(
                    &self.services,
                    self.views.overview_bounds.logical(window),
                    cx,
                )))
                .into_any_element(),
            AnalysisView::Timing => self
                .views
                .timing_bounds
                .measure(timing::render(
                    &self.services,
                    &mut self.views.timing_viewport,
                    visible.filter,
                    self.views.timing_bounds.logical(window),
                    cx,
                ))
                .into_any_element(),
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
            region(&self.inspector_focus(view, cx), window)
                .size_full()
                .when(view == AnalysisView::Timing, |el| {
                    el.child(self.timing_inspector(window, cx))
                })
                .when(view != AnalysisView::Timing, |el| {
                    el.child(self.inspector.clone())
                })
        };
        let side = || {
            region(&self.records.focus_handle(cx), window)
                .size_full()
                .child(self.records.clone())
        };
        let mut content = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(colors::bg_panel());
        if visible.records || visible.inspector {
            // Keep the slots stable when a side is hidden. A drag borrows
            // space from the center without moving the opposite handle.
            let (records, detail) =
                geometry.sidebars(view, widths, visible.records && visible.inspector);
            let mut split = h_resizable(("workbench-split", view as usize)).with_state(&layout);
            if view == AnalysisView::Timing {
                split = split.with_handle_appearance(std::rc::Rc::new(|handle, _, _| {
                    let active = handle.is_active();
                    Some(
                        div()
                            .flex_none()
                            .flex()
                            .w(px(1.))
                            .h_full()
                            .items_center()
                            .bg(colors::border())
                            .child(
                                div()
                                    .flex_none()
                                    .rounded_full()
                                    .w(px(3.))
                                    .h(px(36.))
                                    .ml(-px(1.))
                                    .bg(if active {
                                        colors::accent()
                                    } else {
                                        colors::text_muted().opacity(0.48)
                                    }),
                            )
                            .into_any_element(),
                    )
                }));
            }
            content = content.child(
                split
                    .child(
                        resizable_panel()
                            .visible(visible.records)
                            .size(records.initial)
                            .size_range(records.min..records.max)
                            .fixed()
                            .when(visible.records, |p| p.child(side())),
                    )
                    .child(
                        resizable_panel()
                            .size_range(geometry.center_min..Pixels::MAX)
                            .child(primary),
                    )
                    .child(
                        resizable_panel()
                            .visible(visible.inspector)
                            .size(detail.initial)
                            .size_range(detail.min..detail.max)
                            .fixed()
                            .when(visible.inspector, |p| p.child(inspector())),
                    ),
            );
        } else {
            content = content.child(primary);
        }
        let right = visible.drawer == Some(Panel::Inspector);
        content.when(visible.drawer.is_some(), |body| {
            let drawer_width = (window.viewport_size().width - px(42.)).clamp(px(160.), px(352.));
            let close = || {
                cx.listener(|this, _: &gpui::ClickEvent, w, cx| {
                    this.views.state.drawer = None;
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
                    .child(if right { inspector() } else { side() }),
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
                        icon_button(
                            "close-workbench-drawer",
                            IconName::X,
                            t!("workbench_close_drawer"),
                        )
                        .on_click(close()),
                    ),
            )
        })
    }

    fn gap(&self, view: AnalysisView, cx: &Context<Self>) -> Div {
        let tab = self.services.engine.read(cx).active_tab();
        let hint = tab.presentation_position().map_or_else(
            || t!("workbench_no_pts").into_owned(),
            |(_, time)| {
                t!(
                    "workbench_gap",
                    kind = view.label(),
                    time = analyzer_app::format_micros(time)
                )
                .into_owned()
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
            .child(t!("workbench_missing", kind = view.label()).into_owned())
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
                        .child(t!("workbench_audio_gap")),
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
                        [t!("workbench_previous"), t!("workbench_next")]
                            .into_iter()
                            .zip(tab.gap_neighbors())
                            .filter_map(|(label, id)| {
                                let id = id?;
                                let time = analyzer_app::format_micros(
                                    tab.session.frame_time(id)?.micros(),
                                );
                                Some(
                                    action(("gap-neighbor", id.0 as usize))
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

    pub(super) fn render_workspace(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let view = self.services.engine.read(cx).active_tab().analysis_view;
        let visible = self.views.visible(view, window.viewport_size().width, cx);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(colors::bg_panel())
            .child(self.view_bar(view, visible, window, cx))
            .children(self.views.guide.iter().cloned())
            .when(visible.filter, |el| el.child(self.filter_bar.clone()))
            .child(self.content(view, visible, window, cx))
            .when(visible.timeline, |el| {
                el.child(
                    region(&self.views.axis, window)
                        .flex_none()
                        .w_full()
                        .child(self.timeline.clone()),
                )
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
