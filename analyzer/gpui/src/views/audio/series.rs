//! Indexed measurements use provider units and preserve the original values.
//! The plot is a visual aid. Keyboard and pointer navigation address the
//! same discrete entry, including when several entries occupy one pixel.
use std::{cell::Cell, rc::Rc, sync::Arc};

use analyzer_playback::{AudioProbe, AudioSeries};
use gpui::{
    App, Bounds, InteractiveElement, IntoElement, MouseButton, ParentElement, RenderOnce, Styled,
    Window, assets::IconName, canvas, div, fill, point, px, size,
};
use gpui_kit::component::Disableable as _;
use rust_i18n::t;

use super::waveform::sample_at;
use crate::{
    components::{choice, icon_button, readout},
    design::{colors, layout::InspectorLayout, metrics},
    widgets::inspector::note,
};

#[derive(IntoElement)]
pub(super) struct SeriesChart {
    probe: Arc<AudioProbe>,
    region: usize,
    columns: Vec<usize>,
    cursor: gpui::Entity<Cursor>,
    layout: InspectorLayout,
}

#[derive(Default)]
struct Cursor {
    index: usize,
    metric: Option<String>,
}

// Only the provider knows which measurements share a physical index.
// Equal vector lengths alone do not mean that two columns can be compared.
fn axis_groups(series: &[AudioSeries]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, s) in series.iter().enumerate() {
        if s.values.is_empty() || s.first_index.checked_add(s.values.len() - 1).is_none() {
            continue;
        }
        if let Some(group) = groups.iter_mut().find(|g| series[g[0]].axis == s.axis) {
            group.push(i);
        } else {
            groups.push(vec![i]);
        }
    }
    groups
}

// Small spectral energies can have dozens of leading zeroes. Keep the
// shortest round-trippable representation within a narrow inspector.
fn number(v: f32) -> String {
    if v != 0. && !(0.0001..1_000_000.).contains(&v.abs()) {
        format!("{v:e}")
    } else {
        v.to_string()
    }
}

fn reading(series: &AudioSeries, index: usize) -> String {
    match index
        .checked_sub(series.first_index)
        .and_then(|i| series.values.get(i))
    {
        Some(v) if v.is_finite() => format!("{} {}", number(*v), series.unit),
        _ => "—".to_owned(),
    }
}

impl SeriesChart {
    pub(super) fn for_region(
        probe: &Arc<AudioProbe>,
        region: usize,
        layout: InspectorLayout,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<Self> {
        let selected = &probe.regions[region];
        axis_groups(&selected.series)
            .into_iter()
            .map(|columns| {
                let axis = selected.series[columns[0]].axis;
                // Keep the absolute cursor when switching channels in the same
                // time interval. Coupling and low-frequency bins can start later.
                let key = format!(
                    "audio-index-{:p}-{}-{}-{axis}",
                    Arc::as_ptr(probe),
                    selected.samples.start,
                    selected.samples.end
                );
                let cursor = window.use_keyed_state(key, cx, |_, _| Cursor::default());
                Self {
                    probe: probe.clone(),
                    region,
                    columns,
                    cursor,
                    layout,
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy)]
struct Scale {
    low: f64,
    high: f64,
}

impl Scale {
    fn for_values(values: &[f32]) -> Option<Self> {
        let mut valid = values
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .map(f64::from);
        let first = valid.next()?;
        let (low, high) = valid.fold((first.min(0.), first.max(0.)), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
        Some(Self { low, high })
    }

    fn row(self, v: f32) -> f32 {
        if self.high == self.low {
            return 0.5;
        }
        ((self.high - f64::from(v)) / (self.high - self.low)) as f32
    }
}

impl RenderOnce for SeriesChart {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let columns = &self.probe.regions[self.region].series;
        let cursor = self.cursor.read(cx);
        let metric = self
            .columns
            .iter()
            .copied()
            .find(|&n| cursor.metric.as_ref() == Some(&columns[n].label))
            .unwrap_or(self.columns[0]);
        let data = &columns[metric];
        let count = data.values.len();
        let first = data.first_index;
        let last = first + (count - 1);
        let index = cursor.index.clamp(first, last);
        let i = index - first;
        let caption = format!("{} [{index}] · {first}–{last}", data.axis);
        let step = |forward: bool| {
            let state = self.cursor.clone();
            let (icon, title, target) = if forward {
                (
                    IconName::ChevronRight,
                    t!("audio_value_next"),
                    index.checked_add(1).filter(|&v| v <= last),
                )
            } else {
                (
                    IconName::ChevronLeft,
                    t!("audio_value_prev"),
                    index.checked_sub(1).filter(|&v| v >= first),
                )
            };
            icon_button(
                ("series-step", usize::from(forward)),
                icon,
                format!("{} · {title}", data.axis),
            )
            .disabled(target.is_none())
            .on_click(move |_, _, cx| {
                if let Some(n) = target {
                    state.update(cx, |cursor, cx| {
                        cursor.index = n;
                        cx.notify()
                    });
                }
            })
        };
        let mut panel = div()
            .id(("audio-series", self.columns[0]))
            .flex_none()
            .flex()
            .flex_col()
            .w_full()
            .gap_1()
            .text_size(metrics().small)
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(step(false))
                    .child(
                        readout("series-current", caption.clone())
                            .text_color(colors::text_primary())
                            .child(caption),
                    )
                    .child(step(true)),
            );
        let mut metrics_list = div()
            .w_full()
            .grid()
            .grid_cols(self.layout.columns(224., self.columns.len()))
            .gap_1();
        for &n in &self.columns {
            let item = &columns[n];
            let text = reading(item, index);
            let label = item.label.clone();
            if self.columns.len() == 1 {
                metrics_list = metrics_list.child(crate::widgets::inspector::value(label, text));
                break;
            }
            let hint = t!("audio_series_show", name = label, value = text).into_owned();
            let state = self.cursor.clone();
            metrics_list = metrics_list.child(
                choice(("audio-metric", n), n == metric)
                    .w_full()
                    .tooltip(hint.clone())
                    .accessibility_label(hint)
                    .child(div().min_w_0().flex_1().truncate().child(label.clone()))
                    .child(div().flex_none().child(text))
                    .on_click(move |_, _, cx| {
                        state.update(cx, |cursor, cx| {
                            cursor.metric = Some(label.clone());
                            cursor.index = index;
                            cx.notify();
                        });
                    }),
            );
        }
        let Some(scale) = Scale::for_values(&data.values) else {
            return panel.child(note(t!("audio_no_values"))).child(metrics_list);
        };
        let extent = format!(
            "{} · {} … {} {}",
            data.label,
            number(scale.low as f32),
            number(scale.high as f32),
            data.unit
        );
        panel = panel.child(note(extent));
        let selected = self.cursor;
        let hit = Rc::new(Cell::new((0_f32, 0_f32)));
        let layout = hit.clone();
        panel
            .child(
                div()
                    .id("series-plot")
                    .cursor_crosshair()
                    .w_full()
                    .h(px((self.layout.content * 0.2).clamp(64., 134.)))
                    .bg(colors::bg_canvas())
                    .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                        let (x, width) = hit.get();
                        if width > 0.
                            && let Some(n) =
                                sample_at((f32::from(ev.position.x) - x) / width, count)
                        {
                            selected.update(cx, |cursor, cx| {
                                cursor.index = first + n;
                                cx.notify()
                            });
                        }
                    })
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                layout.set((bounds.origin.x.into(), bounds.size.width.into()))
                            },
                            move |bounds, _, window, _| {
                                let w = f32::from(bounds.size.width);
                                let h = f32::from(bounds.size.height);
                                if w < 1. || h < 2. {
                                    return;
                                }
                                let step = w / count as f32;
                                let baseline = (h - 1.) * scale.row(0.);
                                let mut rect = |x: f32, y: f32, width: f32, height: f32, color| {
                                    window.paint_quad(fill(
                                        Bounds::new(
                                            bounds.origin + point(px(x), px(y)),
                                            size(px(width.min(w - x)), px(height.min(h - y))),
                                        ),
                                        color,
                                    ));
                                };
                                rect(0., baseline, w, 1., colors::border_bright());
                                for (n, &v) in self.probe.regions[self.region].series[metric]
                                    .values
                                    .iter()
                                    .enumerate()
                                {
                                    if !v.is_finite() {
                                        continue;
                                    }
                                    let y = (h - 1.) * scale.row(v);
                                    rect(
                                        n as f32 * step,
                                        baseline.min(y),
                                        (step - 1.).max(1.),
                                        (y - baseline).abs().max(1.),
                                        colors::audio(),
                                    );
                                }
                                rect(
                                    ((i as f32 + 0.5) * step - 0.75).clamp(0., w - 1.),
                                    0.,
                                    1.5,
                                    h,
                                    colors::warning(),
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(metrics_list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_axes_keep_absolute_bins_and_exclude_equal_length_unrelated_columns() {
        let series = |axis, offset, length| AudioSeries {
            axis,
            first_index: offset,
            label: String::new(),
            unit: "idx",
            values: (0..length).map(|v| v as f32).collect(),
        };
        let items = [
            series("Bin", 0, 256),
            series("Band", 0, 256),
            series("Bin", 37, 219),
            series("Bin", 0, 0),
            series("Index", usize::MAX, 2),
        ];
        assert_eq!(axis_groups(&items), [vec![0, 2], vec![1]]);
        assert_eq!(reading(&items[2], 36), "—");
        assert_eq!(reading(&items[2], 37), "0 idx");
        assert_eq!(reading(&items[2], 255), "218 idx");
        assert_eq!(reading(&items[0], 255), "255 idx");
        assert_eq!(reading(&items[2], 256), "—");
    }

    #[test]
    fn compact_readings_keep_the_original_float() {
        for v in [0., -0.1, 1e-8, f32::from_bits(1), f32::MAX, f32::MIN] {
            let text = number(v);
            assert!(text.len() <= 16);
            assert_eq!(text.parse::<f32>().unwrap(), v);
        }
    }

    #[test]
    fn signed_and_flat_series_preserve_zero_and_missing_values() {
        let scale = Scale::for_values(&[-3., -1., 1., f32::NAN]).unwrap();
        assert_eq!(scale.row(-3.), 1.);
        assert_eq!(scale.row(1.), 0.);
        assert_eq!(scale.row(0.), 0.25);
        assert_eq!(Scale::for_values(&[0.]).unwrap().row(0.), 0.5);
        assert!(Scale::for_values(&[f32::NAN, f32::INFINITY]).is_none());
        let full = Scale::for_values(&[f32::MIN, f32::MAX]).unwrap();
        assert_eq!(full.row(0.), 0.5);
    }
}
