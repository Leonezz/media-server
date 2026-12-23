//! Shared sample and coefficient grids for one immutable pixel replay.
//! A canvas keeps the element count independent of the block size.

use std::borrow::Cow;
use std::{cell::Cell, rc::Rc};

use crate::{
    components::{readout, segmented},
    design::{colors, layout::InspectorLayout, metrics},
    stores::AppServices,
};
use analyzer_app::{ReconstructionSelection, sample_patch};
use analyzer_playback::{prediction::PredictionTrace, reconstruction::Component};
use gpui::{
    App, BorderStyle, Bounds, Div, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, Styled, TextAlign, Window, canvas, div, fill, outline, point, px,
    rgb, size,
};
use rust_i18n::t;

pub(super) fn select(services: &AppServices, selection: ReconstructionSelection, cx: &mut App) {
    services.engine.update(cx, |store, cx| {
        store.update_trace_view(cx, |_, active| *active = selection)
    });
}

pub(super) fn component_picker(
    services: &AppServices,
    selection: ReconstructionSelection,
    layout: analyzer_playback::PlaneLayout,
) -> gpui::Div {
    let svc = services.clone();
    let choices = [
        ("Y", Component::Y),
        ("Cb", Component::Cb),
        ("Cr", Component::Cr),
    ];
    segmented(
        "reconstruction-component",
        t!("matrix_component"),
        selection.component,
        &choices[..layout.components().len()],
        move |component, _, cx| select(&svc, selection.component(component), cx),
    )
}

#[derive(Clone, Copy)]
struct Scale {
    signed: bool,
    peak: f32,
}

impl Scale {
    fn new(signed: bool, values: &[i32], depth: u8) -> Option<Self> {
        if !(1..32).contains(&depth) {
            return None;
        }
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
        Some(Self {
            signed,
            peak: peak as f32,
        })
    }

    fn color(self, value: i32) -> (Hsla, Hsla) {
        if !self.signed {
            let t = (value as f32 / self.peak).clamp(0., 1.);
            let gray = (t * 255.).round() as u32;
            return (
                rgb(gray * 0x010101).into(),
                // These are actual 8-bit gray levels. Use black from 118
                // upwards, white below it, in both application themes.
                rgb(if gray >= 118 { 0x000000 } else { 0xffffff }).into(),
            );
        }
        let t = (value.unsigned_abs() as f32 / self.peak).sqrt();
        let color = if value < 0 { 0x126098 } else { 0x965124 };
        let blend = |shift: u32| {
            let start = ((0x1c2029u32 >> shift) & 255) as f32;
            let end = ((color >> shift) & 255u32) as f32;
            ((start + (end - start) * t).round() as u32) << shift
        };
        let fg = rgb(if value == 0 { 0xcbd5e1 } else { 0xffffff }).into();
        (rgb(blend(16) | blend(8) | blend(0)).into(), fg)
    }
}

/// Keep samples square in both the replay summary and interactive grids.
fn fitted_size(side: f32, columns: usize, rows: usize) -> (f32, f32) {
    let pitch = side / columns.max(rows) as f32;
    (pitch * columns as f32, pitch * rows as f32)
}

pub(super) fn locked_patch(
    trace: &PredictionTrace,
    component: Component,
) -> Option<analyzer_app::SamplePatch> {
    let filter = trace
        .filters
        .as_ref()
        .ok()
        .map(|f| &f.planes[component as usize]);
    sample_patch(&trace.reconstruction, trace.coded, component, filter)
}

/// Apply the decoder's *observed* values. A missing output is not a zero
/// change, and the addition may have been clipped to the native bit depth.
fn explanation(patch: &analyzer_app::SamplePatch) -> Option<String> {
    let i = patch.locked;
    let before = *patch.pre_filter.get(i)?;
    let mut answer = match patch.prediction.as_ref() {
        Some((pred, residual)) => {
            let (p, r) = (*pred.get(i)?, *residual.get(i)?);
            if p.checked_add(r) != Some(before) {
                t!(
                    "inspector_clipped",
                    p = p,
                    r = format!("{r:+}"),
                    value = before
                )
                .into_owned()
            } else if r == 0 {
                t!("inspector_no_residual", value = p).into_owned()
            } else {
                format!("{p} {r:+} = {before}")
            }
        }
        None => format!("PCM {before}"),
    };
    if let Some(output) = patch.output.as_ref() {
        let delta = output.get(i)?.checked_sub(before)?;
        answer.push_str(" · ");
        if delta == 0 {
            answer.push_str(&t!("inspector_no_delta"))
        } else {
            answer.push_str(&t!("inspector_filter_delta", delta = format!("{delta:+}")))
        }
    }
    Some(answer)
}

pub(super) struct LockedSample {
    pub summary: Div,
    pub comparison: Option<Div>,
}

/// A lock is stable even when a matrix cursor inspects a different cell.
/// The compact formula is always visible. Only the two relevant stages
/// expand into aligned native sample grids.
pub(super) fn locked_sample(
    trace: &PredictionTrace,
    component: Component,
    page: crate::stores::engine_store::TracePage,
    layout: InspectorLayout,
) -> Option<LockedSample> {
    use crate::stores::engine_store::TracePage;
    use crate::widgets::inspector::{note, stack};
    let patch = locked_patch(trace, component)?;
    let answer = explanation(&patch)?;
    let (cols, selected) = (patch.columns, patch.locked);
    let depth = trace.reconstruction.bit_depth;
    let count =
        1 + usize::from(patch.output.is_some()) + 2 * usize::from(patch.prediction.is_some());
    let columns = layout.columns(58., count);
    let scale_factor = crate::design::current().text_size.factor();
    let side = (((layout.content - 16.) / 2. - 6.).clamp(28., 140.) * scale_factor).floor();
    let summary = |label: Cow<'static, str>, v: i32, signed: bool, primary: bool| {
        let text = if signed {
            format!("{v:+}")
        } else {
            v.to_string()
        };
        readout(
            gpui::SharedString::from(label.clone()),
            format!("{label} {text}"),
        )
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .items_center()
        .child(note(label))
        .child(
            div()
                .text_size(metrics().heading)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if primary {
                    colors::accent()
                } else {
                    colors::text_primary()
                })
                .child(text),
        )
    };
    let mut formula = div()
        .w_full()
        .flex_none()
        .grid()
        .grid_cols(columns)
        .gap_1()
        .py_2()
        .rounded_md()
        .bg(colors::bg_canvas());
    if let Some((pred, residual)) = &patch.prediction {
        formula = formula
            .child(summary(
                t!("recon_prediction"),
                *pred.get(selected)?,
                false,
                false,
            ))
            .child(summary(
                t!("recon_residual"),
                *residual.get(selected)?,
                true,
                false,
            ));
    }
    formula = formula.child(summary(
        t!("pixel_unfiltered"),
        *patch.pre_filter.get(selected)?,
        false,
        patch.output.is_none(),
    ));
    if let Some(output) = &patch.output {
        formula = formula.child(summary(
            t!("pixel_filtered"),
            *output.get(selected)?,
            false,
            true,
        ));
    }
    let mut sample = LockedSample {
        summary: stack()
            .child(crate::components::heading(answer))
            .child(formula),
        comparison: None,
    };
    let pair = match page {
        TracePage::Reconstruction => patch.prediction.map(|(p, r)| {
            [
                (t!("recon_prediction"), p, false),
                (t!("recon_residual"), r, true),
            ]
        }),
        TracePage::Filters => patch.output.map(|out| {
            [
                (t!("pixel_unfiltered"), patch.pre_filter, false),
                (t!("pixel_filtered"), out, false),
            ]
        }),
        _ => None,
    };
    let Some(pair) = pair else {
        return Some(sample);
    };
    let tile = |label: Cow<'static, str>, values: Vec<i32>, signed: bool| {
        let scale = Scale::new(signed, &values, depth)?;
        let rows = values.len() / cols;
        let (width, height) = fitted_size(side, cols, rows);
        let value = *values.get(selected)?;
        let text = if signed {
            format!("{value:+}")
        } else {
            value.to_string()
        };
        let image = canvas(
            |_, _, _| (),
            move |area, _, window, cx| {
                let w = area.size.width / cols as f32;
                let h = area.size.height / rows as f32;
                for (i, value) in values.iter().enumerate() {
                    let origin = area.origin + point(w * (i % cols) as f32, h * (i / cols) as f32);
                    let cell = Bounds::new(origin, size(w, h));
                    let (bg, fg) = scale.color(*value);
                    window.paint_quad(fill(cell.inset(px(0.45)), bg));
                    if w >= px(22.) && h >= px(16.) {
                        draw_label(window, cx, cell, value.to_string(), fg);
                    }
                    if i == selected {
                        window.paint_quad(outline(cell, colors::warning(), BorderStyle::Solid));
                        window.paint_quad(outline(cell.inset(px(1.)), fg, BorderStyle::Solid));
                    }
                }
            },
        )
        .w(px(width))
        .h(px(height));
        Some(
            readout(
                gpui::SharedString::from(label.clone()),
                format!("{label} · {text}"),
            )
            .min_w_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_end()
            .text_center()
            .gap_1()
            .child(
                div()
                    .text_color(colors::text_secondary())
                    .text_size(metrics().small)
                    .child(label),
            )
            .child(image),
        )
    };
    let mut row = div().w_full().grid().grid_cols(2).gap_2();
    for (label, values, signed) in pair {
        row = row.child(tile(label, values, signed)?);
    }
    sample.comparison = Some(stack().child(row).child(note(t!(
        "pixel_patch",
        plane = format!("{component:?}"),
        depth = depth
    ))));
    Some(sample)
}

fn hit(
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    columns: usize,
    rows: usize,
) -> Option<usize> {
    if bounds.is_empty() || columns == 0 || rows == 0 {
        return None;
    }
    let col = f32::from(position.x - bounds.origin.x) / f32::from(bounds.size.width);
    let row = f32::from(position.y - bounds.origin.y) / f32::from(bounds.size.height);
    if !(0.0..1.0).contains(&col) || !(0.0..1.0).contains(&row) {
        return None;
    }
    Some((row * rows as f32) as usize * columns + (col * columns as f32) as usize)
}

/// A zoomed grid follows the selected 4×4 tile. Cursors always keep their
/// full-block raster indices, including when stepping across a tile edge.
#[derive(Clone, Copy)]
struct GridWindow {
    stride: usize,
    columns: usize,
    rows: usize,
    start: usize,
}

impl GridWindow {
    fn new(stride: usize, count: usize, selected: usize, zoom: bool) -> Option<Self> {
        if stride == 0 || selected >= count || !count.is_multiple_of(stride) {
            return None;
        }
        let axis = |length: usize, index: usize| {
            let n = if zoom { length.min(4) } else { length };
            ((index / n * n).min(length - n), n)
        };
        let (x, columns) = axis(stride, selected % stride);
        let (y, rows) = axis(count / stride, selected / stride);
        Some(Self {
            stride,
            columns,
            rows,
            start: y * stride + x,
        })
    }

    fn raster(self, i: usize) -> usize {
        self.start + i / self.columns * self.stride + i % self.columns
    }

    fn local(self, i: usize) -> Option<usize> {
        let offset = i.checked_sub(self.start)?;
        let (x, y) = (offset % self.stride, offset / self.stride);
        (x < self.columns && y < self.rows).then(|| y * self.columns + x)
    }
}

pub(super) fn draw_label(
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

pub(super) struct Grid {
    pub side: f32,
    pub columns: usize,
    pub values: Vec<i32>,
    pub selected: usize,
    pub marker: Option<usize>,
    pub zoom: bool,
    pub separate_dc: bool,
}

impl Grid {
    pub(super) fn render(
        self,
        signed: bool,
        depth: u8,
        on_select: impl Fn(usize, &mut App) + Clone + 'static,
    ) -> impl IntoElement {
        let view = GridWindow::new(self.columns, self.values.len(), self.selected, self.zoom);
        let (width, height) = view.map_or((self.side, self.side), |grid| {
            fitted_size(self.side, grid.columns, grid.rows)
        });
        let panel = div()
            .w(px(width))
            .max_w_full()
            .h(px(height))
            .flex_none()
            .bg(colors::bg_canvas());
        let (Some(scale), Some(view)) = (Scale::new(signed, &self.values, depth), view) else {
            return panel
                .text_color(colors::warning())
                .child(t!("matrix_empty"));
        };
        let bounds = Rc::new(Cell::new(None));
        let target = bounds.clone();
        let n = view.columns.max(view.rows);
        let values = self.values;
        let separate_dc = self.separate_dc;
        let marker = self.marker.and_then(|i| view.local(i));
        let selected = view.local(self.selected).unwrap();
        let inspect = move |position, cx: &mut App| {
            if let Some(i) = target
                .get()
                .and_then(|b| hit(b, position, view.columns, view.rows))
                && i != selected
            {
                on_select(view.raster(i), cx);
            }
        };
        let down = inspect.clone();
        panel
            .cursor_crosshair()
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
                        let w = area.size.width / view.columns as f32;
                        let h = area.size.height / view.rows as f32;
                        let cell_bounds = |i: usize| {
                            let origin = point(
                                area.origin.x + w * (i % view.columns) as f32,
                                area.origin.y + h * (i / view.columns) as f32,
                            );
                            Bounds::new(origin, size(w, h))
                        };
                        let gap = if n <= 16 { px(0.5) } else { px(0.) };
                        for i in 0..view.columns * view.rows {
                            let index = view.raster(i);
                            let value = values[index];
                            let (bg, fg) = scale.color(value);
                            let bounds = cell_bounds(i);
                            let dc = separate_dc && index == 0;
                            window.paint_quad(fill(
                                bounds.inset(gap),
                                if dc { colors::warning_dim() } else { bg },
                            ));
                            if n <= 8
                                && h >= px(14.)
                                && w >= px(5. * value.to_string().len() as f32 + 2.)
                            {
                                draw_label(
                                    window,
                                    cx,
                                    bounds,
                                    if dc {
                                        "DC".to_owned()
                                    } else {
                                        value.to_string()
                                    },
                                    if dc { colors::warning() } else { fg },
                                );
                            }
                        }
                        if let Some(i) = marker.filter(|&i| i != selected) {
                            window.paint_quad(outline(
                                cell_bounds(i),
                                colors::warning(),
                                BorderStyle::Solid,
                            ));
                        }
                        let focused = cell_bounds(selected);
                        let color = if marker == Some(selected) {
                            colors::warning()
                        } else {
                            colors::config()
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
}

fn legend(color: Hsla, label: Cow<'static, str>) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().size(px(9.)).rounded_sm().bg(color))
        .child(label)
}

pub(super) fn sign_key() -> impl IntoElement {
    let signed = Scale::new(true, &[-1, 1], 8).unwrap();
    div()
        .flex()
        .gap_3()
        .child(legend(signed.color(-1).0, t!("matrix_negative")))
        .child(legend(signed.color(1).0, t!("matrix_positive")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRID: f32 = 160.;

    #[test]
    fn explanation_uses_the_lock_and_does_not_invent_a_missing_filter_result() {
        let mut patch = analyzer_app::SamplePatch {
            columns: 2,
            locked: 1,
            prediction: Some((vec![80, 226], vec![5, 0])),
            pre_filter: vec![85, 226],
            output: None,
        };
        let zero = t!("inspector_no_residual", value = 226);
        assert_eq!(explanation(&patch).unwrap(), zero);
        patch.output = Some(vec![84, 226]);
        assert_eq!(
            explanation(&patch).unwrap(),
            format!("{zero} · {}", t!("inspector_no_delta"))
        );
        patch.locked = 0;
        assert_eq!(
            explanation(&patch).unwrap(),
            format!(
                "80 +5 = 85 · {}",
                t!("inspector_filter_delta", delta = "-1")
            )
        );
        patch.pre_filter[0] = 255;
        patch.prediction = Some((vec![254], vec![5]));
        patch.output = None;
        assert_eq!(
            explanation(&patch).unwrap(),
            t!("inspector_clipped", p = 254, r = "+5", value = 255)
        );
        patch.prediction = None;
        assert_eq!(explanation(&patch).unwrap(), "PCM 255");
        patch.locked = 4;
        assert_eq!(explanation(&patch), None);
    }

    #[test]
    fn matrix_hit_testing_respects_half_open_edges_and_scroll_offsets() {
        let wide = Bounds::new(point(px(60.), px(10.)), size(px(224.), px(176.)));
        assert_eq!(hit(wide, point(px(172.), px(98.)), 8, 8), Some(36));
        assert_eq!(hit(wide, point(px(283.), px(185.)), 8, 8), Some(63));
        let bounds = Bounds::new(point(px(51.), px(-13.)), size(px(GRID), px(GRID)));
        for n in [2, 4, 8, 16, 32, 64] {
            assert_eq!(hit(bounds, bounds.origin, n, n), Some(0));
            assert_eq!(
                hit(bounds, point(px(210.9), px(146.9)), n, n),
                Some(n * n - 1)
            );
            assert_eq!(hit(bounds, point(px(211.), px(140.)), n, n), None);
            assert_eq!(hit(bounds, point(px(52.), px(147.)), n, n), None);
            assert_eq!(hit(bounds, point(px(50.), px(3.)), n, n), None);
        }
    }

    #[test]
    fn rectangular_matrices_keep_raster_positions_across_zoom_and_expanded_edges() {
        assert_eq!(fitted_size(96., 4, 4), (96., 96.));
        assert_eq!(fitted_size(96., 4, 2), (96., 48.));
        assert_eq!(fitted_size(96., 2, 4), (48., 96.));
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(128.), px(104.)));
        assert_eq!(hit(bounds, point(px(64.), px(52.)), 8, 4), Some(20));
        assert_eq!(hit(bounds, point(px(127.), px(103.)), 13, 8), Some(103));
        assert_eq!(hit(bounds, point(px(128.), px(103.)), 13, 8), None);
        for (cols, rows) in [(4, 16), (16, 4), (2, 8), (51, 32), (13, 8)] {
            for selected in 0..cols * rows {
                for zoom in [false, true] {
                    let view = GridWindow::new(cols, cols * rows, selected, zoom).unwrap();
                    assert_eq!(view.raster(view.local(selected).unwrap()), selected);
                    assert!(view.raster(view.columns * view.rows - 1) < cols * rows);
                }
            }
        }
    }

    #[test]
    fn invalid_grid_inputs_do_not_reach_paint_or_hit_testing() {
        for (side, count, selected) in [(0, 0, 0), (4, 15, 0), (4, 16, 16), (usize::MAX, 0, 0)] {
            assert!(GridWindow::new(side, count, selected, true).is_none());
        }
        for depth in [0, 32, u8::MAX] {
            assert!(Scale::new(false, &[0], depth).is_none());
        }
    }

    #[test]
    fn zoomed_indices_follow_the_selected_tile_without_wrapping_rows() {
        for n in [1, 2, 4, 5, 7, 8, 9, 16, 32, 64] {
            for selected in 0..n * n {
                let view = GridWindow::new(n, n * n, selected, true).unwrap();
                assert_eq!(view.raster(view.local(selected).unwrap()), selected);
                for i in 0..view.columns * view.rows {
                    assert!(view.raster(i) < n * n);
                    assert_eq!(view.local(view.raster(i)), Some(i));
                }
            }
        }
        let view = GridWindow::new(8, 64, 47, true).unwrap();
        assert_eq!(view.raster(0), 36);
        assert_eq!(view.local(40), None);
        assert_eq!(view.local(35), None);
        assert_eq!(view.local(63), Some(15));
    }

    #[test]
    fn matrix_text_tracks_the_native_background_for_both_color_schemes() {
        let samples = Scale::new(false, &[], 8).unwrap();
        for value in [0, 1, 64, 117, 118, 127, 200, 255] {
            let (bg, ink) = samples.color(value);
            let expected = if value >= 118 { 0x000000 } else { 0xffffff };
            assert_eq!(bg, rgb(value as u32 * 0x010101).into());
            assert_eq!(ink, rgb(expected).into());
        }
        let residuals = Scale::new(true, &[-125, 0, 105], 10).unwrap();
        for value in [-125, -1, 1, 105] {
            assert_eq!(residuals.color(value).1, rgb(0xffffff).into());
        }
        assert_ne!(residuals.color(0).0, residuals.color(0).1);
    }

    #[test]
    fn signed_and_unsigned_legend_endpoints_match_the_native_matrix() {
        let signed = Scale::new(true, &[-10, 0, 10], 10).unwrap();
        assert_ne!(signed.color(-10).0, signed.color(10).0);
        let samples = Scale::new(false, &[0, 255], 10).unwrap();
        assert_eq!(samples.color(0).0, rgb(0).into());
        assert_eq!(samples.color(1023).0, rgb(0xffffff).into());
        assert_ne!(samples.color(255).0, samples.color(1023).0);
    }
}
