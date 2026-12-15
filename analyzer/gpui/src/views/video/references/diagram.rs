use super::*;

// Arrows point from the reference source to the picture that uses it. Separate the endpoints on the center
// node so overlapping lines cannot make an unused slot look confirmed.
pub(super) fn branches(confirmed: Vec<bool>, right_lane: bool) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let mid = f32::from(bounds.size.height) / 2.;
            let at = |x, y| bounds.origin + point(px(w - x), px(y));
            for (i, &used) in confirmed.iter().enumerate() {
                let row = i as f32 - (confirmed.len() - 1) as f32 / 2.;
                let outer = mid + row * (ROW + GAP);
                let inner = mid + row * 12.;
                let (from, to) = if right_lane {
                    (outer, inner)
                } else {
                    (inner, outer)
                };
                let mut path = PathBuilder::stroke(px(1.5));
                if used {
                    path.move_to(at(w, from));
                    path.line_to(at(7., to));
                } else {
                    let length = (w - 7.).hypot(to - from);
                    let along =
                        |d: f32| at(w - (w - 7.) * d / length, from + (to - from) * d / length);
                    let mut d = 0.;
                    while d < length {
                        path.move_to(along(d));
                        path.line_to(along((d + 4.).min(length)));
                        d += 7.;
                    }
                }
                path.move_to(at(7., to));
                path.line_to(at(1., to));
                path.move_to(at(6., to - 4.));
                path.line_to(at(1., to));
                path.line_to(at(6., to + 4.));
                if let Ok(path) = path.build() {
                    window.paint_path(
                        path,
                        if used {
                            colors::config()
                        } else {
                            colors::text_secondary()
                        },
                    );
                }
            }
        },
    )
    .h_full()
    .w(px(GUTTER))
    .flex_none()
}

pub(super) fn page_range(page: usize, count: usize) -> std::ops::Range<usize> {
    let start = page.min(count.saturating_sub(1) / PAGE) * PAGE;
    start..start.saturating_add(PAGE).min(count)
}

pub(super) fn lane_header(
    services: &AppServices,
    view: ReferenceViewport,
    lane: usize,
    count: usize,
    label: &'static str,
) -> impl IntoElement {
    let range = page_range(view.pages[lane], count);
    let step = |next: bool| {
        let viewport = services.viewport.clone();
        let mut dest = view;
        let page = range.start / PAGE;
        dest.pages[lane] = if next {
            page + 1
        } else {
            page.saturating_sub(1)
        };
        Button::new(("references-page", lane * 2 + usize::from(next)))
            .xsmall()
            .ghost()
            .icon(if next {
                IconName::ChevronRight
            } else {
                IconName::ChevronLeft
            })
            .disabled(if next {
                range.end == count
            } else {
                range.start == 0
            })
            .tooltip(if next { "Next page" } else { "Previous page" })
            .on_click(move |_, _, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.video.reference_graph = Some(dest);
                    cx.notify();
                })
            })
    };
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap_1()
        .child(if count > PAGE {
            format!("{label}  {}–{}/{count}", range.start + 1, range.end)
        } else {
            format!("{label}  ·  {count}")
        })
        .when(count > PAGE, |el| {
            el.child(div().flex().child(step(false)).child(step(true)))
        })
}

pub(super) fn lane(nodes: Vec<AnyElement>, empty: &'static str) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(GAP))
        .when(nodes.is_empty(), |el| {
            el.child(
                div()
                    .text_center()
                    .text_color(colors::text_secondary())
                    .child(empty),
            )
        })
        .children(nodes)
}
