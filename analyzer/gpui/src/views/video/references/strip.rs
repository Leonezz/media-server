//! Keep reference controls local to the stage. Changing the scope or
//! comparing a slot never selects another record.
use std::borrow::Cow;

use super::*;
use crate::components::{control_group, icon_button, toggle, tool};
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
        .tooltip(t!("ref_graph_hint"))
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
    control_group()
        .child(button)
        .when_some(selected, |el, slot| {
            let engine = services.engine.clone();
            el.child(
                toggle(
                    tool("pair-reference").label(if pair.is_some() {
                        t!("ref_end")
                    } else {
                        t!("ref_compare")
                    }),
                    pair.is_some(),
                )
                .tooltip(t!("ref_compare_hint"))
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| {
                        if pair.is_some() {
                            store.dispatch(AppCommand::SetVideoComparison(None), None, cx);
                        } else {
                            store.compare_reference(slot, cx)
                        }
                    })
                }),
            )
        })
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
                EntityAnchor::SubUnit(first.sub_unit_id),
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
            Some(s) => jump(services, btn, EntityAnchor::SubUnit(s.sub_unit_id)),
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
    cx: &App,
) -> impl IntoElement {
    let svc = services.clone();
    let picker = crate::components::segmented(
        "coverage-scope",
        t!("ref_evidence"),
        scope,
        &[
            (t!("ref_block"), ReferenceScope::Block),
            (t!("ref_frame"), ReferenceScope::Picture),
            ("GOP".into(), ReferenceScope::Gop),
        ],
        move |scope, w, cx| svc.dispatch(AppCommand::SetReferenceScope(Some(scope)), Some(w), cx),
    );
    div()
        .id("reference-controls")
        .flex()
        .flex_none()
        .w_full()
        .items_center()
        .whitespace_nowrap()
        .overflow_x_scroll()
        .gap_2()
        .child(picker)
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
        ))
        .child(div().flex_1())
        .child(reverse::controls(services, window.view, cx))
}
