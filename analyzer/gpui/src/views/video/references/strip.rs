//! Keep reference controls local to the stage. Changing the scope or
//! comparing a slot never selects another record.
use std::borrow::Cow;

use super::*;
use crate::components::{choice, control_group, icon_button, toggle, tool};
use rust_i18n::t;

pub(in crate::views::video) fn controls(
    services: &AppServices,
    tab: &SessionState,
    window: &ReferenceWindow<'_>,
    cx: &App,
) -> gpui::Div {
    let store = services.engine.read(cx);
    let graph_open = tab.video_focus.graph.is_some();
    let viewport = services.viewport.clone();
    let handler = services.clone();
    let view = window.view;
    let button = toggle(tool("reference-graph").label(t!("ref_graph")), graph_open)
        .tooltip(if window.can_scan {
            t!("ref_graph_hint")
        } else if store.active_reference_usage().is_some() {
            t!("ref_cu_usage")
        } else if window.can_probe {
            t!("ref_pin_hint")
        } else {
            t!("ref_candidates_only")
        })
        .on_click(move |_, w, cx| {
            viewport.update(cx, |vp, cx| {
                vp.video.reference_graph = (!graph_open).then_some(view);
                cx.notify();
            });
            handler.dispatch(
                AppCommand::SetReferenceScope((!graph_open).then_some(ReferenceScope::Picture)),
                Some(w),
                cx,
            )
        });
    let pair = store
        .active_pair()
        .and_then(|pair| pair.comparison.reference());
    let selected = pair.or_else(|| super::super::paired::initial_slot(services, &window.graph, cx));
    let engine = services.engine.clone();
    control_group().child(button).child(
        toggle(
            tool("pair-reference").label(t!("ref_compare")),
            pair.is_some(),
        )
        .disabled(selected.is_none())
        .tooltip(if pair.is_some() {
            t!("ref_end")
        } else {
            t!("ref_compare_hint")
        })
        .on_click(move |_, _, cx| {
            engine.update(cx, |store, cx| {
                if pair.is_some() {
                    store.dispatch(AppCommand::SetVideoComparison(None), None, cx);
                } else if let Some(slot) = selected {
                    store.compare_reference(slot, cx)
                }
            })
        }),
    )
}

fn pages(
    services: &AppServices,
    window: &ReferenceWindow<'_>,
    right: bool,
    label: Cow<'static, str>,
) -> impl IntoElement {
    let count = window.count(right);
    let range = window.range(right);
    let step = |next: bool| {
        let viewport = services.viewport.clone();
        let mut dest = window.view;
        let page = range.start / ReferenceWindow::PAGE;
        dest.pages[usize::from(right)] = if next {
            page + 1
        } else {
            page.saturating_sub(1)
        };
        icon_button(
            (
                "references-page",
                usize::from(right) * 2 + usize::from(next),
            ),
            if next {
                IconName::ChevronRight
            } else {
                IconName::ChevronLeft
            },
            format!(
                "{label} · {}",
                if next {
                    t!("ref_next")
                } else {
                    t!("ref_previous")
                }
            ),
        )
        .disabled(if next {
            range.end == count
        } else {
            range.start == 0
        })
        .on_click(move |_, _, cx| {
            viewport.update(cx, |vp, cx| {
                vp.video.reference_graph = Some(dest);
                cx.notify()
            })
        })
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .text_color(colors::text_secondary())
        .child(if count > ReferenceWindow::PAGE {
            format!("{label} {}–{}/{count}", range.start + 1, range.end)
        } else {
            format!("{label} {count}")
        })
        .when(count > ReferenceWindow::PAGE, |el| {
            el.child(step(false)).child(step(true))
        })
}

fn slices(services: &AppServices, graph: &ReferenceGraph<'_>) -> gpui::Div {
    let row = div().flex().items_center().flex_none();
    let slices = &graph.picture.slices;
    let Some(index) = graph.slice_index else {
        return row.when_some(slices.first(), |el, first| {
            el.child(jump(
                services,
                tool("graph-first-slice").label(t!("ref_first")),
                AppCommand::SelectAnchor(EntityAnchor::SubUnit(first.sub_unit_id)),
            ))
        });
    };
    if slices.len() <= 1 {
        return row;
    }
    let step = |next: bool| {
        let target = if next {
            slices.get(index + 1)
        } else {
            index.checked_sub(1).and_then(|i| slices.get(i))
        };
        let btn = icon_button(
            ("graph-slice", usize::from(next)),
            if next {
                IconName::ChevronRight
            } else {
                IconName::ChevronLeft
            },
            if next {
                t!("ref_next_slice")
            } else {
                t!("ref_prev_slice")
            },
        );
        match target {
            Some(s) => jump(
                services,
                btn,
                AppCommand::SelectAnchor(EntityAnchor::SubUnit(s.sub_unit_id)),
            ),
            None => btn.disabled(true),
        }
    };
    row.child(step(false))
        .child(t!("ref_page", index = index + 1, count = slices.len()).into_owned())
        .child(step(true))
}

pub(super) fn header(
    services: &AppServices,
    window: &ReferenceWindow<'_>,
    scope: ReferenceScope,
    order_tab: OrderTab,
    cx: &App,
) -> impl IntoElement {
    let svc = services.clone();
    let options = [
        (t!("ref_block"), ReferenceScope::Block),
        (t!("ref_frame"), ReferenceScope::Picture),
        ("GOP".into(), ReferenceScope::Gop),
    ];
    let picker = crate::components::segmented(
        "coverage-scope",
        t!("ref_evidence"),
        scope,
        if window.can_scan {
            &options[..]
        } else {
            &options[..2]
        },
        move |scope, w, cx| svc.dispatch(AppCommand::SetReferenceScope(Some(scope)), Some(w), cx),
    );
    // Allow long slice and page labels to scroll without displacing Scan
    // or Clear when a filter changes the number of displayed candidates.
    let paging = div()
        .id("reference-pages")
        .flex_1()
        .min_w(metrics().small * 3.)
        .h_full()
        .flex()
        .items_center()
        .overflow_x_scroll()
        .gap_2()
        .child(slices(services, &window.graph))
        .child(pages(
            services,
            window,
            false,
            if scope == ReferenceScope::Block {
                t!("ref_block_slot")
            } else {
                t!("ref_slice_slot")
            },
        ))
        .child(div().text_color(colors::text_muted()).child("→"))
        .child(pages(
            services,
            window,
            true,
            if window.users.is_some() {
                t!("ref_confirmed")
            } else {
                t!("ref_later")
            },
        ));
    div()
        .id("reference-controls")
        .h(metrics().control + px(4.))
        .flex()
        .flex_none()
        .w_full()
        .items_center()
        .whitespace_nowrap()
        .overflow_x_scroll()
        .gap_2()
        .when(window.can_probe, |el| el.child(picker))
        .child(paging)
        .when(order_tab != OrderTab::Hidden, |el| {
            let mode = |order: bool, label: Cow<'static, str>| {
                let viewport = services.viewport.clone();
                let mut view = window.view;
                view.show_order = order;
                let disabled = order && order_tab == OrderTab::Disabled;
                choice(
                    ("reference-presentation", usize::from(order)),
                    (order_tab == OrderTab::Selected) == order,
                )
                .accessibility_label(format!("{} · {label}", t!("ref_evidence")))
                .label(label)
                .disabled(disabled)
                .when(disabled, |b| b.tooltip(t!("ref_scan_needed")))
                .on_click(move |_, _, cx| {
                    viewport.update(cx, |vp, cx| {
                        vp.video.reference_graph = Some(view);
                        cx.notify();
                    })
                })
            };
            el.child(
                control_group()
                    .child(mode(false, t!("ref_links")))
                    .child(mode(true, t!("ref_order"))),
            )
        })
        .when(window.can_scan, |el| {
            el.child(reverse::controls(services, window.view, cx))
        })
}
