//! Interactive gallery. Run with cargo run -p analyzer-gpui --example gallery.
//! Exercises the public controls without opening a network or file service.
extern crate gpui_kit as gpui;

use analyzer_app::AnalysisView;
use analyzer_gpui::{
    components::{
        PanelHeader, StatusBadge, action, appearance_picker, card, card_title,
        data::{empty, fact},
        divider, heading, icon_button, keycap, outline, primary, segmented,
        slots::RowSlot,
        toggle, tool,
        workspace::{masthead, navigation_bar, status_strip, view_tabs},
    },
    design::{
        self, colors,
        layout::{Docking, Panel, Panels, Workspace},
        metrics,
    },
    interaction::Transient,
};
use gpui::{
    App, AppContext as _, Bounds, Context, Div, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, TaskExt as _, Window,
    WindowBounds, WindowOptions, assets::IconName, div, prelude::FluentBuilder as _, px, size,
};
use gpui_kit::component::Disableable as _;

gpui_kit::actions!(gallery, [CloseGallery]);

struct Gallery {
    page: AnalysisView,
    selected: usize,
    expanded: bool,
    marked: bool,
    axis: usize,
    state: Transient,
    views: [Panels; 5],
}

impl Default for Gallery {
    fn default() -> Self {
        Self {
            page: AnalysisView::Overview,
            selected: 1,
            expanded: true,
            marked: false,
            axis: 0,
            state: Transient::default(),
            views: AnalysisView::ALL.map(Panels::for_view),
        }
    }
}

impl Gallery {
    fn controls(&self, cx: &Context<Self>) -> Div {
        let owner = cx.weak_entity();
        let roles = [
            ("I · 关键帧", colors::keyframe()),
            ("P · 预测", colors::delta()),
            ("B · 双向", colors::bidirectional()),
            ("音频", colors::audio()),
            ("传输", colors::config()),
            ("警告", colors::warning()),
            ("错误", colors::danger()),
        ];
        card()
            .flex_none()
            .child(card_title("操作与语义颜色"))
            .child(
                div()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                primary("gallery-mark")
                                    .icon(IconName::Bookmark)
                                    .label(if self.marked {
                                        "取消标记"
                                    } else {
                                        "标记当前位置"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.marked = !this.marked;
                                        cx.notify()
                                    })),
                            )
                            .child(
                                action("gallery-reset")
                                    .outline()
                                    .label("恢复初始状态")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        *this = Gallery::default();
                                        cx.notify()
                                    })),
                            )
                            .child(action("gallery-disabled").label("暂不可用").disabled(true))
                            .child(divider())
                            .child(
                                toggle(
                                    icon_button("gallery-pin", IconName::Bookmark, "标记"),
                                    self.marked,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.marked = !this.marked;
                                        cx.notify()
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(segmented(
                                "gallery-dimension",
                                "坐标",
                                self.axis,
                                &[("时间", 0), ("帧", 1), ("数据包", 2)],
                                move |axis, _, cx| {
                                    let _ = owner.update(cx, |this, cx| {
                                        this.axis = axis;
                                        cx.notify()
                                    });
                                },
                            )),
                    )
                    .child(
                        div().flex().flex_wrap().gap_2().children(
                            roles
                                .into_iter()
                                .map(|(name, ink)| StatusBadge::new(name).tint(ink)),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(keycap("F6"))
                            .child("操作区域")
                            .child(keycap("⇧"))
                            .child(keycap("F6"))
                            .child("上一区域"),
                    ),
            )
    }

    fn tree(&self, cx: &Context<Self>) -> Div {
        let fields = [
            ("http", "Chunk", 861992),
            ("chunk_size", "0x1a4d0", 40),
            ("extension[0]", "sample=demo", 96),
            ("crlf", "CRLF", 16),
            ("chunk_data", "21 个 FLV 包", 861824),
            ("chunk_delimiter", "CRLF", 16),
        ];
        card()
            .flex_none()
            .child(
                PanelHeader::new()
                    .left(heading("语法树"))
                    .right(StatusBadge::new("HTTP · Rx").config()),
            )
            .children(
                fields
                    .into_iter()
                    .take(if self.expanded { fields.len() } else { 1 })
                    .enumerate()
                    .map(|(i, (label, value, bits))| {
                        outline::item(
                            ("sample-node", i),
                            format!("{label} · {value}"),
                            self.selected == i,
                            usize::from(i > 0),
                            (i == 0).then_some(self.expanded),
                        )
                        .child(outline::indent(usize::from(i > 0), px(392.)))
                        .when(i == 0, |row| {
                            row.child(outline::disclosure("toggle-field", self.expanded).on_click(
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.expanded = !this.expanded;
                                    cx.notify()
                                }),
                            ))
                        })
                        .when(i > 0, |row| row.child(div().w(metrics().icon + px(2.))))
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(colors::field())
                                .child(value),
                        )
                        .child(
                            div()
                                .flex_none()
                                .min_w(px(72.))
                                .text_right()
                                .text_color(colors::text_muted())
                                .child(outline::length(bits, 0)),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected = i;
                            cx.notify()
                        }))
                    }),
            )
    }

    fn records(&self, cx: &Context<Self>) -> Div {
        let rows = [
            ("关键帧", "I", colors::keyframe(), "48,372 B"),
            ("预测帧", "P", colors::delta(), "1,485 B"),
            ("双向预测", "B", colors::bidirectional(), "682 B"),
            ("音频", "AAC", colors::audio(), "1,024 点"),
            ("传输", "HTTP", colors::config(), "107,728 B"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (text, tag, color, value))| {
            let left = div()
                .flex()
                .gap_2()
                .items_center()
                .child(StatusBadge::new(tag).tint(color).fixed_w(px(46.)))
                .child(text);
            RowSlot::new(
                ("example-record", i),
                format!("{text} · {tag} · {value}"),
                left,
                div().child(value),
            )
            .selected(self.selected == i)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = i;
                cx.notify()
            }))
        });

        card()
            .flex_none()
            .child(
                PanelHeader::new()
                    .left(heading("记录"))
                    .right(StatusBadge::new("5")),
            )
            .children(rows)
    }
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width;
        let layout = Workspace::current(width);
        let view = self.page;
        let visible = self
            .state
            .visible(view, self.views[view as usize], layout.docking);
        let owner = cx.weak_entity();
        let tabs = view_tabs(
            view,
            layout,
            false,
            |_| true,
            move |page, _, cx| {
                let _ = owner.update(cx, |this, cx| {
                    this.page = page;
                    this.state = Transient::default();
                    cx.notify()
                });
            },
        );
        let appearance = card().flex_none().child(card_title("外观")).child(
            div()
                .p_4()
                .child(appearance_picker(design::Appearance::apply)),
        );
        let summary = card().flex_none().child(card_title("当前布局")).child(
            div()
                .p_4()
                .flex()
                .flex_col()
                .child(fact("视图", view.label()))
                .child(fact(
                    "记录列表",
                    if visible.open(Panel::Records) {
                        "展开"
                    } else {
                        "收起"
                    },
                ))
                .child(fact(
                    "检查器",
                    if visible.open(Panel::Inspector) {
                        "展开"
                    } else {
                        "收起"
                    },
                ))
                .child(fact(
                    "窗口适配",
                    match layout.docking {
                        Docking::Both => "并排",
                        Docking::InspectorOnly => "检查器并排",
                        Docking::Drawers => "抽屉",
                    },
                ))
                .child(fact("行高", format!("{} pt", f32::from(metrics().row)))),
        );
        let group = || {
            div().min_w_0().flex().flex_col().gap_4().map(|el| {
                if layout.docking != Docking::Both {
                    el.w_full().flex_none()
                } else {
                    el.flex_1()
                }
            })
        };
        let button = |pane: Panel, icon: IconName, label: &'static str| {
            toggle(icon_button(label, icon, label), visible.open(pane)).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.state.toggle_panel(
                        view,
                        &mut this.views[view as usize],
                        layout.docking,
                        pane,
                    );
                    cx.notify();
                },
            ))
        };
        let examples = group().child(self.controls(cx)).child(self.tree(cx)).when(
            visible.open(Panel::Inspector),
            |el| {
                el.child(card().flex_none().child(empty(
                    IconName::Clock,
                    "没有对应样本",
                    "当前时间不在音频轨道的覆盖范围内。",
                )))
            },
        );
        let settings = group().child(appearance).child(summary);
        let body = div()
            .w_full()
            .flex()
            .items_start()
            .gap_4()
            .p_4()
            .when(layout.docking != Docking::Both, |el| el.flex_col())
            .when(visible.open(Panel::Records), |el| {
                el.child(div().w(layout.records.initial).child(self.records(cx)))
            })
            .child(examples)
            .when(!self.state.focus_only, |el| el.child(settings));
        div()
            .size_full()
            .text_size(metrics().font)
            .text_color(colors::text_primary())
            .bg(colors::deck())
            .flex()
            .flex_col()
            .on_action(|_: &CloseGallery, _, cx| cx.quit())
            .child(masthead(
                width,
                heading("组件画廊"),
                div(),
                tool("close-gallery")
                    .icon(IconName::X)
                    .label("关闭")
                    .on_click(|_, _, cx| cx.quit()),
            ))
            .child(
                navigation_bar()
                    .child(tabs)
                    .child(button(Panel::Records, IconName::PanelLeft, "记录列表"))
                    .when(Panels::has_inspector(view), |el| {
                        el.child(button(Panel::Inspector, IconName::PanelRight, "检查器"))
                    })
                    .child(
                        toggle(
                            icon_button("focus-example", IconName::Maximize, "专注"),
                            self.state.focus_only,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.toggle_focus();
                            cx.notify()
                        })),
                    ),
            )
            .child(
                div()
                    .id("gallery-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(
                status_strip()
                    .justify_between()
                    .child("GPUI · 组件画廊")
                    .child(format!("已选行 #{}", self.selected)),
            )
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx: &mut App| {
            gpui_kit::init(cx);
            design::Appearance::default().apply(cx);
            cx.bind_keys([KeyBinding::new("cmd-q", CloseGallery, None)]);
            let bounds = Bounds::centered(None, size(px(1100.), px(810.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    window.set_window_title("Analyzer · 组件画廊");
                    cx.new(|_| Gallery::default())
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
