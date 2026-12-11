use analyzer_core::FilterMode;
use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::{
    components::StatusBadge,
    state::{FilterPreset, WorkspaceState},
    theme::colors,
};

pub struct FilterBar {
    store: Entity<WorkspaceState>,
    filter_input: Entity<InputState>,
    last_sync_rev: u64,
    _subscriptions: Vec<Subscription>,
}

impl FilterBar {
    pub fn new(store: Entity<WorkspaceState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_value = store.read(cx).active_tab().filter_input.clone();
        let last_sync_rev = store.read(cx).filter_sync_rev;

        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Press / to filter (e.g. frame.type == \"key\" && !frame.corrupted)")
                .default_value(initial_value)
        });

        let sub_store = cx.observe(&store, |_, _, cx| cx.notify());
        let sub_input = cx.subscribe_in(&filter_input, window, Self::on_input_event);

        Self {
            store,
            filter_input,
            last_sync_rev,
            _subscriptions: vec![sub_store, sub_input],
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    fn on_input_event(
        &mut self,
        state: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Focus => {
                self.store.update(cx, |s, cx| {
                    s.editing_input = true;
                    cx.notify();
                });
            }
            InputEvent::Blur => {
                self.store.update(cx, |s, cx| {
                    s.editing_input = false;
                    cx.notify();
                });
            }
            InputEvent::Change => {
                let expr = state.read(cx).value().to_string();
                self.store.update(cx, |s, cx| {
                    let tab = s.active_tab_mut();
                    tab.filter_preset = FilterPreset::None;
                    tab.filter_input = expr;
                    tab.apply_filter_input();
                    cx.notify();
                });
            }
            InputEvent::PressEnter { .. } => {
                let expr = state.read(cx).value().to_string();
                self.store.update(cx, |s, cx| {
                    let tab = s.active_tab_mut();
                    tab.filter_input = expr;
                    tab.apply_filter_input();
                    cx.notify();
                });
            }
        }
    }
}

impl Render for FilterBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (sync_rev, target_text, filter_error, active_preset, filter_mode, visible_rows) = {
            let store = self.store.read(cx);
            let tab = store.active_tab();
            (
                store.filter_sync_rev,
                tab.filter_input.clone(),
                tab.filter_error.clone(),
                tab.filter_preset,
                tab.filter_mode,
                tab.visible_frame_ids.len(),
            )
        };

        if sync_rev != self.last_sync_rev {
            self.last_sync_rev = sync_rev;
            let current_val = self.filter_input.read(cx).value().to_string();
            if current_val != target_text {
                self.filter_input.update(cx, |input, cx| {
                    input.set_value(target_text.clone(), window, cx);
                });
            }
        }

        let presets = [
            ("All", FilterPreset::None),
            ("Keyframes", FilterPreset::Keyframes),
            ("Errors", FilterPreset::Errors),
            ("Video", FilterPreset::VideoOnly),
            ("CTS != 0", FilterPreset::NonZeroCts),
        ];

        let store_mode = self.store.clone();

        div()
            .h(px(36.))
            .w_full()
            .px_3()
            .bg(colors::bg_surface())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(colors::text_muted()).child("Filter:"))
                    .child(
                        div()
                            .w(px(360.))
                            .child(Input::new(&self.filter_input).xsmall().cleanable(true)),
                    )
                    .when_some(filter_error, |el, err| {
                        el.child(StatusBadge::new(err).danger())
                    })
                    .children(
                        presets
                            .into_iter()
                            .enumerate()
                            .map(|(idx, (name, preset))| {
                                let active = active_preset == preset && !target_text.is_empty();
                                let store_preset = self.store.clone();
                                let btn = Button::new(("preset-chip", idx))
                                    .label(name)
                                    .xsmall()
                                    .on_click(move |_ev, _w, cx| {
                                        store_preset.update(cx, |s, cx| {
                                            s.active_tab_mut().set_filter_preset(preset);
                                            s.bump_filter_sync();
                                            cx.notify();
                                        });
                                    });
                                if active { btn.primary() } else { btn.outline() }
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("filter-mode-btn")
                            .label(match filter_mode {
                                FilterMode::Filter => "Action: Filter (Hide)",
                                FilterMode::Highlight => "Action: Highlight (Dim)",
                            })
                            .xsmall()
                            .outline()
                            .on_click(move |_ev, _w, cx| {
                                store_mode.update(cx, |s, cx| {
                                    s.active_tab_mut().toggle_filter_mode();
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        div()
                            .text_color(colors::text_muted())
                            .child(format!("Rows: {visible_rows}")),
                    ),
            )
    }
}
