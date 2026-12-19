//! Draw directly between the centers of the ordered cards. The selected
//! picture is the only node with both incoming and outgoing edges.
use super::*;
use crate::components::data::picture;
use rust_i18n::t;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Current,
    Compare(ReferenceSlot),
    Open(EntityAnchor),
    Missing,
    Unavailable,
}

pub(super) struct Node {
    pub frame: Option<FrameId>,
    pub action: Action,
    pub title: String,
    pub proof: String,
    pub hint: String,
    pub used: bool,
    pub selected: bool,
}

fn arcs(used: Vec<Option<bool>>, center: usize, compact: bool) -> impl IntoElement {
    let height = if compact { 17. } else { 27. };
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let pitch = f32::from(bounds.size.width) / used.len() as f32;
            let x = |i: usize| (i as f32 + 0.5) * pitch;
            let at = |x, y| bounds.origin + point(px(x), px(y));
            for (index, &edge) in used.iter().enumerate() {
                let Some(measured) = edge else { continue };
                let inbound = index < center;
                let (first, last) = if inbound {
                    (index, center)
                } else {
                    (center, index)
                };
                let rank = last - first;
                let offset = (rank as f32 - 1.) * 4. + 5.;
                let start = x(first) + if inbound { 0. } else { offset };
                let end = x(last) - if inbound { offset } else { 0. };
                let top =
                    (height - 8. - rank as f32 * (height - 10.) / ReferenceWindow::PAGE as f32)
                        .max(1.);
                let mut path = PathBuilder::stroke(px(1.4));
                if measured {
                    path.move_to(at(start, height));
                    path.line_to(at(start, top + 3.));
                    path.line_to(at(start + 3., top));
                    path.line_to(at(end - 3., top));
                    path.line_to(at(end, top + 3.));
                    path.line_to(at(end, height - 1.));
                    path.move_to(at(end - 3., height - 5.));
                    path.line_to(at(end, height - 1.));
                    path.line_to(at(end + 3., height - 5.));
                } else {
                    // Dashed links have no arrowhead. List membership alone
                    // does not prove an actual prediction dependency.
                    for x in [start, end] {
                        path.move_to(at(x, height - 2.));
                        path.line_to(at(x, top));
                    }
                    let mut d = start;
                    while d < end {
                        path.move_to(at(d, top));
                        path.line_to(at((d + 4.).min(end), top));
                        d += 7.;
                    }
                }
                let ink = if !measured {
                    colors::text_muted()
                } else if inbound {
                    colors::accent()
                } else {
                    colors::bidirectional()
                };
                if let Ok(path) = path.build() {
                    window.paint_path(path, ink);
                }
            }
        },
    )
    .w_full()
    .h(px(height))
    .flex_none()
}

fn card(
    services: &AppServices,
    tab: &SessionState,
    node: Node,
    ix: usize,
    compact: bool,
    cx: &App,
) -> impl IntoElement {
    let active = matches!(node.action, Action::Current);
    let disabled = matches!(node.action, Action::Missing);
    let color = if active {
        colors::on_accent()
    } else if disabled {
        colors::warning()
    } else if node.used || node.selected {
        colors::accent()
    } else {
        colors::text_secondary()
    };
    let badge = node
        .frame
        .and_then(|id| tab.session.frame(id))
        .map(|f| analyzer_app::frame_badge(&tab.session, f))
        .unwrap_or("?");
    let entry = node
        .frame
        .and_then(|id| services.previews.read(cx).image(tab, id, cx));
    let name = node
        .frame
        .map(|id| format!("#{}", id.0))
        .unwrap_or_else(|| t!("ref_missing").into_owned());
    let label = if active {
        t!("ref_current_name", frame = name, details = node.hint).into_owned()
    } else {
        format!("{} {name} · {} · {}", node.title, node.proof, node.hint)
    };
    let content = div()
        .size_full()
        .p(px(3.))
        .text_size(metrics().small)
        .line_height(metrics().small * 1.38)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(1.))
        .rounded(px(5.))
        .border_1()
        .border_color(if node.selected || active {
            colors::accent()
        } else {
            colors::border()
        })
        .bg(if active {
            colors::accent()
        } else if node.selected {
            colors::selected()
        } else {
            colors::bg_panel()
        })
        .when(!disabled && !active, |el| {
            el.hover(|s| s.border_color(colors::accent()))
        })
        .when(!compact, |el| {
            el.child(
                div()
                    .w_full()
                    .h(px(41.))
                    .flex_none()
                    .rounded(px(3.))
                    .overflow_hidden()
                    .child(picture(
                        entry.clone().flatten(),
                        if disabled {
                            t!("ref_no_source")
                        } else if entry.is_some() {
                            t!("ref_no_preview")
                        } else {
                            "…".into()
                        },
                    )),
            )
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .gap_1()
                .child(
                    div()
                        .text_color(if active {
                            color
                        } else {
                            colors::picture(badge)
                        })
                        .child(badge),
                )
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if active {
                            color
                        } else {
                            colors::text_primary()
                        })
                        .child(name),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color)
                        .child(node.title),
                ),
        )
        .child(
            div()
                .max_w_full()
                .truncate()
                .text_color(color)
                .child(node.proof),
        );
    let target = services.clone();
    let wrapper = div()
        .id(("reference-node", ix))
        .min_w_0()
        .h_full()
        .flex_1()
        .px(px(2.))
        .tooltip(move |window, cx| Tooltip::new(node.hint.clone()).build(window, cx));
    if active || disabled || matches!(node.action, Action::Unavailable) {
        return wrapper.child(
            readout(("reference-static", ix), label)
                .size_full()
                .child(content),
        );
    }
    wrapper.child(
        gpui::base::Button::new(("reference-picture", ix))
            .size_full()
            .tab_stop(true)
            .accessibility_label(label)
            .cursor_pointer()
            .child(content)
            .on_click(move |_, w, cx| match node.action {
                Action::Open(anchor) => {
                    target.dispatch(AppCommand::SelectAnchor(anchor), Some(w), cx)
                }
                Action::Compare(slot) => target
                    .engine
                    .update(cx, |store, cx| store.compare_reference(slot, cx)),
                _ => {}
            }),
    )
}

pub(super) fn row(
    services: &AppServices,
    tab: &SessionState,
    nodes: Vec<Node>,
    center: usize,
    compact: bool,
    cx: &App,
) -> impl IntoElement {
    let links: Vec<_> = nodes
        .iter()
        .map(|node| {
            (!matches!(node.action, Action::Current | Action::Missing)).then_some(node.used)
        })
        .collect();
    let width = (nodes.len() as f32) * f32::from(metrics().small);
    let height = metrics().small * 3. + px(if compact { 10. } else { 53. });
    div()
        .id("reference-diagram")
        .w_full()
        .overflow_x_scroll()
        .flex_none()
        .child(
            div()
                .w_full()
                .min_w(px(width * 8.4))
                .flex()
                .items_center()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(width * 10.5))
                        .flex()
                        .flex_col()
                        .when(nodes.len() > 1, |el| el.child(arcs(links, center, compact)))
                        .child(
                            div().w_full().h(height).flex().items_center().children(
                                nodes.into_iter().enumerate().map(|(index, node)| {
                                    card(services, tab, node, index, compact, cx)
                                }),
                            ),
                        ),
                ),
        )
}
