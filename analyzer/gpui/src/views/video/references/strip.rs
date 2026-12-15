use super::*;

pub(in crate::views::video) fn initial_view(
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
) -> ReferenceViewport {
    ReferenceViewport::new(
        tab.session.source_id,
        graph.frame,
        graph.slice().map(|s| s.sub_unit_id),
    )
}

pub(in crate::views::video) fn render_strip(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
    usage: Option<&ReferenceUsage>,
    cx: &App,
) -> AnyElement {
    let pairing = services
        .engine
        .read(cx)
        .active_pair()
        .and_then(|pair| pair.comparison.reference());
    let slice_index = pairing.map(|s| s.slice).or(graph.slice_index);
    let viewport = services.viewport.clone();
    let view = initial_view(tab, graph);
    let tooltip = detail(graph);
    let can_pair = matches!(
        services.engine.read(cx).active_decode_state(),
        Some(analyzer_decode::DecodeState::Ready(_))
    );
    let mut strip = div()
        .id(("video-reference-lists", graph.frame.0 as usize))
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap_1()
        .overflow_x_scroll()
        .child(
            div()
                .id("reference-summary")
                .flex_none()
                .whitespace_nowrap()
                .text_color(colors::text_secondary())
                .child(graph.picture.to_string())
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)),
        );
    if let Some(i) = slice_index
        && let Some(slice) = graph.picture.slices.get(i)
    {
        strip = strip.child(div().flex_none().whitespace_nowrap().child(format!(
            "· Slice {}/{} · {:?}{}",
            i + 1,
            graph.picture.slices.len(),
            slice.slice_type,
            if slice.dependent { " (dependent)" } else { "" }
        )));
        for (list, slots) in slice
            .lists
            .iter()
            .enumerate()
            .filter(|(_, list)| !list.is_empty())
        {
            strip = strip.child(
                div()
                    .flex_none()
                    .ml_1()
                    .text_color(colors::config())
                    .child(format!("L{list}")),
            );
            for (index, id) in slots.iter().enumerate() {
                strip = if let Some(id) = id {
                    let slot = ReferenceSlot {
                        slice: i,
                        list,
                        index,
                    };
                    let readout = slot_readout(tab, usage, slot, *id, can_pair);
                    let button = Button::new((
                        if list == 0 {
                            "reference-l0"
                        } else {
                            "reference-l1"
                        },
                        index,
                    ))
                    .xsmall()
                    .flex_none();
                    if can_pair {
                        let engine = services.engine.clone();
                        let button = button
                            .label(format!("[{index}] {}", readout.label))
                            .tooltip(readout.hint)
                            .selected(Some(slot) == pairing)
                            .toggled(Some(slot) == pairing)
                            .on_click(move |_, _, cx| {
                                engine.update(cx, |store, cx| store.compare_reference(slot, cx));
                            });
                        strip.child(if Some(slot) == pairing {
                            button.primary()
                        } else {
                            button.outline()
                        })
                    } else {
                        strip.child(jump(
                            services,
                            button.outline().label(readout.label).tooltip(readout.hint),
                            EntityAnchor::Frame(*id),
                        ))
                    }
                } else {
                    strip.child(missing(graph, format!("L{list}[{index}]"), true))
                };
            }
        }
    }
    let row = div()
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .child(strip);
    let engine = services.engine.clone();
    let compare = super::super::paired::initial_slot(services, graph, cx);
    let can_show_graph = tab.analysis_view == analyzer_app::AnalysisView::Video;
    let graph_open = tab.video_focus.graph.is_some();
    let svc = services.clone();
    row.when_some(compare.or(pairing), |row, slot| {
        let comparing = pairing.is_some();
        let control = Button::new("pair-reference")
            .label(if comparing { "Close ref" } else { "Compare ref" })
            .xsmall()
            .outline()
            .flex_none()
            .tooltip(if comparing {
                "Close the reference comparison and keep the current picture"
            } else {
                "Show a reference beside this picture. Selecting a slot keeps the current picture in place."
            })
            .on_click(move |_, _, cx| {
                engine.update(cx, |store, cx| {
                    if comparing {
                        store.dispatch(AppCommand::SetVideoComparison(None), None, cx);
                    } else {
                        store.compare_reference(slot, cx)
                    }
                })
            });
        row.child(control)
    })
    .when(can_show_graph, |row| {
        let control = Button::new("reference-graph")
            .label("References")
            .xsmall()
            .outline()
            .flex_none()
            .selected(graph_open)
            .toggled(graph_open)
            .tooltip("Inspect reference sources, measured use and later pictures")
            .on_click(move |_, window, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.video.reference_graph = (!graph_open).then_some(view);
                    cx.notify();
                });
                let scope = (!graph_open).then_some(ReferenceScope::Picture);
                svc.dispatch(AppCommand::SetReferenceScope(scope), Some(window), cx);
            });
        row.child(control)
    })
    .into_any_element()
}
