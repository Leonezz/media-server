//! Present bounded decoder evidence without interpreting private coding modes.
use analyzer_core::{AnalysisEntity, AnalysisSession, FrameId, ViewKind, presentation::PictureId};
use analyzer_playback::{
    dependencies::{Point, ReadRole},
    model::BlockRect,
    reconstruction::{Component, ResidualSource},
    regions::{Displacement, EvidenceError, RegionDetails, RegionProbe, SampleEvidence},
};
use gpui::Div;

use super::{matrix::Grid, *};
use crate::{
    components::{heading, segmented},
    stores::viewport::BlockOverlay,
    widgets::inspector::{group, note, value},
};

pub(super) fn controls(services: &AppServices, video: &VideoViewport) -> Div {
    let viewport = services.viewport.clone();
    let selected = match video.blocks {
        BlockOverlay::Grid | BlockOverlay::Motion => video.blocks,
        _ => BlockOverlay::Off,
    };
    segmented(
        "region-overlays",
        t!("video_layers"),
        selected,
        &[
            (t!("video_picture"), BlockOverlay::Off),
            (t!("video_blocks"), BlockOverlay::Grid),
            (t!("video_motion"), BlockOverlay::Motion),
        ],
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
    let Some(action) = graph.picture(id).and_then(|p| graph.action(p.producer)) else {
        return placeholder();
    };
    let mut label = format!("P{} · #{}", id.0, action.record.0);
    if action.display.is_none() {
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

fn references_panel(services: &AppServices, id: FrameId, details: &RegionDetails, cx: &App) -> Div {
    let store = services.engine.read(cx);
    let session = &store.active_tab().session;
    let mut panel = group()
        .child(heading(t!("region_slot")))
        .child(note(t!("region_slot_use")));
    for (n, slot) in details.slots.iter().enumerate() {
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
        panel = panel.child(row);
    }
    panel.child(users(services, id, details.picture, cx))
}

/// Hidden pictures can be referenced, but have no preview to probe.
pub(super) fn hidden(services: &AppServices, id: FrameId, cx: &App) -> Option<Div> {
    use analyzer_core::presentation::ActionKind;
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let session = &tab.session;
    let record = session.frame(id)?;
    crate::playback().video_provider(record.codec.id()?)?;
    if record.is_corrupted || record.is_error_propagated {
        return None;
    }
    let graph = session.presentation();
    let hidden = || {
        graph.actions_for_record(id).filter_map(|a| match a.kind {
            ActionKind::Reconstruct(p) if a.display.is_none() => Some((a.id, p)),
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
        let extent = references::extent(scan);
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

pub(super) fn inspect(
    services: &AppServices,
    id: FrameId,
    probe: &dyn RegionProbe,
    point: Point,
    cx: &App,
) -> Div {
    let mut panel = div().flex_none().flex().flex_col().w_full();
    let video = services.viewport.read(cx).video;
    let Some(details) = probe.details(point) else {
        return panel;
    };
    let mut block = group().child(value(t!("pixel_prediction"), details.mode));
    if let Some(layout) = probe.layout(point) {
        block = block
            .child(value(t!("region_predict"), bounds(layout.prediction)))
            .child(value(t!("region_transform"), bounds(layout.transform)));
    }
    for (key, text) in &details.fields {
        block = block.child(value(*key, text.clone()));
    }
    panel = panel.child(block);
    if video.locked.is_none() {
        return panel.child(group().child(note(t!("pixel_help"))));
    }
    panel = panel.child(references_panel(services, id, &details, cx));
    let store = services.engine.read(cx);
    let Some(DecodeState::Ready(frame)) = store.active_decode_state() else {
        return panel;
    };
    let Some(map) = frame.blocks.as_ref() else {
        return panel;
    };
    let crop = map.picture_geometry().crop;
    let coded = (point.0 + crop.x, point.1 + crop.y);
    let viewport = services.viewport.clone();
    let component = video.region_component;
    let mut sample = group()
        .id("region-sample")
        .child(heading(t!("region_samples")))
        .child(value(
            t!("region_coded"),
            format!("{}, {} · {} bit", coded.0, coded.1, frame.source_bit_depth),
        ))
        .child(segmented(
            "region-component",
            t!("matrix_component"),
            component,
            &[
                ("Y", Component::Y),
                ("Cb", Component::Cb),
                ("Cr", Component::Cr),
            ],
            move |c, _, cx| update_video(&viewport, cx, |v| v.region_component = c),
        ));
    match probe.sample(point, component) {
        Ok(trace) => {
            let position = component.point(coded);
            sample = sample.child(value(
                format!("{component:?} · X, Y"),
                format!("{}, {}", position.0, position.1),
            ));
            panel.child(sample).child(samples(
                services,
                &video,
                crop,
                frame.source_bit_depth,
                trace,
            ))
        }
        Err(error) => panel.child(sample.child(note(match error {
            EvidenceError::Budget => t!("region_budget"),
            EvidenceError::MissingReference => t!("pixel_no_source"),
            EvidenceError::OutsidePicture | EvidenceError::Unverified => t!("region_unverified"),
        }))),
    }
}

fn samples(
    services: &AppServices,
    video: &VideoViewport,
    crop: BlockRect,
    depth: u8,
    trace: SampleEvidence,
) -> Div {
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
        || trace.stages.iter().any(|s| s.values.len() != area)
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
    for stage in &trace.stages {
        let after = get(&stage.values);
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
    if rect.width > 8 || rect.height > 8 {
        let viewport = services.viewport.clone();
        panel = panel.child(segmented(
            "region-zoom",
            t!("region_matrix"),
            video.region_zoom,
            &[(t!("region_entire").as_ref(), false), ("4 × 4", true)],
            move |zoom, _, cx| update_video(&viewport, cx, |v| v.region_zoom = zoom),
        ));
    }
    let selected_coefficient = video.region_coefficient;
    let scale = if component == Component::Y { 1 } else { 2 };
    let grid =
        |title: String, values: Vec<i32>, signed: bool, coeff: bool, marker: Option<usize>| {
            let viewport = services.viewport.clone();
            let side = values.len().isqrt();
            let selected = if coeff {
                selected_coefficient.min(values.len().saturating_sub(1))
            } else {
                i
            };
            let detail = values
                .get(selected)
                .map(ToString::to_string)
                .unwrap_or_default();
            let native = Grid {
                width: 128.,
                height: 104.,
                side,
                values,
                selected,
                marker,
                zoom: side > 8 && video.region_zoom,
                separate_dc: false,
            };
            div()
                .flex_none()
                .w(px(128.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .child(format!("{title} · {detail}")),
                )
                .child(native.render(signed, depth, move |index, cx| {
                    update_video(&viewport, cx, |v| {
                        if coeff {
                            v.region_coefficient = index;
                            return;
                        }
                        let x = (rect.x + (index % side) as u32) * scale;
                        let y = (rect.y + (index / side) as u32) * scale;
                        if x >= crop.x
                            && x - crop.x < crop.width
                            && y >= crop.y
                            && y - crop.y < crop.height
                        {
                            v.locked = Some((x - crop.x, y - crop.y));
                        }
                    })
                }))
        };
    let unsigned = |v: &[u16]| v.iter().copied().map(i32::from).collect();
    let matrices = || div().flex_none().flex().flex_wrap().gap_2().py_1();
    for (index, input) in trace.inputs.iter().enumerate() {
        let mut source = div()
            .id(("region-input", index))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1();
        if let Some(id) = input.picture {
            source = source.child(heading(format!("{} · P{}", t!("region_source"), id.0)));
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
                        false,
                        None,
                    ))
                    .child(grid(
                        t!("region_output").into_owned(),
                        unsigned(output),
                        false,
                        false,
                        None,
                    )),
            );
        }
        source = source.child(heading(t!("region_taps")));
        if !input.reads.is_empty() {
            source = source.child(note(t!("region_taps_note")));
        }
        let limit = if video.expand_inputs {
            input.reads.len()
        } else {
            4
        };
        for read in input.reads.iter().take(limit) {
            let mut at = format!("({}, {})", read.at.0, read.at.1);
            if let Some((x, y)) = read.extended_from {
                at = format!("({x}, {y}) → {at}");
            }
            let role = match read.role {
                ReadRole::Fir([a, b]) => format!("{a} × {b}"),
                other => format!("{other:?}"),
            };
            source = source.child(note(format!("{at}  ·  {}   [{role}]", read.value)));
        }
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
                        update_video(&viewport, cx, |v| v.expand_inputs = !v.expand_inputs)
                    }),
            );
        }
        panel = panel.child(source);
    }
    if let Some(dc) = &block.dc {
        panel = panel.child(heading(t!("recon_dc"))).child(
            matrices()
                .child(grid(
                    t!("region_coefficients").into_owned(),
                    dc.levels.clone(),
                    true,
                    true,
                    None,
                ))
                .child(grid(
                    t!("recon_dequantized").into_owned(),
                    dc.dequantized.clone(),
                    true,
                    true,
                    None,
                ))
                .child(grid(
                    t!("region_dc_output").into_owned(),
                    dc.hadamard.clone(),
                    true,
                    true,
                    Some(dc.selected),
                )),
        );
    }
    match &block.source {
        ResidualSource::Coded(tx) => {
            let mut tx_grid = matrices().child(grid(
                t!("region_coefficients").into_owned(),
                tx.levels.clone(),
                true,
                true,
                None,
            ));
            if let Some(dq) = &tx.dequantized {
                tx_grid = tx_grid.child(grid(
                    t!("recon_dequantized").into_owned(),
                    dq.clone(),
                    true,
                    true,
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
            false,
            None,
        ))
        .child(grid(
            t!("recon_residual").into_owned(),
            block.residual.clone(),
            true,
            false,
            None,
        ))
        .child(grid(
            t!("region_before").into_owned(),
            unsigned(&block.pre_filter),
            false,
            false,
            None,
        ));
    for stage in &trace.stages {
        stages = stages.child(grid(
            stage.name.into(),
            unsigned(&stage.values),
            false,
            false,
            None,
        ));
    }
    panel.child(stages)
}
