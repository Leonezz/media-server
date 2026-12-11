use analyzer_app::{AppCommand, FilterPreset};
use analyzer_core::{FieldRegistry, FilterMode};
use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::FluentBuilder, px,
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

        // Query built-in FieldRegistry for inline completion suggestions when editing
        let suggestions: Vec<_> = if editing_input || filter_error.is_some() {
            let last_token = target_text.split_whitespace().last().unwrap_or("");
            FieldRegistry::builtin()
                .suggest(last_token)
                .into_iter()
                .take(4)
                .collect()
        } else {
            Vec::new()
        };

        let svc_prev_match = self.services.clone();
        let svc_next_match = self.services.clone();
        let svc_mode = self.services.clone();

        let match_label = match match_cursor {
            Some(idx) if match_count > 0 => format!("Match {}/{match_count}", idx + 1),
            _ => format!("Matches {match_count}"),
        };

        div()
            .w_full()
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
                                .child("Fields (FieldRegistry):"),
                        )
                        .children(suggestions.into_iter().enumerate().map(|(i, sug)| {
                            let example = sug.example.clone();
                            let svc = self.services.clone();
                            let input_ent = self.filter_input.clone();
                            Button::new(("field-sug", i))
                                .label(format!("{} · e.g. {}", sug.key, sug.example))
                                .xsmall()
                                .ghost()
                                .on_click(move |_ev, window, cx| {
                                    let val = example.clone();
                                    input_ent.update(cx, |input, cx| {
                                        input.set_value(val.clone(), window, cx);
                                    });
                                    svc.dispatch(AppCommand::SetFilterInput(val), Some(window), cx);
                                })
                        })),
                )
            })
    }
}
