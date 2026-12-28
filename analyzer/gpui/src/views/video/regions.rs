//! Present bounded decoder evidence without interpreting private coding modes.
use analyzer_core::{
    AnalysisEntity, AnalysisSession, FrameId, ViewKind,
    presentation::{PictureId, PictureOutput},
};
use analyzer_playback::{
    dependencies::{Point, ReadRole},
    model::BlockRect,
    prediction::{TracePoint, UnitOrigin},
    reconstruction::{Component, ResidualSource},
    regions::{
        AlphaDelta, AlphaRunEvidence, Displacement, EvidenceError, RegionDetails, RegionProbe,
        SampleEvidence, SampleRows,
    },
};
use gpui::Div;

use super::{matrix::Grid, *};
use crate::{
    components::{heading, readout, segmented},
    design::layout::InspectorLayout,
    stores::viewport::BlockOverlay,
    widgets::inspector::{facts, group, note, value},
};

fn has_references(session: &AnalysisSession, id: FrameId) -> bool {
    crate::playback()
        .video_probes(session, id)
        .is_some_and(analyzer_playback::VideoProbes::supports_references)
}

pub(super) fn controls(
    services: &AppServices,
    video: &VideoViewport,
    session: &AnalysisSession,
    id: FrameId,
) -> Div {
    let viewport = services.viewport.clone();
    let mut choices = vec![
        (t!("video_picture"), BlockOverlay::Off),
        (t!("video_blocks"), BlockOverlay::Grid),
    ];
    if has_references(session, id) {
        choices.push((t!("video_motion"), BlockOverlay::Motion));
    }
    let selected = choices
        .iter()
        .find(|(_, v)| *v == video.blocks)
        .map_or(BlockOverlay::Off, |(_, v)| *v);
    segmented(
        "region-overlays",
        t!("video_layers"),
        selected,
        &choices,
        move |mode, _, cx| update_video(&viewport, cx, |v| v.blocks = mode),
    )
}

fn bounds(rect: BlockRect) -> String {
    format!(
        "{} × {} @ ({}, {})",
        rect.width, rect.height, rect.x, rect.y
    )
}

fn vector(mv: Displacement) -> String {
    format!(
        "({:+}, {:+}) / {} px",
        mv.delta[0], mv.delta[1], mv.denominator
    )
}

fn picture_link(
    services: &AppServices,
    session: &AnalysisSession,
    picture: Option<PictureId>,
    index: usize,
) -> Div {
    let placeholder = || div().text_xs().text_color(colors::text_muted()).child("—");
    let Some(id) = picture else {
        return placeholder();
    };
    let graph = session.presentation();
    let Some(picture) = graph.picture(id) else {
        return placeholder();
    };
    let Some(action) = graph.action(picture.producer) else {
        return placeholder();
    };
    let mut label = format!("P{} · #{}", id.0, action.record.0);
    if picture.output == PictureOutput::Hidden {
        label.push_str(&format!(" · {}", t!("region_hidden")));
    }
    let key = session.frame(action.record).and_then(|record| {
        let view = session
            .queries()
            .analyzers()?
            .views(record.codec.id()?)
            .iter()
            .find(|v| v.kind == ViewKind::Presentation)?;
        session.analysis_key(view.key, AnalysisEntity::Picture(id))
    });
    let Some(key) = key else {
        return div().text_xs().child(label);
    };
    let svc = services.clone();
    div().child(
        Button::new(("region-picture", index))
            .xsmall()
            .ghost()
            .label(label)
            .on_click(move |_, w, cx| svc.dispatch(AppCommand::SelectAnalysis(key), Some(w), cx)),
    )
}

fn references_panel(
    services: &AppServices,
    id: FrameId,
    details: &RegionDetails,
    layout: InspectorLayout,
    cx: &App,
) -> Div {
    let store = services.engine.read(cx);
    let session = &store.active_tab().session;
    let panel = group()
        .child(heading(t!("region_slot")))
        .child(note(t!("region_slot_use")));
    let slots = details.slots.iter().enumerate().map(|(n, slot)| {
        let active = slot.motion.is_some();
        let mut row = div()
            .flex_none()
            .flex()
            .flex_col()
            .p_1()
            .rounded_sm()
            .when(active, |r| r.bg(colors::selected()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(if active {
                                colors::text_primary()
                            } else {
                                colors::text_secondary()
                            })
                            .child(slot.name.clone()),
                    )
                    .child(picture_link(services, session, slot.before, n * 2))
                    .child(div().text_xs().text_color(colors::text_muted()).child("→"))
                    .child(picture_link(services, session, slot.after, n * 2 + 1)),
            );
        if let Some(mv) = slot.motion {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(vector(mv)),
            );
        }
        row
    });
    panel
        .child(
            div()
                .w_full()
                .grid()
                .grid_cols(layout.columns(200., details.slots.len()))
                .gap_1()
                .children(slots),
        )
        .child(users(services, id, details.picture, cx))
}

/// Hidden pictures can be referenced, but have no preview to probe.
pub(super) fn hidden(services: &AppServices, id: FrameId, cx: &App) -> Option<Div> {
    use analyzer_core::presentation::ActionKind;
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let session = &tab.session;
    let record = session.frame(id)?;
    if !has_references(session, id) || record.is_corrupted || record.is_error_propagated {
        return None;
    }
    let graph = session.presentation();
    let hidden = || {
        graph.actions_for_record(id).filter_map(|a| match a.kind {
            ActionKind::Reconstruct(p) if graph.picture(p)?.output == PictureOutput::Hidden => {
                Some((a.id, p))
            }
            _ => None,
        })
    };
    let selected = tab.selection.analysis.map(|s| s.entity);
    let picture = hidden()
        .find_map(|(action, p)| {
            (tab.decode_action == Some(action)
                || matches!(selected, Some(AnalysisEntity::Picture(k)) if k == p))
            .then_some(p)
            .or_else(|| {
                matches!(selected, Some(AnalysisEntity::Action(k)) if k == action).then_some(p)
            })
        })
        .or_else(|| {
            let mut hidden = hidden();
            let (_, single) = hidden.next()?;
            (hidden.next().is_none() && graph.has_display(id) == Some(false)).then_some(single)
        })?;
    Some(
        group()
            .child(heading(format!(
                "P{} · {}",
                picture.0,
                t!("presentation_hidden")
            )))
            .child(users(services, id, picture, cx)),
    )
}

fn users(services: &AppServices, id: FrameId, picture: PictureId, cx: &App) -> Div {
    let store = services.engine.read(cx);
    let session = &store.active_tab().session;
    let mut panel = div().flex_none().flex().flex_col().gap_1();
    let engine = services.engine.clone();
    let mut row = div()
        .flex()
        .items_center()
        .flex_wrap()
        .justify_between()
        .gap_1()
        .child(heading(t!("region_users")));
    if store.scan_running() {
        row = row.child(
            Button::new("stop-region-scan")
                .xsmall()
                .outline()
                .label(t!("ref_stop"))
                .disabled(store.scan_stopping())
                .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.stop_scan(cx))),
        );
    } else {
        row = row.child(
            Button::new("scan-region-users")
                .xsmall()
                .outline()
                .label(t!("ref_scan"))
                .disabled(store.engine.secondary_tab().is_some())
                .tooltip(
                    t!(
                        "ref_scan_hint",
                        limit = analyzer_runtime::reference_scan::MAX_PICTURES
                    )
                    .into_owned(),
                )
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.scan_gop(id, None, cx))
                }),
        );
    }
    panel = panel.child(row);
    if let Some(scan) = store.active_reference_scan() {
        let extent = references::extent(scan, store.scan_running());
        panel = panel.child(
            crate::components::readout("region-scan-extent", extent.clone()).child(note(extent)),
        );
        let users = scan.picture_users(picture);
        let mut links = div().id("region-users").flex().flex_wrap().gap_1();
        for (n, user) in users.iter().enumerate() {
            links = links.child(picture_link(services, session, Some(*user), n));
        }
        panel = panel.child(links);
        if users.is_empty() && scan.frames.iter().any(|r| r.status.is_verified()) {
            panel = panel.child(note(t!("region_none")));
        }
    } else {
        panel = panel.child(note(t!("ref_scan_needed")));
    }
    panel
}

fn syntax_button(
    services: &AppServices,
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    origin: UnitOrigin,
) -> Button {
    let svc = services.clone();
    Button::new(id)
        .xsmall()
        .outline()
        .label(label)
        .on_click(move |_, window, cx| {
            svc.dispatch(
                AppCommand::RevealUnitSource(origin.clone()),
                Some(window),
                cx,
            );
        })
}

fn alpha_panel(services: &AppServices, run: &AlphaRunEvidence) -> Div {
    let grid = match run.rows {
        SampleRows::Frame => t!("region_alpha_frame"),
        SampleRows::TopField => t!("block_top_field"),
        SampleRows::BottomField => t!("block_bottom_field"),
    };
    let delta = match run.difference {
        AlphaDelta::Signed(v) => t!("region_alpha_signed", delta = format!("{v:+}")),
        AlphaDelta::Modulo(v) => t!("region_alpha_modulo", delta = v),
    };
    let (x, y) = run.field_point;
    let bits = |o: &UnitOrigin| format!("{}..{}", o.bits.start, o.bits.end);
    group()
        .child(heading(t!("region_alpha")))
        .child(value(
            grid,
            format!("({x}, {y}) · {}", t!("video_slice", slice = run.slice)),
        ))
        .child(value(
            t!("region_alpha_value"),
            format!("{} · {} bit", run.sample.value, run.sample.bit_depth),
        ))
        .child(value(
            t!("region_alpha_base"),
            format!("{} · {delta}", run.base_value()),
        ))
        .child(value(
            t!("region_alpha_run"),
            t!(
                "region_alpha_extent",
                entry = run.entry,
                start = run.run.start,
                index = run.index_in_run(),
                length = run.run.len()
            ),
        ))
        .child(syntax_button(
            services,
            "region-alpha-difference",
            t!(
                "region_alpha_difference_bits",
                bits = bits(&run.difference_origin)
            )
            .into_owned(),
            run.difference_origin.clone(),
        ))
        .child(syntax_button(
            services,
            "region-alpha-run",
            t!("region_alpha_run_bits", bits = bits(&run.run_origin)).into_owned(),
            run.run_origin.clone(),
        ))
}

pub(super) fn inspect(
    services: &AppServices,
    id: FrameId,
    probe: &dyn RegionProbe,
    point: Point,
    panel_layout: InspectorLayout,
    cx: &App,
) -> Div {
    let mut panel = div().flex_none().flex().flex_col().w_full();
    let mut video = services.viewport.read(cx).video;
    let Some(details) = probe.details(point) else {
        return panel;
    };
    let mut fields = vec![(t!("pixel_prediction"), details.mode.to_owned())];
    if let Some(layout) = probe.layout(point) {
        fields.push((t!("region_predict"), bounds(layout.prediction)));
        fields.push((t!("region_transform"), bounds(layout.transform)));
    }
    fields.extend(
        details
            .fields
            .iter()
            .map(|(key, text)| ((*key).into(), text.clone())),
    );
    let mut block = group().child(facts(panel_layout, fields));
    if video.locked.is_none() {
        return panel.child(block.child(note(t!("pixel_help"))));
    }
    let layout = probe.plane_layout();
    if !layout.components().contains(&video.region_component) {
        video.region_component = Component::Y;
        video.region_coefficient = 0;
        video.region_input_page = 0;
    }
    let component = video.region_component;
    if let Some(origin) = probe.origin(TracePoint {
        visible: point,
        component,
    }) && origin
        .resolve(&services.engine.read(cx).active_tab().session)
        .is_some()
    {
        block = block.child(syntax_button(
            services,
            "region-source",
            t!("region_syntax").into_owned(),
            origin,
        ));
    }
    panel = panel.child(block);
    let store = services.engine.read(cx);
    if has_references(&store.active_tab().session, id) {
        panel = panel.child(references_panel(services, id, &details, panel_layout, cx));
    }
    let Some(DecodeState::Ready(frame)) = store.active_decode_state() else {
        return panel;
    };
    let Some(map) = frame.blocks.as_ref() else {
        return panel;
    };
    let crop = map.picture_geometry().crop;
    let coded = probe.coded_luma((point.0 + crop.x, point.1 + crop.y));
    let viewport = services.viewport.clone();
    if layout != frame.layout() {
        return panel.child(note(t!("region_unverified")));
    }
    let choices: Vec<_> = layout
        .components()
        .iter()
        .map(|&c| (frame.component_name(c), c))
        .collect();
    let mut sample = group()
        .id("region-sample")
        .child(heading(t!("region_samples")))
        .child(value(
            t!("region_coded"),
            format!(
                "{}, {} · {} bit",
                coded.0,
                coded.1,
                frame.source_bit_depth()
            ),
        ))
        .child(segmented(
            "region-component",
            t!("matrix_component"),
            component,
            &choices,
            move |c, _, cx| {
                update_video(&viewport, cx, |v| {
                    v.region_component = c;
                    v.region_input_page = 0;
                })
            },
        ));
    let depth = if probe.dependency_source().is_some() {
        let viewport = services.viewport.clone();
        let levels = (0..=analyzer_playback::dependencies::MAX_DEPTH)
            .map(|n| (n.to_string(), n))
            .collect::<Vec<_>>();
        sample = sample.child(heading(t!("trace_depth"))).child(segmented(
            "region-trace-depth",
            t!("trace_depth"),
            video.region_depth,
            &levels,
            move |depth, _, cx| update_video(&viewport, cx, |v| v.region_depth = depth),
        ));
        video.region_depth
    } else {
        0
    };
    let active = store.active_region(point, component, depth);
    if let Some(Ok(trace)) = active
        && let Some(alpha) = &trace.alpha
    {
        panel = panel.child(match alpha {
            Ok(run) => alpha_panel(services, run),
            Err(error) => group()
                .child(heading(t!("region_alpha")))
                .child(note(error.to_string())),
        });
    }
    let evidence = match probe.sample(point, component) {
        Err(EvidenceError::Budget | EvidenceError::NotCaptured)
            if probe.sample_replay().is_some() =>
        {
            match active {
                Some(Ok(result)) => Ok(result.sample.clone()),
                Some(Err(error)) => return panel.child(sample.child(note(error.to_string()))),
                None => return panel.child(sample.child(note(t!("region_loading")))),
            }
        }
        result => result,
    };
    match evidence {
        Ok(trace) => {
            let rect = trace.block.rect;
            let stride = rect.width.max(1);
            let position = (
                rect.x + trace.selected as u32 % stride,
                rect.y + trace.selected as u32 / stride,
            );
            if !trace.fields.is_empty() {
                sample = sample.child(facts(panel_layout, trace.fields.iter().cloned()));
            }
            if trace.resampling.is_some()
                && let Some(out) = probe
                    .plane_layout()
                    .point(component, (point.0 + crop.x, point.1 + crop.y))
            {
                sample = sample.child(value(
                    t!("region_output_position"),
                    format!("{}, {}", out.0, out.1),
                ));
            }
            sample = sample.child(value(
                format!("{} · X, Y", frame.component_name(component)),
                format!("{}, {}", position.0, position.1),
            ));
            panel = panel.child(sample);
            if depth > 0 {
                let session = &store.active_tab().session;
                let dependencies = match active {
                    Some(Ok(trace)) => match &trace.graph {
                        Some(Ok(graph)) => dependency_panel(services, session, graph),
                        Some(Err(error)) => note(error.to_string()),
                        None => note(t!("region_unverified")),
                    },
                    Some(Err(error)) => note(error.to_string()),
                    None => note(t!("region_loading")),
                };
                panel = panel.child(dependencies);
            }
            panel.child(samples(
                services,
                &store.active_tab().session,
                &video,
                crop,
                frame,
                trace,
                panel_layout,
            ))
        }
        Err(error) => panel.child(sample.child(note(match error {
            EvidenceError::NotCaptured => t!("region_no_samples"),
            EvidenceError::Budget => t!("region_budget"),
            EvidenceError::MissingReference => t!("pixel_no_source"),
            EvidenceError::OutsidePicture | EvidenceError::Unverified => t!("region_unverified"),
        }))),
    }
}

fn dependency_panel(
    services: &AppServices,
    session: &AnalysisSession,
    graph: &analyzer_playback::dependencies::regions::RegionGraph,
) -> Div {
    let projected = analyzer_app::project_region_dependencies(graph);
    let mut panel = group().child(heading(t!("trace_inputs")));
    for message in projected.notices {
        panel = panel.child(note(message));
    }
    for (i, step) in projected.steps.into_iter().enumerate() {
        panel = panel.child(
            div()
                .id(("region-trace-step", i))
                .child(picture_link(services, session, Some(step.picture), i))
                .child(value(step.sample, step.detail)),
        );
    }
    panel
}

#[derive(Clone, Copy)]
enum Surface {
    Samples,
    Coefficients,
    Dc,
    Stage(usize),
}

/// Matrices before and after horizontal resampling have different cell
/// positions. A padded column or row is readable but cannot move the lock.
fn visible_sample(
    rect: BlockRect,
    crop: BlockRect,
    layout: PlaneLayout,
    component: Component,
    rows: SampleRows,
    columns: Option<&[std::ops::Range<u32>]>,
    index: usize,
) -> Option<Point> {
    let stride = rect.width as usize;
    if stride == 0 || index / stride >= rect.height as usize {
        return None;
    }
    let col = index % stride;
    let x = if let Some(columns) = columns {
        let span = columns.get(col)?;
        if span.is_empty() {
            return None;
        }
        span.start
    } else {
        rect.x.checked_add(col as u32)?
    };
    let y = rect.y.checked_add((index / stride) as u32)?;
    layout.visible_luma(component, crop, (x, rows.display_row(y)?))
}

fn reading(read: &analyzer_playback::dependencies::SampleRead) -> Div {
    let mut at = format!("({}, {})", read.at.0, read.at.1);
    if let Some((x, y)) = read.extended_from {
        at = format!("({x}, {y}) → {at}");
    }
    let role = match read.role {
        ReadRole::Fir([a, b]) => format!("{a} × {b}"),
        other => format!("{other:?}"),
    };
    note(format!("{at}  ·  {}   [{role}]", read.value))
}

const PAGE: usize = 64;

fn pages(services: &AppServices, page: usize, count: usize) -> Div {
    let mut row = div().flex().gap_1().items_center();
    for (id, label, next) in [
        ("region-prev", "←", page.checked_sub(1)),
        ("region-next", "→", (page + 1 < count).then_some(page + 1)),
    ] {
        let viewport = services.viewport.clone();
        row = row.child(
            Button::new(id)
                .xsmall()
                .ghost()
                .label(label)
                .disabled(next.is_none())
                .on_click(move |_, _, cx| {
                    if let Some(n) = next {
                        update_video(&viewport, cx, |v| v.region_input_page = n);
                    }
                }),
        );
    }
    row.child(note(format!("{} / {count}", page + 1)))
}

fn samples(
    services: &AppServices,
    session: &AnalysisSession,
    video: &VideoViewport,
    crop: BlockRect,
    frame: &DecodedVideoFrame,
    trace: SampleEvidence,
    panel_layout: InspectorLayout,
) -> Div {
    let depth = frame.source_bit_depth();
    let layout = frame.layout();
    let block = &trace.block;
    let rect = block.rect;
    let i = trace.selected;
    let mut panel = group();
    let Some(area) = rect.width.checked_mul(rect.height).map(|n| n as usize) else {
        return panel.child(note(t!("region_unverified")));
    };
    if i >= area
        || block.predictor.len() != area
        || block.residual.len() != area
        || block.pre_filter.len() != area
        || trace.stages.iter().enumerate().any(|(n, s)| {
            let (r, index) = trace.stage_grid(n);
            r.width.checked_mul(r.height).map(|a| a as usize) != Some(s.values.len())
                || index >= s.values.len()
        })
    {
        return panel.child(note(t!("region_unverified")));
    }
    let get = |plane: &[u16]| plane[i];
    let predicted = get(&block.predictor);
    let residual = block.residual[i];
    let mut current = get(&block.pre_filter);
    let sum = i32::from(predicted) + residual;
    panel = panel
        .child(value(
            t!("recon_sum"),
            format!("{predicted}  {residual:+}  =  {sum}"),
        ))
        .child(value(t!("region_before"), current.to_string()));
    if trace.stages.is_empty() {
        panel = panel.child(note(t!("region_no_filter")));
    }
    for (n, stage) in trace.stages.iter().enumerate() {
        let after = stage.values[trace.stage_grid(n).1];
        panel = panel.child(value(
            t!(
                "region_changed",
                stage = stage.name,
                delta = format!("{:+}", i32::from(after) - i32::from(current))
            )
            .into_owned(),
            after.to_string(),
        ));
        current = after;
    }
    let component = video.region_component;
    if rect.width > 8
        || rect.height > 8
        || trace.resampling.as_ref().is_some_and(|r| r.rect.width > 8)
    {
        let viewport = services.viewport.clone();
        panel = panel.child(segmented(
            "region-zoom",
            t!("region_matrix"),
            video.region_zoom,
            &[(t!("region_entire").as_ref(), false), ("4 × 4", true)],
            move |zoom, _, cx| update_video(&viewport, cx, |v| v.region_zoom = zoom),
        ));
    }
    let rows = trace.rows;
    let selected_coefficient = video.region_coefficient;
    // A matrix may share its caption with a scalar or another prediction input.
    // Identify the rendered cells independently of translated labels.
    let mut grid_count = 0usize;
    let columns = (panel_layout.content / 140.).floor().clamp(1., 4.) as u16;
    let extent = panel_layout.column_width(columns, 8.).min(225.);
    let mut grid =
        |title: String, values: Vec<i32>, signed: bool, surface: Surface, marker: Option<usize>| {
            let viewport = services.viewport.clone();
            let coeff = matches!(surface, Surface::Coefficients | Surface::Dc);
            let output = match surface {
                Surface::Stage(n) => trace.resampling.as_ref().filter(|s| n >= s.first_stage),
                _ => None,
            };
            let columns = if !coeff && output.is_none() {
                trace.resampling.as_ref().map(|r| r.columns.clone())
            } else {
                None
            };
            let (rect, index) = output.map_or((rect, i), |s| (s.rect, s.selected));
            let side = if matches!(surface, Surface::Dc) {
                values.len().isqrt()
            } else {
                rect.width as usize
            };
            let selected = if coeff {
                selected_coefficient.min(values.len().saturating_sub(1))
            } else {
                index
            };
            let detail = values
                .get(selected)
                .map(ToString::to_string)
                .unwrap_or_default();
            let native = Grid {
                side: extent,
                columns: side,
                values,
                selected,
                marker,
                zoom: (side > 8 || rect.height > 8) && video.region_zoom,
                separate_dc: false,
            };
            grid_count += 1;
            let caption = format!("{title} · {detail}");
            div()
                .flex_none()
                .w(px(extent))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    readout(("region-matrix", grid_count), caption.clone())
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .child(caption),
                )
                .child(native.render(signed, depth, move |index, cx| {
                    update_video(&viewport, cx, |v| {
                        if coeff {
                            v.region_coefficient = index;
                            return;
                        }
                        if let Some(at) = visible_sample(
                            rect,
                            crop,
                            layout,
                            component,
                            rows,
                            columns.as_deref(),
                            index,
                        ) {
                            v.locked = Some(at);
                            v.region_input_page = 0;
                        }
                    })
                }))
        };
    let unsigned = |v: &[u16]| v.iter().copied().map(i32::from).collect();
    let matrices = || div().w_full().flex_none().flex().flex_wrap().gap_2().py_1();
    if let Some(error) = trace.input_error {
        panel = panel
            .child(heading(t!("region_taps")))
            .child(note(match error {
                EvidenceError::NotCaptured => t!("region_no_samples"),
                EvidenceError::Budget => t!("region_budget"),
                EvidenceError::MissingReference => t!("pixel_no_source"),
                EvidenceError::Unverified | EvidenceError::OutsidePicture => {
                    t!("region_inputs_unverified")
                }
            }));
    }
    for (index, input) in trace.inputs.iter().enumerate() {
        let mut source = div()
            .id(("region-input", index))
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1();
        if let Some(id) = input.picture {
            source = source.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(heading(t!("region_source")))
                    .child(picture_link(services, session, Some(id), index)),
            );
        }
        if let Some(text) = &input.note {
            source =
                source.child(readout("predictor-details", text.clone()).child(note(text.clone())));
        }
        if let Some(v) = input.prediction {
            source = source.child(value(t!("recon_prediction"), v.to_string()));
        }
        if let Some(mv) = input.motion {
            source = source.child(value(t!("region_chroma"), vector(mv)));
        }
        if let Some(patch) = &input.source_patch {
            let output = trace
                .stages
                .last()
                .map_or(block.pre_filter.as_slice(), |step| &step.values);
            source = source.child(
                matrices()
                    .child(grid(
                        t!("region_source").into_owned(),
                        unsigned(patch),
                        false,
                        Surface::Samples,
                        None,
                    ))
                    .child(grid(
                        t!("region_output").into_owned(),
                        unsigned(output),
                        false,
                        Surface::Stage(trace.stages.len().saturating_sub(1)),
                        None,
                    )),
            );
        }
        if !input.reads.is_empty() || !input.defaults.is_empty() {
            source = source.child(heading(format!(
                "{} · {:?}",
                t!("region_taps"),
                input.component
            )));
        }
        if !input.reads.is_empty() {
            source = source.child(note(t!("region_taps_note")));
        }
        let count = input.reads.len().div_ceil(PAGE);
        let page = if video.expand_inputs {
            video.region_input_page.min(count.saturating_sub(1))
        } else {
            0
        };
        if video.expand_inputs && count > 1 {
            source = source.child(pages(services, page, count));
        }
        let limit = if video.expand_inputs { PAGE } else { 4 };
        source = source.children(
            input
                .reads
                .iter()
                .skip(page * PAGE)
                .take(limit)
                .map(reading),
        );
        for (role, sample) in &input.defaults {
            source = source.child(note(format!(
                "{}  ·  {role:?}  ·  {sample}",
                t!("region_default")
            )));
        }
        if input.reads.len() > 4 {
            let viewport = services.viewport.clone();
            source = source.child(
                Button::new("region-inputs")
                    .xsmall()
                    .ghost()
                    .label(if video.expand_inputs {
                        t!("region_collapse").into_owned()
                    } else {
                        t!("region_extended", count = input.reads.len()).into_owned()
                    })
                    .on_click(move |_, _, cx| {
                        update_video(&viewport, cx, |v| {
                            v.expand_inputs = !v.expand_inputs;
                            v.region_input_page = 0;
                        })
                    }),
            );
        }
        panel = panel.child(source);
    }
    if let Some(mapping) = &trace.resampling {
        panel = panel
            .child(heading(t!("region_resample")))
            .child(note(t!("region_taps_note")))
            .children(mapping.reads.iter().map(reading));
    }
    if let Some(dc) = &block.dc {
        panel = panel.child(heading(t!("recon_dc"))).child(
            matrices()
                .child(grid(
                    t!("region_coefficients").into_owned(),
                    dc.levels.clone(),
                    true,
                    Surface::Dc,
                    None,
                ))
                .child(grid(
                    t!("recon_dequantized").into_owned(),
                    dc.dequantized.clone(),
                    true,
                    Surface::Dc,
                    None,
                ))
                .child(grid(
                    t!("region_dc_output").into_owned(),
                    dc.hadamard.clone(),
                    true,
                    Surface::Dc,
                    Some(dc.selected),
                )),
        );
    }
    if let ResidualSource::CrossComponent { scale, .. } = &block.source {
        panel = panel.child(note(t!("recon_cross_component", scale = *scale)));
    }
    match &block.source {
        ResidualSource::Coded(tx)
        | ResidualSource::CrossComponent {
            transform: Some(tx),
            ..
        } => {
            let mut tx_grid = matrices().child(grid(
                t!("region_coefficients").into_owned(),
                tx.levels.clone(),
                true,
                Surface::Coefficients,
                None,
            ));
            if let Some(dq) = &tx.dequantized {
                tx_grid = tx_grid.child(grid(
                    t!("recon_dequantized").into_owned(),
                    dq.clone(),
                    true,
                    Surface::Coefficients,
                    None,
                ));
            }
            panel = panel
                .child(heading(format!(
                    "{} · {} × {}",
                    match tx.kind {
                        analyzer_playback::reconstruction::TransformKind::Named(name) =>
                            name.to_string(),
                        kind => format!("{kind:?}"),
                    },
                    rect.width,
                    rect.height
                )))
                .child(tx_grid);
        }
        ResidualSource::Skip => panel = panel.child(note(t!("recon_skipped"))),
        ResidualSource::Uncoded => panel = panel.child(note(t!("region_zero"))),
        _ => {}
    }
    let mut stages = matrices()
        .child(grid(
            t!("recon_prediction").into_owned(),
            unsigned(&block.predictor),
            false,
            Surface::Samples,
            None,
        ))
        .child(grid(
            t!("recon_residual").into_owned(),
            block.residual.clone(),
            true,
            Surface::Samples,
            None,
        ))
        .child(grid(
            t!("region_before").into_owned(),
            unsigned(&block.pre_filter),
            false,
            Surface::Samples,
            None,
        ));
    for (n, stage) in trace.stages.iter().enumerate() {
        stages = stages.child(grid(
            stage.name.into(),
            unsigned(&stage.values),
            false,
            Surface::Stage(n),
            None,
        ));
    }
    panel.child(stages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_resize_matrix_cells_map_to_visible_columns_and_never_padding() {
        let crop = BlockRect {
            x: 0,
            y: 0,
            width: 11,
            height: 8,
        };
        let rect = BlockRect {
            x: 4,
            y: 0,
            width: 4,
            height: 4,
        };
        for (rows, y) in [(SampleRows::TopField, 6), (SampleRows::BottomField, 7)] {
            assert_eq!(
                visible_sample(
                    rect,
                    crop,
                    PlaneLayout::Yuv422,
                    Component::Cb,
                    rows,
                    None,
                    13
                ),
                Some((10, y))
            );
            let crop = BlockRect { height: 7, ..crop };
            assert_eq!(
                visible_sample(
                    rect,
                    crop,
                    PlaneLayout::Yuv422,
                    Component::Cb,
                    rows,
                    None,
                    13
                ),
                (y == 6).then_some((10, 6))
            );
        }
        let spans = [6..8, 8..9, 9..11, 11..11];
        assert_eq!(
            visible_sample(
                rect,
                crop,
                PlaneLayout::Yuv420,
                Component::Y,
                SampleRows::Frame,
                Some(&spans),
                6
            ),
            Some((9, 1))
        );
        assert_eq!(
            visible_sample(
                rect,
                crop,
                PlaneLayout::Yuv420,
                Component::Y,
                SampleRows::Frame,
                Some(&spans),
                7
            ),
            None
        );
        assert_eq!(
            visible_sample(
                rect,
                crop,
                PlaneLayout::Yuv420,
                Component::Y,
                SampleRows::Frame,
                Some(&spans),
                16
            ),
            None
        );
        let out = BlockRect {
            x: 6,
            width: 5,
            ..rect
        };
        assert_eq!(
            visible_sample(
                out,
                crop,
                PlaneLayout::Yuv420,
                Component::Y,
                SampleRows::Frame,
                None,
                9
            ),
            Some((10, 1))
        );
        assert_eq!(
            visible_sample(
                rect,
                crop,
                PlaneLayout::Yuv420,
                Component::Cb,
                SampleRows::Frame,
                None,
                5
            ),
            Some((10, 2))
        );
        assert_eq!(
            visible_sample(
                rect,
                crop,
                PlaneLayout::Yuv420,
                Component::Cr,
                SampleRows::Frame,
                None,
                6
            ),
            None
        );
    }
}
