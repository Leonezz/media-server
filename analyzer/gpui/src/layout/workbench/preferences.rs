use std::{borrow::Cow, cell::Cell, rc::Rc};

use super::{AnalyzerWorkbench, LayoutPreferences, SystemStatus};
use crate::{
    actions::*,
    components::{
        action, appearance_picker, brand, heading, keycap, primary, segmented, toggle, tool,
    },
    design::{self, colors, layout::Panels, metrics},
    platform::{preferences::DesktopSettings, update},
};
use analyzer_app::AnalysisView;
use gpui::{
    Action, App, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window,
    assets::IconName, div, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, WindowExt as _, switch::Switch};
use rust_i18n::t;

impl AnalyzerWorkbench {
    pub(super) fn open_keyboard(&self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        // Read the bindings while the workbench is still focused, before
        // the dialog enters an editing key context.
        let hint = |action: &dyn Action| window.keystroke_text_for(action, cx);
        let single_keys = cx.global::<DesktopSettings>().single_keys;
        let mut groups = vec![
            (
                t!("prefs_navigate"),
                vec![
                    (t!("prefs_switch"), hint(&NextRegion)),
                    (t!("prefs_previous"), hint(&PrevRegion)),
                    (
                        t!("prefs_history"),
                        format!("{}  /  {}", hint(&HistoryBack), hint(&HistoryForward)),
                    ),
                    (t!("prefs_locate"), hint(&GoTo)),
                    (t!("prefs_filter"), hint(&FocusFilter)),
                    (t!("workspace_commands"), hint(&OpenCommandPalette)),
                    (t!("prefs_guide"), hint(&ToggleGuide)),
                ],
            ),
            (
                t!("prefs_inspect"),
                vec![
                    (t!("prefs_move"), "↑ ↓".into()),
                    (t!("prefs_expand"), "→ ←".into()),
                    (t!("prefs_bytes"), "← →".into()),
                    (
                        t!("prefs_keyframes"),
                        format!("{}  /  {}", hint(&PrevKeyframe), hint(&NextKeyframe)),
                    ),
                    (t!("prefs_escape"), hint(&DismissTransient)),
                ],
            ),
        ];
        if single_keys {
            groups.push((
                t!("prefs_single"),
                vec![
                    (t!("prefs_views"), "1 – 5".into()),
                    (
                        t!("prefs_frames"),
                        format!("{}  /  {}", hint(&PrevFrame), hint(&NextFrame)),
                    ),
                    (t!("prefs_bookmark"), hint(&TogglePosition)),
                    (t!("action_next_mark"), hint(&NextPosition)),
                    (t!("prefs_focus"), hint(&ToggleFocus)),
                    (t!("prefs_play"), "Space".into()),
                ],
            ));
        }
        window.open_dialog(cx, move |dialog, window, _| {
            let h = window.viewport_size().height;
            let body = div()
                .id("keyboard-shortcuts")
                .overflow_y_scroll()
                .max_h(h * 0.58)
                .text_size(metrics().font)
                .flex()
                .flex_col()
                .gap_3()
                .children(groups.iter().map(|(label, rows)| {
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(heading(label.clone()))
                        .children(rows.iter().map(|(title, keys)| {
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .min_h(metrics().row)
                                .text_color(colors::text_secondary())
                                .child(title.clone())
                                .child(keycap(keys.clone()))
                        }))
                }));
            dialog
                .title(t!("action_shortcuts"))
                .w((window.viewport_size().width - px(32.)).min(px(472.)))
                .child(body)
                .child(
                    div()
                        .text_size(metrics().small)
                        .text_color(colors::text_muted())
                        .child(if single_keys {
                            t!("prefs_single_help")
                        } else {
                            t!("prefs_single_off")
                        }),
                )
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    General,
    Appearance,
    Workspace,
    About,
}

impl Section {
    fn label(self) -> Cow<'static, str> {
        match self {
            Self::General => t!("prefs_general"),
            Self::Appearance => t!("prefs_appearance"),
            Self::Workspace => t!("prefs_workspace"),
            Self::About => t!("prefs_about"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::General => IconName::Settings2,
            Self::Appearance => IconName::SlidersHorizontal,
            Self::Workspace => IconName::LayoutDashboard,
            Self::About => IconName::Info,
        }
    }
}

fn setting(
    title: Cow<'static, str>,
    description: Cow<'static, str>,
    control: impl IntoElement,
) -> Div {
    div()
        .flex_none()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .py_3()
        .border_b_1()
        .border_color(colors::rule())
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
                .when(!description.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(metrics().small)
                            .text_color(colors::text_secondary())
                            .child(description),
                    )
                }),
        )
        .child(div().flex_none().child(control))
}

fn switch(
    id: &'static str,
    title: Cow<'static, str>,
    description: Cow<'static, str>,
    value: Option<bool>,
    edit: impl Fn(&mut DesktopSettings, bool) + 'static,
) -> Div {
    let control = Switch::new(id)
        .checked(value.unwrap_or(false))
        .disabled(value.is_none())
        .when(value.is_none(), |el| {
            el.tooltip(t!("workbench_no_inspector"))
        })
        .accessibility_label(title.clone())
        .on_change(move |&value, _, cx| {
            DesktopSettings::change(cx, |settings| edit(settings, value))
        });
    setting(title, description, control).when(value.is_none(), |el| el.opacity(0.55))
}

fn general(settings: &DesktopSettings, cx: &App) -> Div {
    div()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_2()
                .py_3()
                .border_b_1()
                .border_color(colors::rule())
                .child(t!("language_label"))
                .child(crate::layout::language_picker(cx)),
        )
        .child(switch(
            "preferences-keys",
            t!("prefs_single"),
            t!("prefs_keyboard_hint"),
            Some(settings.single_keys),
            |settings, value| settings.single_keys = value,
        ))
        .child(switch(
            "preferences-hints",
            t!("prefs_show_shortcuts"),
            t!("prefs_show_shortcuts_hint"),
            Some(settings.show_shortcuts),
            |settings, value| settings.show_shortcuts = value,
        ))
        .child(switch(
            "preferences-resources",
            t!("prefs_show_resources"),
            t!("prefs_show_resources_hint"),
            Some(settings.show_resources),
            |settings, value| settings.show_resources = value,
        ))
}

fn workspace(
    selected: Rc<Cell<AnalysisView>>,
    geometry: Entity<LayoutPreferences>,
    owner: Option<WeakEntity<AnalyzerWorkbench>>,
    settings: &DesktopSettings,
) -> Div {
    let view = selected.get();
    let panels = settings.panels[view as usize];
    let views = AnalysisView::ALL.map(|v| (v.label(), v));
    div()
        .child(
            div()
                .id("settings-views")
                .overflow_x_scroll()
                .w_full()
                .flex()
                .py_2()
                .child(segmented(
                    "settings-view",
                    t!("prefs_workspace"),
                    view,
                    &views,
                    move |view, _, cx| {
                        selected.set(view);
                        cx.refresh_windows();
                    },
                )),
        )
        .child(switch(
            "preferences-records",
            t!("workbench_records"),
            "".into(),
            Some(panels.records),
            move |s, value| s.panels[view as usize].records = value,
        ))
        .child(switch(
            "preferences-inspector",
            t!("workbench_inspector"),
            "".into(),
            Panels::has_inspector(view).then_some(panels.inspector),
            move |s, value| s.panels[view as usize].inspector = value,
        ))
        .child(switch(
            "preferences-timeline",
            t!("workbench_timeline"),
            "".into(),
            Some(panels.timeline),
            move |s, value| s.panels[view as usize].timeline = value,
        ))
        .child(
            div().mt_3().child(
                action("reset-layout")
                    .outline()
                    .label(t!("prefs_reset"))
                    .on_click(move |_, _, cx| {
                        DesktopSettings::set_panels(view, Panels::for_view(view), cx);
                        geometry.update(cx, |layout, cx| layout.reset(view, cx));
                        if let Some(workbench) = owner.as_ref().and_then(WeakEntity::upgrade) {
                            workbench.update(cx, |app, cx| {
                                let active =
                                    app.services.engine.read(cx).active_tab().analysis_view;
                                app.views.reset_layout(view, active);
                                if view == AnalysisView::Bitstream {
                                    app.bitstream.update(cx, |panel, cx| panel.reset_reveal(cx));
                                }
                                cx.notify();
                            });
                        }
                    }),
            ),
        )
        .child(layout_note(view))
}

fn about(system: Entity<SystemStatus>, settings: &DesktopSettings) -> Div {
    div()
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .py_3()
                .child(brand(true))
                .child(div().text_color(colors::text_secondary()).child(format!(
                    "v{}  ·  {} / {}",
                    update::VERSION,
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ))),
        )
        .when(update::automatic(), |el| {
            el.child(switch(
                "preferences-updates",
                t!("prefs_check_updates"),
                t!("prefs_check_updates_hint"),
                Some(settings.check_updates),
                |s, value| s.check_updates = value,
            ))
        })
        .child(setting(
            t!("prefs_version_details"),
            if update::automatic() {
                t!("prefs_update_details")
            } else {
                t!("system_manual")
            },
            action("preferences-system")
                .outline()
                .label(t!("prefs_open_details"))
                .on_click(move |_, w, cx| {
                    w.close_dialog(cx);
                    system.update(cx, |status, cx| status.details(w, cx));
                }),
        ))
}

pub(in crate::layout) fn open_preferences(
    view: AnalysisView,
    geometry: Entity<LayoutPreferences>,
    owner: Option<WeakEntity<AnalyzerWorkbench>>,
    system: Entity<SystemStatus>,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let section = Rc::new(Cell::new(Section::General));
    let layout = Rc::new(Cell::new(view));
    window.open_dialog(cx, move |dialog, window, cx| {
        let settings = cx.global::<DesktopSettings>();
        let active = section.get();
        let size = window.viewport_size();
        let scale = design::current().text_size.factor();
        let width = (size.width - px(32.)).min(px(766.) * scale);
        let compact = width < px(665.) * scale;
        let nav_height = if compact {
            metrics().toolbar + px(34.)
        } else {
            px(0.)
        };
        let height =
            (size.height - px(190.) * scale).clamp(px(150.), px(404.) * scale + nav_height);
        let temporary = settings.temporary
            || cx
                .global::<crate::platform::language::LanguageSettings>()
                .temporary;
        let nav = div()
            .id("preferences-nav")
            .flex_none()
            .flex()
            .gap_1()
            .p_2()
            .bg(colors::bg_surface())
            .rounded(px(8.))
            .when(compact, |el| el.w_full().overflow_x_scroll())
            .when(!compact, |el| el.flex_col().w(px(162.) * scale))
            .children(
                [
                    Section::General,
                    Section::Appearance,
                    Section::Workspace,
                    Section::About,
                ]
                .map(|page| {
                    let selected = section.clone();
                    toggle(tool(("preferences-section", page as usize)), active == page)
                        .flex_none()
                        .h(metrics().toolbar)
                        .when(compact, |el| el.icon(page.icon()).label(page.label()))
                        .when(!compact, |el| {
                            el.w_full().accessibility_label(page.label()).child(
                                div()
                                    .flex()
                                    .items_center()
                                    .w_full()
                                    .gap_2()
                                    .text_size(metrics().font)
                                    .child(Icon::new(page.icon()).with_size(metrics().icon))
                                    .child(page.label()),
                            )
                        })
                        .on_click(move |_, _, cx| {
                            selected.set(page);
                            cx.refresh_windows();
                        })
                }),
            );
        let content = match active {
            Section::General => general(settings, cx),
            Section::Appearance => appearance_picker(|appearance, cx| {
                DesktopSettings::change(cx, |settings| settings.appearance = appearance);
            }),
            Section::Workspace => {
                workspace(layout.clone(), geometry.clone(), owner.clone(), settings)
            }
            Section::About => about(system.clone(), settings),
        };
        let page = div()
            .id(("preferences-scroll", active as usize))
            .min_h_0()
            .min_w_0()
            .flex_1()
            .overflow_y_scroll()
            .px_2()
            .text_size(metrics().font)
            .child(
                div()
                    .mb_2()
                    .text_size(metrics().heading)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(active.label()),
            )
            .child(content);
        dialog
            .title(t!("prefs_title"))
            .w(width)
            .child(
                div()
                    .w_full()
                    .h(height)
                    .flex()
                    .gap_3()
                    .when(compact, |el| el.flex_col())
                    .child(nav)
                    .child(page),
            )
            .child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(metrics().small)
                            .text_color(if temporary {
                                colors::warning()
                            } else {
                                colors::text_muted()
                            })
                            .child(if temporary {
                                t!("prefs_temporary")
                            } else {
                                t!("prefs_saved")
                            }),
                    )
                    .child(
                        primary("preferences-done")
                            .label(t!("prefs_done"))
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    ),
            )
    });
}

fn layout_note(view: AnalysisView) -> gpui::Div {
    let note = match view {
        AnalysisView::Bitstream => t!("prefs_syntax_hint"),
        AnalysisView::Overview => t!("prefs_layout_hint"),
        _ => t!("prefs_resize_hint"),
    };
    div()
        .mt_2()
        .pt_3()
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_2()
        .child(heading(
            t!("prefs_layout", view = view.label()).into_owned(),
        ))
        .child(
            div()
                .text_size(metrics().small)
                .text_color(colors::text_secondary())
                .child(note),
        )
}
