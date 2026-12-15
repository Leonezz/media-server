use analyzer_app::{AppCommand, FilterPreset};
use analyzer_core::{EntityAnchor, FieldRegistry, FilterMode, TrackKind};
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement, IntoElement,
    ParentElement, Render, StatefulInteractiveElement as _, Styled, Subscription, Window,
    assets::IconName, div, prelude::FluentBuilder, px, relative,
};
use gpui_kit::component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    input::{IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    separator::Separator,
};

use crate::{actions::ToggleFilterMode, design::colors, stores::AppServices};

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
                .placeholder("Filter frames (⌘F)  ·  frame.type == \"key\"")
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

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.filter_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    fn current_suggestions(target_text: &str) -> Vec<analyzer_core::FieldSuggestion> {
        if target_text.trim().is_empty() {
            return Vec::new();
        }
        FieldRegistry::builtin()
            .suggest(target_text)
            .into_iter()
            .filter(|s| s.insert_text.trim() != target_text.trim())
            .take(4)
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
            input.focus(window, cx);
        });
        self.services
            .dispatch(AppCommand::SetFilterInput(insert_text), Some(window), cx);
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
                let filter = &self.services.engine.read(cx).active_tab().filter;
                if expr != filter.filter_input {
                    self.services
                        .dispatch(AppCommand::SetFilterInput(expr), Some(window), cx);
                }
            }
            InputEvent::PressEnter { secondary, shift } => {
                let filter = &self.services.engine.read(cx).active_tab().filter;
                if !secondary && filter.has_active_query() && !filter.filter_matches.is_empty() {
                    self.services.dispatch(
                        AppCommand::StepFilterMatch { forward: !shift },
                        Some(window),
                        cx,
                    );
                }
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
            active_query,
            match_count,
            match_cursor,
            can_reset,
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
                tab.filter.has_active_query(),
                tab.filter.filter_matches.len(),
                tab.filter.filter_match_cursor,
                !tab.filter.filter_input.is_empty()
                    || !tab.filter.hidden_tracks.is_empty()
                    || !tab.filter.quick_filter.is_empty(),
                track_specs,
            )
        };

        if sync_rev != self.last_sync_rev {
            self.last_sync_rev = sync_rev;
            self.selected_suggestion = 0;
            let current_val = self.filter_input.read(cx).value().to_string();
            if current_val != target_text {
                self.filter_input.update(cx, |input, cx| {
                    input.set_value(target_text.clone(), window, cx);
                });
            }
        }

        let presets = [
            ("Keyframes", FilterPreset::Keyframes),
            ("Errors", FilterPreset::Errors),
            ("Video", FilterPreset::VideoOnly),
            ("CTS != 0", FilterPreset::NonZeroCts),
        ];

        let editing = self.is_focused(window, cx);
        let suggestions = if editing {
            Self::current_suggestions(&target_text)
        } else {
            Vec::new()
        };
        let count = suggestions.len();
        self.selected_suggestion = self.selected_suggestion.min(count.saturating_sub(1));
        let active_sug_idx = self.selected_suggestion;
        let completion = suggestions
            .get(active_sug_idx)
            .map(|s| s.insert_text.clone());
        let has_text = !target_text.is_empty();

        let svc_prev_match = self.services.clone();
        let svc_next_match = self.services.clone();
        let svc_preset_menu = self.services.clone();
        let svc_mode_filter = self.services.clone();
        let svc_mode_highlight = self.services.clone();

        let preset_active = active_preset != FilterPreset::None && has_text;
        let preset_btn_label = if preset_active {
            presets
                .iter()
                .find(|(_, p)| *p == active_preset)
                .map(|(name, _)| *name)
                .unwrap_or("Presets")
        } else {
            "Presets"
        };

        let match_label = match (match_count, match_cursor) {
            (0, _) => "No matches".to_owned(),
            (_, Some(idx)) => format!("{}/{match_count}", idx + 1),
            (1, None) => "1 match".to_owned(),
            _ => format!("{match_count} matches"),
        };

        let has_tracks = !track_specs.is_empty();

        div()
            .w_full()
            // Input actions run before raw key listeners. Leave Shift+Tab and
            // ordinary Tab with no completion to the native focus traversal.
            .when_some(completion, |el, text| {
                el.capture_action(cx.listener(move |this, _: &MoveDown, _, cx| {
                    this.selected_suggestion = (this.selected_suggestion + 1) % count;
                    cx.stop_propagation();
                    cx.notify();
                }))
                .capture_action(cx.listener(move |this, _: &MoveUp, _, cx| {
                    this.selected_suggestion = (this.selected_suggestion + count - 1) % count;
                    cx.stop_propagation();
                    cx.notify();
                }))
                .capture_action(cx.listener(
                    move |this, _: &IndentInline, window, cx| {
                        this.accept_suggestion(text.clone(), window, cx);
                        cx.stop_propagation();
                    },
                ))
            })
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
                            div()
                                .id("filter-tracks")
                                .max_w(relative(0.42))
                                .overflow_x_scroll()
                                .flex()
                                .items_center()
                                .gap_1()
                                .children(track_specs.into_iter().map(
                                    |(tid, kind, label, is_visible)| {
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
                                            .accessibility_label(format!("{label} · track visibility"))
                                            .label(label)
                                            .selected(is_visible)
                                            .toggled(is_visible)
                                            .tooltip(if is_visible {
                                                "Hide this track in the list and timeline · Right-click for config"
                                            } else {
                                                "Show this track in the list and timeline · Right-click for config"
                                            })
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
                                            .flex_none()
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
                                                                AppCommand::OpenInView {
                                                                    view: analyzer_app::AnalysisView::Bitstream,
                                                                    anchor: EntityAnchor::TrackConfig(tid),
                                                                },
                                                                Some(w),
                                                                cx,
                                                            );
                                                        }),
                                                )
                                            })
                                    },
                                )),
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
                                    .tooltip("Filter presets and reset options");
                                let btn = if preset_active {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                };
                                btn.dropdown_menu(move |mut menu, _w, _cx| {
                                    for (name, preset) in presets {
                                        let svc = svc_preset_menu.clone();
                                        let is_checked = active_preset == preset && has_text;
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
                                    let clear = svc_preset_menu.clone();
                                    let reset = svc_preset_menu.clone();
                                    menu.separator()
                                        .item(
                                            PopupMenuItem::new("Clear query")
                                                .disabled(!has_text)
                                                .on_click(move |_, w, cx| {
                                                    clear.dispatch(
                                                        AppCommand::ApplyFilterPreset(
                                                            FilterPreset::None,
                                                        ),
                                                        Some(w),
                                                        cx,
                                                    );
                                                }),
                                        )
                                        .item(
                                            PopupMenuItem::new("Reset all filters")
                                                .disabled(!can_reset)
                                                .on_click(move |_, w, cx| {
                                                    reset.dispatch(
                                                        AppCommand::ClearFilter,
                                                        Some(w),
                                                        cx,
                                                    );
                                                }),
                                        )
                                })
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(active_query, |el| {
                                el.child(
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
                                                .tooltip("Previous match (Shift+Enter)")
                                                .disabled(match_count == 0)
                                                .on_click(move |_ev, window, cx| {
                                                    svc_prev_match.dispatch(
                                                        AppCommand::StepFilterMatch {
                                                            forward: false,
                                                        },
                                                        Some(window),
                                                        cx,
                                                    );
                                                }),
                                        )
                                        .child(
                                            Button::new("match-next-btn")
                                                .icon(IconName::ChevronDown)
                                                .tooltip("Next match (Enter)")
                                                .disabled(match_count == 0)
                                                .on_click(move |_ev, window, cx| {
                                                    svc_next_match.dispatch(
                                                        AppCommand::StepFilterMatch {
                                                            forward: true,
                                                        },
                                                        Some(window),
                                                        cx,
                                                    );
                                                }),
                                        ),
                                )
                                .child(Separator::vertical().h(px(14.)))
                            })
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
                            ),
                    ),
            )
            .when(editing || filter_error.is_some(), |el| {
                let (hint, color) = match filter_error {
                    Some(error) => (
                        format!("Showing previous results · {error}"),
                        colors::danger(),
                    ),
                    None if active_query && match_count > 0 => (
                        "Enter for next · Shift+Enter for previous · Esc to exit".into(),
                        colors::text_muted(),
                    ),
                    None => (
                        "Type a field or choose a preset · Esc to exit".into(),
                        colors::text_muted(),
                    ),
                };
                el.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_1()
                        .overflow_hidden()
                        .when(count > 0, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_color(colors::text_muted())
                                    .child("↑↓ to select · Tab to complete"),
                            )
                        })
                        .children(suggestions.into_iter().enumerate().map(|(i, sug)| {
                            let btn = Button::new(("field-sug", i))
                                .label(sug.key)
                                .tooltip(format!("{} · {}", sug.description, sug.insert_text))
                                .xsmall()
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    this.accept_suggestion(sug.insert_text.clone(), window, cx);
                                }));
                            if i == active_sug_idx {
                                btn.primary()
                            } else {
                                btn.ghost()
                            }
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color)
                                .child(hint),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::FilterBar;

    #[test]
    fn completion_only_offers_changes_to_nonempty_queries() {
        assert!(FilterBar::current_suggestions("   ").is_empty());
        assert!(FilterBar::current_suggestions(r#"frame.type == "key""#).is_empty());
        let values = FilterBar::current_suggestions("frame.type == ");
        assert_eq!(values[0].insert_text, r#"frame.type == "key""#);
    }
}
