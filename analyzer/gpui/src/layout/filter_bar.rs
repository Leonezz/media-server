use analyzer_app::{AppCommand, FilterPreset, FilterState, SessionState};
use analyzer_core::{EntityAnchor, FieldRegistry, FilterMode, MediaTrack, TrackKind};
use gpui::{
    App, AppContext as _, Context, Div, Entity, Focusable as _, InteractiveElement, IntoElement,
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

use crate::{
    components::segmented,
    design::{colors, metrics},
    stores::AppServices,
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
                .placeholder("筛选记录 (⌘F)  ·  frame.type == \"key\"")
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

impl FilterBar {
    fn track(&self, track: &MediaTrack, visible: bool) -> impl IntoElement + use<> {
        let id = track.id;
        let (prefix, icon) = match track.kind {
            TrackKind::Video => ("V", IconName::Video),
            TrackKind::Audio => ("A", IconName::AudioLines),
            TrackKind::Script => ("M", IconName::Layers),
            TrackKind::Signaling => ("S", IconName::Layers),
        };
        let detail = match (track.width, track.height, track.sample_rate) {
            (Some(w), Some(h), _) => format!(" {w}×{h}"),
            (_, _, Some(rate)) => format!(" {rate} Hz"),
            _ => String::new(),
        };
        let label = format!("{prefix}#{} {}{detail}", id.0, track.codec.short_name());
        let toggle = self.services.clone();
        let services = self.services.clone();
        let button = Button::new(("filter-track", id.0 as usize))
            .xsmall()
            .icon(icon)
            .accessibility_label(format!("{label} · 轨道可见性"))
            .label(label)
            .selected(visible)
            .toggled(visible)
            .tooltip(if visible {
                "在列表和时间轴隐藏该轨道 · 右键查看配置"
            } else {
                "在列表和时间轴显示该轨道 · 右键查看配置"
            })
            .on_click(move |_, w, cx| {
                toggle.dispatch(AppCommand::ToggleTrackFilter(id), Some(w), cx)
            });
        div()
            .id(("track-chip-ctx", id.0 as usize))
            .flex_none()
            .child(if visible {
                button.outline()
            } else {
                button.ghost().text_color(colors::text_muted())
            })
            .context_menu(move |menu, _, _| {
                let change = services.clone();
                let inspect = services.clone();
                let toggle = if visible {
                    "隐藏轨道"
                } else {
                    "显示轨道"
                };
                menu.item(PopupMenuItem::new(toggle).on_click(move |_, w, cx| {
                    change.dispatch(AppCommand::ToggleTrackFilter(id), Some(w), cx);
                }))
                .item(
                    PopupMenuItem::new("查看轨道配置").on_click(move |_, w, cx| {
                        inspect.dispatch(
                            AppCommand::OpenInView {
                                view: analyzer_app::AnalysisView::Bitstream,
                                anchor: EntityAnchor::TrackConfig(id),
                            },
                            Some(w),
                            cx,
                        );
                    }),
                )
            })
    }

    fn presets(&self, filter: &FilterState) -> impl IntoElement + use<> {
        let presets = [
            ("关键帧", FilterPreset::Keyframes),
            ("错误", FilterPreset::Errors),
            ("视频", FilterPreset::VideoOnly),
            ("CTS != 0", FilterPreset::NonZeroCts),
        ];
        let has_text = !filter.filter_input.is_empty();
        let can_reset =
            has_text || !filter.hidden_tracks.is_empty() || !filter.quick_filter.is_empty();
        let active = filter.filter_preset;
        let label = presets
            .iter()
            .find(|(_, value)| *value == active && has_text)
            .map(|(name, _)| *name);
        let services = self.services.clone();
        let button = Button::new("filter-presets-btn")
            .icon(IconName::Funnel)
            .label(label.unwrap_or("预设"))
            .dropdown_caret(true)
            .xsmall()
            .tooltip("应用预设或重置筛选");
        let button = if label.is_some() {
            button.primary()
        } else {
            button.outline()
        };
        button.dropdown_menu(move |mut menu, _, _| {
            for (name, preset) in presets {
                let svc = services.clone();
                menu = menu.item(
                    PopupMenuItem::new(name)
                        .checked(has_text && active == preset)
                        .on_click(move |_, w, cx| {
                            svc.dispatch(AppCommand::ApplyFilterPreset(preset), Some(w), cx)
                        }),
                );
            }
            let clear = services.clone();
            let reset = services.clone();
            menu.separator()
                .item(
                    PopupMenuItem::new("清空表达式")
                        .disabled(!has_text)
                        .on_click(move |_, w, cx| {
                            clear.dispatch(
                                AppCommand::ApplyFilterPreset(FilterPreset::None),
                                Some(w),
                                cx,
                            );
                        }),
                )
                .item(
                    PopupMenuItem::new("重置全部筛选")
                        .disabled(!can_reset)
                        .on_click(move |_, w, cx| {
                            reset.dispatch(AppCommand::ClearFilter, Some(w), cx);
                        }),
                )
        })
    }

    fn match_controls(&self, filter: &FilterState) -> Div {
        let count = filter.filter_matches.len();
        let mode = filter.filter_mode;
        let step = |forward| {
            let svc = self.services.clone();
            let (id, icon, name, hint) = if forward {
                (
                    "match-next-btn",
                    IconName::ChevronDown,
                    "下一匹配项",
                    "下一项 · Enter",
                )
            } else {
                (
                    "match-prev-btn",
                    IconName::ChevronUp,
                    "上一匹配项",
                    "上一项 · Shift+Enter",
                )
            };
            Button::new(id)
                .icon(icon)
                .accessibility_label(name)
                .tooltip(hint)
                .disabled(count == 0)
                .on_click(move |_, w, cx| {
                    svc.dispatch(AppCommand::StepFilterMatch { forward }, Some(w), cx)
                })
        };
        let svc = self.services.clone();
        let mode_control = segmented(
            "filter-mode",
            "不匹配的记录",
            mode,
            &[
                ("隐藏", FilterMode::Filter),
                ("淡化", FilterMode::Highlight),
            ],
            move |value, w, cx| {
                if value != mode {
                    svc.dispatch(AppCommand::ToggleFilterMode, Some(w), cx);
                }
            },
        );
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .text_color(colors::text_secondary())
            .when(filter.has_active_query(), |el| {
                let label = match (count, filter.filter_match_cursor) {
                    (0, _) => "没有匹配项".to_owned(),
                    (_, Some(i)) => format!("{}/{count}", i + 1),
                    _ => format!("{count} 条"),
                };
                el.child(label)
                    .child(
                        ButtonGroup::new("match-nav")
                            .xsmall()
                            .ghost()
                            .compact()
                            .child(step(false))
                            .child(step(true)),
                    )
                    .child(Separator::vertical().h(px(14.)))
            })
            .child("未匹配")
            .child(mode_control)
    }

    fn controls(&self, tab: &SessionState, window: &Window) -> Div {
        let width = window.viewport_size().width;
        let scale = crate::design::current().text_size.factor();
        // Keep expression and results together. Move the track strip to
        // its own line before a large font can squeeze the editable area.
        let separate = width < px(1020. * scale);
        let filter = &tab.filter;
        let search = div()
            .flex_1()
            .min_w(px(300. * scale).min((width - px(32.)).max(px(0.))))
            .flex()
            .items_center()
            .gap_1()
            .child(
                Icon::new(IconName::Search)
                    .xsmall()
                    .text_color(colors::text_muted()),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.filter_input)
                        .aria_label("筛选媒体记录")
                        .small()
                        .cleanable(true),
                ),
            )
            .child(self.presets(filter));
        div()
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .when(!tab.session.tracks.is_empty(), |el| {
                let tracks =
                    div()
                        .id("filter-tracks")
                        .flex_none()
                        .when(separate, |d| d.w_full())
                        .when(!separate, |d| d.max_w(relative(0.40)))
                        .overflow_x_scroll()
                        .flex()
                        .items_center()
                        .gap_1()
                        .children(tab.session.tracks.iter().map(|track| {
                            self.track(track, !filter.hidden_tracks.contains(&track.id))
                        }));
                el.child(tracks)
                    .when(!separate, |d| d.child(Separator::vertical().h(px(14.))))
            })
            .child(search)
            .child(self.match_controls(filter))
    }
}

impl Render for FilterBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let sync_rev = store.engine.filter_sync_rev;
        let filter = &store.active_tab().filter;
        let target_text = filter.filter_input.clone();
        let filter_error = filter.filter_error.clone();
        let has_matches = filter.has_active_query() && !filter.filter_matches.is_empty();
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
            .text_size(metrics().small)
            .child(self.controls(self.services.engine.read(cx).active_tab(), window))
            .when(editing || filter_error.is_some(), |el| {
                let (hint, color) = match filter_error {
                    Some(error) => (
                        format!("表达式无效，保留上次结果 · {error}"),
                        colors::danger(),
                    ),
                    None if has_matches => (
                        "Enter 下一项 · Shift+Enter 上一项 · Esc 退出输入".into(),
                        colors::text_muted(),
                    ),
                    None => (
                        "输入字段或选择预设 · Esc 退出输入".into(),
                        colors::text_muted(),
                    ),
                };
                el.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_1()
                        .id("filter-suggestions")
                        .overflow_x_scroll()
                        .when(count > 0, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_color(colors::text_muted())
                                    .child("↑ ↓ 选择 · Tab 补全"),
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
