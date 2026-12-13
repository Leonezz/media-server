//! A pair of local matrices over the same locked replay. Keep large blocks
//! on a single canvas instead of creating an element for each sample.

use std::{cell::Cell, rc::Rc};

use analyzer_app::{BlockMatrix, MatrixStage, ReconstructionSelection, project_reconstruction};
use analyzer_core::{prediction::PredictionTrace, reconstruction::Component};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, StatefulInteractiveElement as _, Styled, TextAlign, Window,
    assets::IconName, canvas, div, fill, outline, point, prelude::FluentBuilder, px, rgb, size,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
};

use crate::{stores::AppServices, theme::colors};

const GRID: f32 = 160.;

fn select(services: &AppServices, selection: ReconstructionSelection, cx: &mut App) {
    services.engine.update(cx, |store, cx| {
        store.show_prediction_page(Some(selection), cx)
    });
}

fn toggle(
    services: &AppServices,
    button: Button,
    active: bool,
    next: ReconstructionSelection,
) -> Button {
    let svc = services.clone();
    let button = button
        .selected(active)
        .on_click(move |_, _, cx| select(&svc, next, cx));
    if active {
        button.primary()
    } else {
        button.outline()
    }
}

fn component_picker(services: &AppServices, selection: ReconstructionSelection) -> ButtonGroup {
    let mut group = ButtonGroup::new("reconstruction-component").xsmall();
    for (component, name) in [
        (Component::Y, "Y"),
        (Component::Cb, "Cb"),
        (Component::Cr, "Cr"),
    ] {
        let button = Button::new(("component", component as usize)).label(name);
        group = group.child(toggle(
            services,
            button,
            component == selection.component,
            selection.component(component),
        ));
    }
    group
}

fn stage_tip(stage: MatrixStage) -> &'static str {
    match stage {
        MatrixStage::Prediction => "Native prediction before adding the residual",
        MatrixStage::Inverse => "Values before residual rotation or differential reconstruction",
        MatrixStage::Residual => "Signed output added to the prediction before clipping",
        MatrixStage::PreFilter => "Reconstructed samples before in-loop filtering",
        MatrixStage::Levels => "Signed levels in raster layout · Arrows follow scan order",
        MatrixStage::Dequant => "Scaled coefficients entering the inverse step",
        MatrixStage::DcLevels => "Separately coded AVC DC levels",
        MatrixStage::Hadamard => "DC group after the Hadamard transform",
        MatrixStage::DcOutput => "Scaled DC outputs · The gold cell feeds this block",
    }
}

#[derive(Clone, Copy)]
struct Scale {
    signed: bool,
    peak: f32,
}

impl Scale {
    fn new(stage: MatrixStage, values: &[i32], depth: u8) -> Self {
        let signed = !matches!(stage, MatrixStage::Prediction | MatrixStage::PreFilter);
        let peak = if signed {
            values
                .iter()
                .map(|v| v.unsigned_abs())
                .max()
                .unwrap_or(0)
                .max(1)
        } else {
            (1u32 << depth) - 1
        };
        Self {
            signed,
            peak: peak as f32,
        }
    }

    fn color(self, value: i32) -> (Hsla, Hsla) {
        if !self.signed {
            let t = (value as f32 / self.peak).clamp(0., 1.);
            let gray = (t * 255.).round() as u32;
            return (
                rgb(gray * 0x010101).into(),
                if t > 0.53 {
                    colors::bg_canvas()
                } else {
                    colors::text_primary()
                },
            );
        }
        let t = (value.unsigned_abs() as f32 / self.peak).sqrt();
        let color = if value < 0 { 0x126098 } else { 0x965124 };
        let blend = |shift: u32| {
            let start = ((0x1c2029u32 >> shift) & 255) as f32;
            let end = ((color >> shift) & 255u32) as f32;
            ((start + (end - start) * t).round() as u32) << shift
        };
        let fg = if value == 0 {
            colors::text_secondary()
        } else {
            colors::text_primary()
        };
        (rgb(blend(16) | blend(8) | blend(0)).into(), fg)
    }
}

fn hit(bounds: Bounds<Pixels>, position: Point<Pixels>, n: usize) -> Option<usize> {
    let col = f32::from(position.x - bounds.origin.x) / f32::from(bounds.size.width);
    let row = f32::from(position.y - bounds.origin.y) / f32::from(bounds.size.height);
    if !(0.0..1.0).contains(&col) || !(0.0..1.0).contains(&row) {
        return None;
    }
    Some((row * n as f32) as usize * n + (col * n as f32) as usize)
}

/// A zoomed grid follows the selected 4×4 tile. Cursors always keep their
/// full-block raster indices, including when stepping across a tile edge.
#[derive(Clone, Copy)]
struct GridWindow {
    stride: usize,
    side: usize,
    start: usize,
}

impl GridWindow {
    fn new(stride: usize, selected: usize, zoom: bool) -> Self {
        let side = if zoom { stride.min(4) } else { stride };
        let x = selected % stride / side * side;
        let y = selected / stride / side * side;
        Self {
            stride,
            side,
            start: y * stride + x,
        }
    }

    fn raster(self, i: usize) -> usize {
        self.start + i / self.side * self.stride + i % self.side
    }

    fn local(self, i: usize) -> Option<usize> {
        let offset = i.checked_sub(self.start)?;
        let (x, y) = (offset % self.stride, offset / self.stride);
        (x < self.side && y < self.side).then_some(y * self.side + x)
    }
}

fn draw_label(
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
    text: String,
    color: Hsla,
) {
    let mut style = window.text_style();
    style.color = color;
    let font = if bounds.size.width >= px(32.) {
        px(11.)
    } else {
        px(10.)
    };
    let shape = |text: String, font| {
        let run = style.to_run(text.len());
        window
            .text_system()
            .shape_line(text.into(), font, &[run], None)
    };
    let mut line = shape(text, font);
    if line.width() + px(2.) > bounds.size.width {
        // A blank cell looks like a missing observation. Keep the full value
        // in the readout and allow zooming without rounding the number.
        line = shape("…".to_owned(), font);
    }
    let origin = point(
        bounds.center().x - line.width() * 0.5,
        bounds.center().y - px(7.),
    );
    let _ = line.paint(origin, px(14.), TextAlign::Left, None, window, cx);
}

fn grid(
    services: &AppServices,
    selection: ReconstructionSelection,
    matrix: &mut BlockMatrix,
    scale: Scale,
) -> impl IntoElement {
    let bounds = Rc::new(Cell::new(None));
    let target = bounds.clone();
    let svc = services.clone();
    let stage = matrix.stage;
    let zoom = if stage.is_sample() {
        selection.zoom_samples
    } else {
        selection.zoom_coefficients
    };
    let view = GridWindow::new(matrix.side, matrix.selected, zoom);
    let n = view.side;
    let values = std::mem::take(&mut matrix.values);
    let separate_dc = matrix.separate_dc;
    let marker = matrix.marker.and_then(|i| view.local(i));
    let selected = view.local(matrix.selected).unwrap();
    let inspect = move |position, cx: &mut App| {
        if let Some(i) = target.get().and_then(|b| hit(b, position, n))
            && i != selected
        {
            select(&svc, selection.cell(stage, view.raster(i)), cx);
        }
    };
    let down = inspect.clone();
    div()
        .size(px(GRID))
        .flex_none()
        .cursor_crosshair()
        .bg(colors::bg_canvas())
        .on_mouse_down(MouseButton::Left, move |ev, _, cx| down(ev.position, cx))
        .on_mouse_move(move |ev, _, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                inspect(ev.position, cx);
            }
        })
        .child(
            canvas(
                move |area, _, _| bounds.set(Some(area)),
                move |area, _, window, cx| {
                    let cell = area.size.width / n as f32;
                    let cell_bounds = |i: usize| {
                        let origin = point(
                            area.origin.x + cell * (i % n) as f32,
                            area.origin.y + cell * (i / n) as f32,
                        );
                        Bounds::new(origin, size(cell, cell))
                    };
                    let gap = if n <= 16 { px(0.5) } else { px(0.) };
                    for i in 0..n * n {
                        let index = view.raster(i);
                        let value = values[index];
                        let (bg, fg) = scale.color(value);
                        let bounds = cell_bounds(i);
                        let dc = separate_dc && index == 0;
                        window.paint_quad(fill(
                            bounds.inset(gap),
                            if dc { colors::warn_amber_dim() } else { bg },
                        ));
                        if n <= 8 {
                            draw_label(
                                window,
                                cx,
                                bounds,
                                if dc {
                                    "DC".to_owned()
                                } else {
                                    value.to_string()
                                },
                                if dc { colors::warn_amber() } else { fg },
                            );
                        }
                    }
                    if let Some(i) = marker.filter(|&i| i != selected) {
                        window.paint_quad(outline(
                            cell_bounds(i),
                            colors::warn_amber(),
                            BorderStyle::Solid,
                        ));
                    }
                    let focused = cell_bounds(selected);
                    let color = if marker == Some(selected) {
                        colors::warn_amber()
                    } else {
                        colors::config_cyan()
                    };
                    window.paint_quad(outline(focused, color, BorderStyle::Solid));
                    if n <= 16 {
                        window.paint_quad(outline(
                            focused.inset(px(1.)),
                            color,
                            BorderStyle::Solid,
                        ));
                    }
                },
            )
            .size_full(),
        )
}

fn step(
    services: &AppServices,
    selection: ReconstructionSelection,
    matrix: &BlockMatrix,
    forward: bool,
) -> Button {
    let stage = matrix.stage;
    let next = selection.cell(stage, matrix.adjacent[usize::from(forward)]);
    let svc = services.clone();
    let tip = match (stage.is_sample(), forward) {
        (true, true) => "Next sample in raster order",
        (true, false) => "Previous sample in raster order",
        (false, true) if stage.is_dc_output() => "Next DC output in block raster order",
        (false, false) if stage.is_dc_output() => "Previous DC output in block raster order",
        (false, true) => "Next coefficient in scan order",
        (false, false) => "Previous coefficient in scan order",
    };
    Button::new((
        "matrix-step",
        2 * usize::from(stage.is_sample()) + usize::from(forward),
    ))
    .icon(if forward {
        IconName::ChevronRight
    } else {
        IconName::ChevronLeft
    })
    .tooltip(tip)
    .xsmall()
    .outline()
    .on_click(move |_, _, cx| select(&svc, next, cx))
}

fn panel() -> gpui::Div {
    div()
        .flex_1()
        .flex_basis(px(380.))
        .min_w(px(366.))
        .border_1()
        .border_color(colors::border())
        .rounded_md()
        .overflow_hidden()
        .flex()
        .flex_col()
}

fn matrix_panel(
    services: &AppServices,
    selection: ReconstructionSelection,
    mut matrix: BlockMatrix,
    depth: u8,
) -> impl IntoElement {
    let samples = matrix.stage.is_sample();
    let scale = Scale::new(matrix.stage, &matrix.values, depth);
    let title = if samples { "Samples" } else { "Coefficients" };
    let mut stages = ButtonGroup::new(("matrix-stage", usize::from(samples))).xsmall();
    for &stage in &matrix.choices {
        let button = Button::new(("matrix-value", stage as usize))
            .label(stage.label())
            .tooltip(stage_tip(stage));
        stages = stages.child(toggle(
            services,
            button,
            stage == matrix.stage,
            selection.stage(stage),
        ));
    }
    let heading = div()
        .w_full()
        .flex()
        .items_center()
        .gap_1()
        .child(div().flex_1().child(matrix.heading.clone()))
        .when(matrix.side > 4, |el| {
            let mut next = selection;
            let zoom = if samples {
                &mut next.zoom_samples
            } else {
                &mut next.zoom_coefficients
            };
            let active = *zoom;
            *zoom = !active;
            let tip = if active {
                "Show the whole block"
            } else {
                "Magnify the selected 4×4 region to read exact values"
            };
            let button = Button::new(("matrix-zoom", usize::from(samples)))
                .label("4×4")
                .xsmall()
                .tooltip(tip);
            el.child(toggle(services, button, active, next))
        })
        .child(step(services, selection, &matrix, false))
        .child(step(services, selection, &matrix, true));
    let info = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(heading)
        .children(matrix.fields.iter().map(|(key, value)| {
            let active = match matrix.stage {
                MatrixStage::Levels | MatrixStage::DcLevels => *key == "Level",
                MatrixStage::DcOutput => *key == "Dequant",
                _ => *key == matrix.stage.label(),
            };
            div()
                .w_full()
                .flex()
                .justify_between()
                .gap_1()
                .text_color(if active {
                    colors::config_cyan()
                } else {
                    colors::text_secondary()
                })
                .child(*key)
                .child(
                    div()
                        .when(!active, |el| el.text_color(colors::text_primary()))
                        .child(value.clone()),
                )
        }))
        .child(
            div()
                .text_color(colors::text_secondary())
                .child(matrix.note.clone()),
        )
        .when_some(
            matrix.marker.filter(|&i| i != matrix.selected),
            |el, marker| {
                let svc = services.clone();
                let next = selection.cell(matrix.stage, marker);
                let label = if samples {
                    "Locked sample"
                } else {
                    "Routed DC"
                };
                el.child(
                    Button::new(("matrix-marker", usize::from(samples)))
                        .icon(IconName::LocateFixed)
                        .label(label)
                        .xsmall()
                        .ghost()
                        .on_click(move |_, _, cx| select(&svc, next, cx)),
                )
            },
        );
    panel()
        .child(
            div()
                .w_full()
                .px_2()
                .py_1()
                .bg(colors::bg_surface())
                .flex()
                .items_center()
                .flex_wrap()
                .gap_1()
                .justify_between()
                .child(div().text_color(colors::text_secondary()).child(title))
                .child(stages),
        )
        .child(
            div()
                .w_full()
                .flex()
                .p_2()
                .gap_3()
                .items_start()
                .child(grid(services, selection, &mut matrix, scale))
                .child(info),
        )
}

fn legend(color: Hsla, label: &'static str) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().size(px(9.)).rounded_sm().bg(color))
        .child(label)
}

pub(super) fn render(
    services: &AppServices,
    trace: &PredictionTrace,
    selection: ReconstructionSelection,
) -> AnyElement {
    let (x, y) = trace.visible;
    let depth = trace.reconstruction.bit_depth;
    let picker = component_picker(services, selection);
    let report = project_reconstruction(&trace.reconstruction, trace.coded, selection);
    let mut controls = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_2()
        .child(picker)
        .child(
            div()
                .text_color(colors::warn_amber())
                .child(format!("Pixel ({x}, {y})")),
        );
    let mut content = div()
        .w_full()
        .min_w(px(392.))
        .p_2()
        .flex()
        .flex_col()
        .gap_2()
        .text_xs();
    match report {
        Ok(report) => {
            controls = controls.child(
                div()
                    .text_color(colors::text_secondary())
                    .child(report.summary),
            );
            let show_signs = report.coefficients.is_ok()
                || matches!(
                    report.samples.stage,
                    MatrixStage::Residual | MatrixStage::Inverse
                );
            let right = match report.coefficients {
                Ok(m) => matrix_panel(services, selection, m, depth).into_any_element(),
                Err(reason) => panel()
                    .p_3()
                    .gap_2()
                    .justify_center()
                    .child("No coefficients")
                    .child(div().text_color(colors::text_secondary()).child(reason))
                    .into_any_element(),
            };
            let signed = Scale {
                signed: true,
                peak: 1.,
            };
            content = content
                .child(controls)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(matrix_panel(services, selection, report.samples, depth))
                        .child(right),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .text_color(colors::text_secondary())
                        .when(show_signs, |el| {
                            el.child(legend(signed.color(-1).0, "Negative"))
                                .child(legend(signed.color(1).0, "Positive"))
                        })
                        .child("Click for exact values · Arrows follow raster or scan order"),
                );
        }
        Err(reason) => {
            content = content
                .child(controls)
                .child(div().p_2().text_color(colors::warn_amber()).child(reason))
        }
    }
    div()
        .id("reconstruction-detail")
        .size_full()
        .overflow_scroll()
        .child(content)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_hit_testing_respects_half_open_edges_and_scroll_offsets() {
        let bounds = Bounds::new(point(px(51.), px(-13.)), size(px(GRID), px(GRID)));
        for n in [2, 4, 8, 16, 32, 64] {
            assert_eq!(hit(bounds, bounds.origin, n), Some(0));
            assert_eq!(hit(bounds, point(px(210.9), px(146.9)), n), Some(n * n - 1));
            assert_eq!(hit(bounds, point(px(211.), px(140.)), n), None);
            assert_eq!(hit(bounds, point(px(52.), px(147.)), n), None);
            assert_eq!(hit(bounds, point(px(50.), px(3.)), n), None);
        }
    }

    #[test]
    fn zoomed_indices_follow_the_selected_tile_without_wrapping_rows() {
        for n in [2, 4, 8, 16, 32, 64] {
            for selected in 0..n * n {
                let view = GridWindow::new(n, selected, true);
                assert_eq!(view.raster(view.local(selected).unwrap()), selected);
                for i in 0..view.side * view.side {
                    assert_eq!(view.local(view.raster(i)), Some(i));
                }
            }
        }
        let view = GridWindow::new(8, 47, true);
        assert_eq!(view.raster(0), 36);
        assert_eq!(view.local(40), None);
        assert_eq!(view.local(35), None);
        assert_eq!(view.local(63), Some(15));
    }

    #[test]
    fn signed_and_unsigned_legend_endpoints_match_the_native_matrix() {
        let signed = Scale::new(MatrixStage::Residual, &[-10, 0, 10], 10);
        assert_ne!(signed.color(-10).0, signed.color(10).0);
        let samples = Scale::new(MatrixStage::PreFilter, &[0, 255], 10);
        assert_eq!(samples.color(0).0, rgb(0).into());
        assert_eq!(samples.color(1023).0, rgb(0xffffff).into());
        assert_ne!(samples.color(255).0, samples.color(1023).0);
    }
}
