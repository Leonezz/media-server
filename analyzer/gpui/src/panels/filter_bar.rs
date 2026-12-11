use analyzer_app::{AppCommand, FilterPreset};
use analyzer_core::{FieldRegistry, FilterMode};
use gpui::{
    AppContext as _, Context, Entity, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Render, Styled, Subscription, Window, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::{components::StatusBadge, stores::AppServices, theme::colors};

pub struct FilterBar {
    services: AppServices,
    filter_input: Entity<InputState>,
    last_sync_rev: u64,
    selected_suggestion: usize,
    _subscriptions: Vec<Subscription>,
}

impl FilterBar {
    pub fn new(services: AppServices, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_value = {
            let store = services.engine.read(cx);
            store.active_tab().filter_input.clone()
        };
        let last_sync_rev = services.engine.read(cx).engine.filter_sync_rev;

        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Press / to filter (e.g. frame.type == \"key\" && !frame.corrupted)")
                .default_value(initial_value)
        });

        let sub_store = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_input = cx.subscribe_in(&filter_input, window, Self::on_input_event);

        Self {
            services,
            filter_input,
            last_sync_rev,
            selected_suggestion: 0,
            _subscriptions: vec![sub_store, sub_input],
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    fn current_suggestions(target_text: &str) -> Vec<analyzer_core::FieldSuggestion> {
        FieldRegistry::builtin()
            .suggest(target_text)
            .into_iter()
            .take(5)
            .collect()
    }

    fn accept_suggestion(
        &mut self,
        insert_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_suggestion = 0;
        self.filter_input.update(cx, |input, cx| {
            input.set_value(insert_text.clone(), window, cx);
        });
        self.services
            .dispatch(AppCommand::SetFilterInput(insert_text), Some(window), cx);
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (editing, target_text) = {
            let store = self.services.engine.read(cx);
            (
                store.engine.editing_input,
                store.active_tab().filter_input.clone(),
            )
        };
        if !editing {
            return;
        }
        let suggestions = Self::current_suggestions(&target_text);
        if suggestions.is_empty() {
            return;
        }
        match ev.keystroke.key.as_str() {
            "down" => {
                self.selected_suggestion = (self.selected_suggestion + 1) % suggestions.len();
                cx.stop_propagation();
                cx.notify();
            }
            "up" => {
                self.selected_suggestion = if self.selected_suggestion == 0 {
                    suggestions.len() - 1
                } else {
                    self.selected_suggestion - 1
                };
                cx.stop_propagation();
                cx.notify();
            }
            "tab" => {
                let idx = self.selected_suggestion.min(suggestions.len() - 1);
                let text = suggestions[idx].insert_text.clone();
                self.accept_suggestion(text, window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn on_input_event(
        &mut self,
        state: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Focus => {
                self.services
                    .dispatch(AppCommand::SetEditingInput(true), Some(window), cx);
            }
            InputEvent::Blur => {
                self.services
                    .dispatch(AppCommand::SetEditingInput(false), Some(window), cx);
            }
            InputEvent::Change => {
                self.selected_suggestion = 0;
                let expr = state.read(cx).value().to_string();
                self.services
                    .dispatch(AppCommand::SetFilterInput(expr), Some(window), cx);
            }
            InputEvent::PressEnter { .. } => {
                let expr = state.read(cx).value().to_string();
                self.services
                    .dispatch(AppCommand::SetFilterInput(expr), Some(window), cx);
            }
        }
    }
}

impl Render for FilterBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            sync_rev,
            target_text,
            filter_error,
            active_preset,
            filter_mode,
            visible_rows,
            match_count,
            match_cursor,
            editing_input,
        ) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            (
                store.engine.filter_sync_rev,
                tab.filter_input.clone(),
                tab.filter_error.clone(),
                tab.filter_preset,
                tab.filter_mode,
                tab.visible_frame_ids.len(),
                tab.filter_matches.len(),
                tab.filter_match_cursor,
                store.engine.editing_input,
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

        // Query built-in FieldRegistry for inline field & enum value suggestions when editing
        let suggestions: Vec<_> = if editing_input || filter_error.is_some() {
            Self::current_suggestions(&target_text)
        } else {
            Vec::new()
        };
        let active_sug_idx = if suggestions.is_empty() {
            0
        } else {
            self.selected_suggestion.min(suggestions.len() - 1)
        };
        self.selected_suggestion = active_sug_idx;

        let svc_prev_match = self.services.clone();
        let svc_next_match = self.services.clone();
        let svc_mode = self.services.clone();

        let match_label = match match_cursor {
            Some(idx) if match_count > 0 => format!("Match {}/{match_count}", idx + 1),
            _ => format!("Matches {match_count}"),
        };

        div()
            .w_full()
            .capture_key_down(cx.listener(Self::on_key_down))
            .px_3()
            .py(px(5.))
            .bg(colors::bg_surface())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(colors::text_muted()).child("Filter:"))
                            .child(
                                div()
                                    .w(px(330.))
                                    .child(Input::new(&self.filter_input).xsmall().cleanable(true)),
                            )
                            .when_some(filter_error, |el, err| {
                                el.child(StatusBadge::new(err).danger())
                            })
                            .children(presets.into_iter().enumerate().map(
                                |(idx, (name, preset))| {
                                    let active = active_preset == preset && !target_text.is_empty();
                                    let svc = self.services.clone();
                                    let btn = Button::new(("preset-chip", idx))
                                        .label(name)
                                        .xsmall()
                                        .on_click(move |_ev, window, cx| {
                                            svc.dispatch(
                                                AppCommand::ApplyFilterPreset(preset),
                                                Some(window),
                                                cx,
                                            );
                                        });
                                    if active { btn.primary() } else { btn.outline() }
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("match-prev-btn")
                                    .label("▲")
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .disabled(match_count == 0)
                                    .on_click(move |_ev, window, cx| {
                                        svc_prev_match.dispatch(
                                            AppCommand::StepFilterMatch { forward: false },
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                div()
                                    .text_color(colors::text_secondary())
                                    .child(match_label),
                            )
                            .child(
                                Button::new("match-next-btn")
                                    .label("▼")
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .disabled(match_count == 0)
                                    .on_click(move |_ev, window, cx| {
                                        svc_next_match.dispatch(
                                            AppCommand::StepFilterMatch { forward: true },
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("filter-mode-btn")
                                    .label(match filter_mode {
                                        FilterMode::Filter => "Action: Filter (Hide)",
                                        FilterMode::Highlight => "Action: Highlight (Dim)",
                                    })
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_mode.dispatch(
                                            AppCommand::ToggleFilterMode,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                div()
                                    .text_color(colors::text_muted())
                                    .child(format!("Rows: {visible_rows}")),
                            ),
                    ),
            )
            .when(!suggestions.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            div()
                                .text_color(colors::text_muted())
                                .child("Autocomplete (Tab · ↑↓):"),
                        )
                        .children(suggestions.into_iter().enumerate().map(|(i, sug)| {
                            let is_active = i == active_sug_idx;
                            let insert_text = sug.insert_text.clone();
                            let svc = self.services.clone();
                            let input_ent = self.filter_input.clone();
                            let btn = Button::new(("field-sug", i))
                                .label(format!("{} ({})", sug.key, sug.description))
                                .xsmall()
                                .on_click(move |_ev, window, cx| {
                                    let val = insert_text.clone();
                                    input_ent.update(cx, |input, cx| {
                                        input.set_value(val.clone(), window, cx);
                                    });
                                    svc.dispatch(AppCommand::SetFilterInput(val), Some(window), cx);
                                });
                            if is_active {
                                btn.primary()
                            } else {
                                btn.ghost()
                            }
                        })),
                )
            })
    }
}
