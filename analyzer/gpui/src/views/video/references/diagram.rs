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
    Generated,
    Missing,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Evidence {
    Listed,
    Used,
    Unused,
}

impl Evidence {
    pub(super) fn measured(used: bool) -> Self {
        if used { Self::Used } else { Self::Unused }
    }
}

pub(super) struct Node {
    pub frame: Option<FrameId>,
    pub action: Action,
    pub title: String,
    pub proof: String,
    pub hint: String,
    pub evidence: Option<Evidence>,
    pub selected: bool,
}

// Nest longer links outside shorter ones. Each incoming arrow has a separate
// landing point on the selected card, even when all four slots are present.
fn endpoints(pitch: f32, index: usize, center: usize) -> (f32, f32) {
    let x = |i: usize| (i as f32 + 0.5) * pitch;
    let rank = center.abs_diff(index);
    let offset = (ReferenceWindow::PAGE - rank) as f32 * 10. + 6.;
    if index < center {
        (x(index), x(center) - offset)
    } else {
        (x(center) + offset, x(index))
    }
}

fn arcs(links: Vec<Option<Evidence>>, center: usize) -> impl IntoElement {
    let height = 30.;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let pitch = f32::from(bounds.size.width) / links.len() as f32;
            let at = |x, y| bounds.origin + point(px(x), px(y));
            for (index, &edge) in links.iter().enumerate() {
                let Some(evidence @ (Evidence::Used | Evidence::Listed)) = edge else {
                    continue;
                };
                let measured = evidence == Evidence::Used;
                let inbound = index < center;
                let rank = center.abs_diff(index);
                let (start, end) = endpoints(pitch, index, center);
                let top = height - 9. - rank as f32 * 4.75;
                let mut path = PathBuilder::stroke(px(if measured { 1.8 } else { 1.35 }));
                path.move_to(at(start, height));
                path.line_to(at(start, top + 3.));
                path.line_to(at(start + 3., top));
                if measured {
                    path.line_to(at(end - 3., top));
                } else {
                    let mut d = start + 3.;
                    while d < end - 3. {
                        path.move_to(at(d, top));
                        path.line_to(at((d + 5.).min(end - 3.), top));
                        d += 8.;
                    }
                    path.move_to(at(end - 3., top));
                }
                path.line_to(at(end, top + 3.));
                path.line_to(at(end, height - 1.5));
                path.move_to(at(end - 4., height - 7.));
                path.line_to(at(end, height - 1.5));
                path.line_to(at(end + 4., height - 7.));
                if measured {
                    path.line_to(at(end - 4., height - 7.));
                    path.line_to(at(end, height - 4.));
                    path.line_to(at(end + 3., height - 7.));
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
    preview: bool,
    cx: &App,
) -> impl IntoElement {
    let active = matches!(node.action, Action::Current);
    let generated = matches!(node.action, Action::Generated);
    let disabled = generated || matches!(node.action, Action::Missing);
    let color = if active {
        colors::on_accent()
    } else if matches!(node.action, Action::Missing) {
        colors::warning()
    } else if node.evidence == Some(Evidence::Used) || node.selected {
        colors::accent()
    } else {
        colors::text_secondary()
    };
    let badge = node
        .frame
        .and_then(|id| tab.session.frame(id))
        .map(|f| analyzer_app::frame_badge(&tab.session, f))
        .unwrap_or(if generated { "" } else { "?" });
    let entry = node
        .frame
        .and_then(|id| services.previews.read(cx).image(tab, id, cx));
    let name = node
        .frame
        .map(|id| format!("#{}", id.0))
        .unwrap_or_else(|| {
            if generated {
                t!("ref_generated").into_owned()
            } else {
                t!("ref_missing").into_owned()
            }
        });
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
        .justify_center()
        .when(preview, |el| {
            el.child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .rounded(px(3.))
                    .overflow_hidden()
                    .child(picture(
                        entry.clone().flatten(),
                        if generated {
                            t!("ref_no_record")
                        } else if disabled {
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
    height: gpui::Pixels,
    cx: &App,
) -> impl IntoElement {
    let links = nodes.iter().map(|node| node.evidence).collect();
    let width = (nodes.len() as f32) * f32::from(metrics().small);
    let preview = height >= metrics().small * 3. + px(66.);
    div()
        .id("reference-diagram")
        .w_full()
        .h(height)
        .overflow_x_scroll()
        .flex_none()
        .child(
            div()
                .w_full()
                .h_full()
                .min_w(px(width * 8.7))
                .flex()
                .items_center()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .w_full()
                        .h_full()
                        .max_w(px(width * if preview { 15. } else { 11.5 }))
                        .flex()
                        .flex_col()
                        .when(nodes.len() > 1, |el| el.child(arcs(links, center)))
                        .child(
                            div()
                                .w_full()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .items_center()
                                .children(nodes.into_iter().enumerate().map(|(index, node)| {
                                    card(services, tab, node, index, preview, cx)
                                })),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_land_inside_the_receiver_and_longer_links_do_not_cross() {
        let pitch = 100.;
        for center in 0..=ReferenceWindow::PAGE {
            let mid = (center as f32 + 0.5) * pitch;
            for index in 0..center {
                let (start, end) = endpoints(pitch, index, center);
                assert!(start < end && (mid - 45. ..mid).contains(&end));
                if index + 1 < center {
                    assert!(end > endpoints(pitch, index + 1, center).1);
                }
            }
            for rank in 1..=ReferenceWindow::PAGE {
                let (start, end) = endpoints(pitch, center + rank, center);
                assert!((mid..mid + 45.).contains(&start));
                assert_eq!(end, mid + rank as f32 * pitch);
            }
        }
    }
}
