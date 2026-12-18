//! Window chrome shared by the workbench and the component gallery.
//! No services, input paths or media data cross this boundary.
use analyzer_app::AnalysisView;
use gpui::{
    App, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, assets::IconName, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{Disableable as _, ElementExt as _, Icon, Sizable as _, button::Button};

use super::{action, brand, divider, icon_button, keycap, tool};
use crate::design::{
    colors,
    layout::{Docking, Workspace},
    metrics,
};

pub fn view_name(view: AnalysisView) -> &'static str {
    match view {
        AnalysisView::Overview => "概览",
        AnalysisView::Timing => "时序",
        AnalysisView::Bitstream => "码流",
        AnalysisView::Video => "视频",
        AnalysisView::Audio => "音频",
    }
}

pub fn source_button(title: impl Into<SharedString>, live: bool, width: Pixels) -> Button {
    let title = title.into();
    tool("source-picker")
        .min_w_0()
        .max_w(width)
        .icon(if live {
            IconName::Radio
        } else {
            IconName::File
        })
        .accessibility_label(format!("来源 · {title}"))
        .tooltip(format!("{title} · 切换来源、打开文件或连接直播"))
        .child(
            div()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_size(metrics().font)
                .child(title),
        )
        .child(
            Icon::new(IconName::ChevronDown)
                .xsmall()
                .text_color(colors::text_muted()),
        )
}

pub fn command_button(layout: Workspace) -> Button {
    let label = "命令与定位 · ⌘K";
    if layout.docking != Docking::Both {
        return icon_button("cmd-palette-btn", IconName::Search, label);
    }
    action("cmd-palette-btn")
        .w(layout.search)
        .outline()
        .bg(colors::bg_panel())
        .icon(IconName::Search)
        .text_color(colors::text_muted())
        .accessibility_label(label)
        .tooltip(label)
        .child(
            div()
                .min_w_0()
                .flex_1()
                .ml_1()
                .truncate()
                .child("命令与定位"),
        )
        .child(keycap("⌘ K"))
}

pub fn masthead(
    width: Pixels,
    source: impl IntoElement,
    search: impl IntoElement,
    actions: impl IntoElement,
) -> Div {
    let layout = Workspace::current(width);
    div()
        .w_full()
        .flex_none()
        .h(metrics().masthead)
        .px(px(if layout.narrow { 4. } else { 12. }))
        .flex()
        .items_center()
        .gap(px(if layout.narrow { 3. } else { 9. }))
        .bg(colors::deck())
        .border_b_1()
        .border_color(colors::border())
        .when(!layout.narrow, |el| {
            el.child(brand(!layout.compact)).child(divider().h(px(24.)))
        })
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_shrink_1()
                .items_center()
                .overflow_hidden()
                .child(source),
        )
        .child(div().flex_1())
        .child(search)
        .child(div().flex_1())
        .child(actions)
}

pub fn navigation_bar() -> Div {
    div()
        .flex_none()
        .min_h(metrics().navigation)
        .w_full()
        .px(px(9.))
        .flex()
        .items_center()
        .gap(px(5.))
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
}

pub fn view_tabs(
    active: AnalysisView,
    layout: Workspace,
    keys: bool,
    available: impl Fn(AnalysisView) -> bool,
    select: impl Fn(AnalysisView, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let entries = AnalysisView::ALL.into_iter().enumerate().map(|(i, view)| {
        let label = view_name(view);
        let enabled = available(view);
        let (icon, summary) = match view {
            AnalysisView::Overview => (IconName::LayoutDashboard, "来源、轨道与问题"),
            AnalysisView::Timing => (IconName::ChartNoAxesGantt, "比较轨道的时间戳和顺序"),
            AnalysisView::Bitstream => (IconName::Binary, "逐层展开语法和原始字节"),
            AnalysisView::Video => (IconName::Film, "画面、引用关系与像素"),
            AnalysisView::Audio => (IconName::AudioLines, "采样、频谱与试听"),
        };
        let hint = if !enabled {
            format!("当前来源没有可分析的{label}帧")
        } else if keys {
            format!("{label} · {summary}  {}", i + 1)
        } else {
            format!("{label} · {summary}")
        };
        let chosen = view == active;
        let select = select.clone();
        let color = if chosen {
            colors::accent()
        } else {
            colors::text_secondary()
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .border_b_2()
            .border_color(if chosen {
                color
            } else {
                gpui::transparent_black()
            })
            .child(
                tool(("analysis-view", i))
                    .px(px(if layout.compact { 5. } else { 10. }))
                    .toggled(chosen)
                    .disabled(!enabled)
                    .accessibility_label(label)
                    .tooltip(hint)
                    .when(enabled, |b| b.text_color(color))
                    .when(layout.docking == Docking::Both, |b| {
                        b.child(Icon::new(icon).with_size(metrics().icon))
                    })
                    .child(
                        div()
                            .text_size(metrics().font)
                            .when(chosen, |c| c.font_weight(FontWeight::SEMIBOLD))
                            .child(label),
                    )
                    .on_click(move |_, w, cx| select(view, w, cx)),
            )
    });
    div()
        .id("analysis-views")
        .min_w_0()
        .flex_1()
        .flex()
        .overflow_x_scroll()
        .h(metrics().navigation - px(1.))
        .gap(px(if layout.compact { 2. } else { 6. }))
        .children(entries)
}

pub fn status_strip() -> Div {
    div()
        .flex_none()
        .h(metrics().status)
        .w_full()
        .px(px(9.))
        .bg(colors::deck())
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(metrics().small)
        .text_color(colors::text_secondary())
        .whitespace_nowrap()
        .overflow_hidden()
}

/// Logical space inside the panel, after splitters, drawers and type scale.
/// Measurement is local to a mounted view. A resize never changes selection.
#[derive(Default, Clone)]
pub struct PanelBounds(std::rc::Rc<std::cell::Cell<gpui::Size<Pixels>>>);

impl PanelBounds {
    pub fn logical(&self, window: &Window) -> (f32, f32) {
        let actual = self.0.get();
        let size = if actual.width > px(0.) {
            actual
        } else {
            window.viewport_size()
        };
        let scale = crate::design::current().text_size.factor();
        (
            f32::from(size.width) / scale,
            f32::from(size.height) / scale,
        )
    }

    pub fn measure(&self, area: Div) -> Div {
        let size = self.0.clone();
        area.on_prepaint(move |bounds, window, _| {
            if size.replace(bounds.size) != bounds.size {
                window.request_animation_frame();
            }
        })
    }
}

/// A horizontally scrollable tool strip, independent of the document scroll.
pub fn toolbar(id: impl Into<gpui::ElementId>) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .flex_none()
        .min_h(metrics().toolbar + px(6.))
        .px(metrics().padding)
        .py_1()
        .overflow_x_scroll()
        .flex()
        .items_center()
        .gap(metrics().gap)
        .whitespace_nowrap()
        .text_size(metrics().small)
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
}
