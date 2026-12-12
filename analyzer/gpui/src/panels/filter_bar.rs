use analyzer_app::{AppCommand, FilterPreset};
use analyzer_core::{EntityAnchor, FieldRegistry, FilterMode, TrackKind};
use gpui::{
    AppContext as _, Context, Entity, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Render, Styled, Subscription, Window, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    separator::Separator,
};

use crate::{
    actions::ToggleFilterMode, components::StatusBadge, stores::AppServices, theme::colors,
};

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
            store.active_tab().filter.filter_input.clone()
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
                store.active_tab().filter.filter_input.clone(),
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
            track_specs,
        ) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            let track_specs: Vec<_> = tab
                .session
                .tracks
                .iter()
                .map(|t| {
                    let prefix = match t.kind {
                        TrackKind::Video => "V",
                        TrackKind::Audio => "A",
                        TrackKind::Script => "M",
                        TrackKind::Signaling => "S",
                    };
                    let extra = match (t.width, t.height, t.sample_rate) {
                        (Some(w), Some(h), _) => format!(" {w}×{h}"),
                        (_, _, Some(sr)) => format!(" {}k", sr / 1000),
                        _ => String::new(),
                    };
                    let label = format!("{prefix}#{} {}{extra}", t.id.0, t.codec.short_name());
                    let is_visible = !tab.filter.hidden_tracks.contains(&t.id);
                    (t.id, t.kind, label, is_visible)
                })
                .collect();
            (
                store.engine.filter_sync_rev,
                tab.filter.filter_input.clone(),
                tab.filter.filter_error.clone(),
                tab.filter.filter_preset,
                tab.filter.filter_mode,
                tab.filter.visible_frame_ids.len(),
                tab.filter.filter_matches.len(),
                tab.filter.filter_match_cursor,
                store.engine.editing_input,
                track_specs,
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
        let svc_preset_menu = self.services.clone();
        let svc_mode_filter = self.services.clone();
        let svc_mode_highlight = self.services.clone();

        let preset_active = active_preset != FilterPreset::None && !target_text.is_empty();
        let preset_btn_label = if preset_active {
            presets
                .iter()
                .find(|(_, p)| *p == active_preset)
                .map(|(name, _)| *name)
                .unwrap_or("Presets")
        } else {
            "Presets"
        };

        let match_label = match match_cursor {
            Some(idx) if match_count > 0 => format!("{}/{match_count}", idx + 1),
            _ => format!("{match_count} matches"),
        };

        let has_tracks = !track_specs.is_empty();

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
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(has_tracks, |el| {
                        el.child(
                            div().flex_none().flex().items_center().gap_1().children(
                                track_specs
                                    .into_iter()
                                    .map(|(tid, kind, label, is_visible)| {
                                        let svc_toggle = self.services.clone();
                                        let svc_ctx = self.services.clone();
                                        let svc_cfg = self.services.clone();
                                        let icon = match kind {
                                            TrackKind::Video => IconName::Video,
                                            TrackKind::Audio => IconName::AudioLines,
                                            TrackKind::Script | TrackKind::Signaling => {
                                                IconName::Layers
                                            }
                                        };
                                        let btn = Button::new(("filter-track", tid.0 as usize))
                                            .icon(icon)
                                            .label(label)
                                            .selected(is_visible)
                                            .tooltip(
                                                "Click to show/hide track · Right-click for config",
                                            )
                                            .xsmall()
                                            .on_click(move |_ev, window, cx| {
                                                svc_toggle.dispatch(
                                                    AppCommand::ToggleTrackFilter(tid),
                                                    Some(window),
                                                    cx,
                                                );
                                            });
                                        let styled_btn = if is_visible {
                                            btn.outline()
                                        } else {
                                            btn.ghost()
                                        };
                                        div()
                                            .id(("track-chip-ctx", tid.0 as usize))
                                            .when(!is_visible, |d| d.opacity(0.38))
                                            .child(styled_btn)
                                            .context_menu(move |menu, _w, _cx| {
                                                let s1 = svc_ctx.clone();
                                                let s2 = svc_cfg.clone();
                                                let toggle_lbl = if is_visible {
                                                    "Hide Track"
                                                } else {
                                                    "Show Track"
                                                };
                                                menu.item(PopupMenuItem::new(toggle_lbl).on_click(
                                                    move |_, w, cx| {
                                                        s1.dispatch(
                                                            AppCommand::ToggleTrackFilter(tid),
                                                            Some(w),
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .item(
                                                    PopupMenuItem::new("Inspect Track Config")
                                                        .on_click(move |_, w, cx| {
                                                            s2.dispatch(
                                                                AppCommand::SelectAnchor(
                                                                    EntityAnchor::TrackConfig(tid),
                                                                ),
                                                                Some(w),
                                                                cx,
                                                            );
                                                        }),
                                                )
                                            })
                                    }),
                            ),
                        )
                        .child(Separator::vertical().h(px(14.)))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Search)
                                    .xsmall()
                                    .text_color(colors::text_muted()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.filter_input).xsmall().cleanable(true)),
                            )
                            .child({
                                let btn = Button::new("filter-presets-btn")
                                    .icon(IconName::Funnel)
                                    .label(preset_btn_label)
                                    .dropdown_caret(true)
                                    .xsmall()
                                    .tooltip("Quick filter presets");
                                let btn = if preset_active {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                };
                                btn.dropdown_menu(move |mut menu, _w, _cx| {
                                    for (name, preset) in presets {
                                        let svc = svc_preset_menu.clone();
                                        let is_checked = if preset == FilterPreset::None {
                                            target_text.is_empty()
                                        } else {
                                            active_preset == preset && !target_text.is_empty()
                                        };
                                        menu = menu.item(
                                            PopupMenuItem::new(name).checked(is_checked).on_click(
                                                move |_, w, cx| {
                                                    svc.dispatch(
                                                        AppCommand::ApplyFilterPreset(preset),
                                                        Some(w),
                                                        cx,
                                                    );
                                                },
                                            ),
                                        );
                                    }
                                    menu
                                })
                            })
                            .when_some(filter_error, |el, err| {
                                el.child(StatusBadge::new(err).danger())
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(colors::text_secondary())
                                    .child(match_label),
                            )
                            .child(
                                ButtonGroup::new("match-nav")
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .child(
                                        Button::new("match-prev-btn")
                                            .icon(IconName::ChevronUp)
                                            .tooltip("Previous match")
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
                                        Button::new("match-next-btn")
                                            .icon(IconName::ChevronDown)
                                            .tooltip("Next match")
                                            .disabled(match_count == 0)
                                            .on_click(move |_ev, window, cx| {
                                                svc_next_match.dispatch(
                                                    AppCommand::StepFilterMatch { forward: true },
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    ),
                            )
                            .child(Separator::vertical().h(px(14.)))
                            .child(
                                ButtonGroup::new("filter-mode-group")
                                    .xsmall()
                                    .child({
                                        let is_sel = filter_mode == FilterMode::Filter;
                                        let btn = Button::new("fm-filter")
                                            .label("Filter")
                                            .selected(is_sel)
                                            .tooltip_with_action(
                                                "Hide non-matching rows",
                                                &ToggleFilterMode,
                                                Some("AnalyzerWorkbench"),
                                            )
                                            .on_click(move |_ev, window, cx| {
                                                if filter_mode != FilterMode::Filter {
                                                    svc_mode_filter.dispatch(
                                                        AppCommand::ToggleFilterMode,
                                                        Some(window),
                                                        cx,
                                                    );
                                                }
                                            });
                                        if is_sel { btn.primary() } else { btn.outline() }
                                    })
                                    .child({
                                        let is_sel = filter_mode == FilterMode::Highlight;
                                        let btn = Button::new("fm-highlight")
                                            .label("Highlight")
                                            .selected(is_sel)
                                            .tooltip_with_action(
                                                "Dim non-matching rows",
                                                &ToggleFilterMode,
                                                Some("AnalyzerWorkbench"),
                                            )
                                            .on_click(move |_ev, window, cx| {
                                                if filter_mode != FilterMode::Highlight {
                                                    svc_mode_highlight.dispatch(
                                                        AppCommand::ToggleFilterMode,
                                                        Some(window),
                                                        cx,
                                                    );
                                                }
                                            });
                                        if is_sel { btn.primary() } else { btn.outline() }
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
