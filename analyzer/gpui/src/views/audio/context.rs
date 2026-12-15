use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

use analyzer_app::AppCommand;
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_decode::AudioContext;
use gpui::{
    App, Bounds, ContentMask, Corners, InteractiveElement, IntoElement, MouseButton, ParentElement,
    PathBuilder, Pixels, RenderImage, RenderOnce, Styled, TextAlign, Window, canvas, div, fill,
    point, px, rgb, size,
};
use image::{Rgba, RgbaImage};

use crate::{design::colors, stores::AppServices};

const WAVEFORM_HEIGHT: f32 = 60.;
const SPECTROGRAM_HEIGHT: usize = 224;

fn frequency_fraction(hz: f32, nyquist: f32) -> f32 {
    (hz / 700.).ln_1p() / (nyquist / 700.).ln_1p()
}

// Equal steps in dBFS from −96 to 0. The legend uses this exact same ramp.
fn palette(level: u8) -> [u8; 3] {
    const COLORS: [[u8; 3]; 6] = [
        [9, 13, 23],
        [16, 35, 72],
        [22, 77, 139],
        [13, 143, 179],
        [72, 209, 191],
        [255, 234, 119],
    ];
    let t = f32::from(level) * (COLORS.len() - 1) as f32 / 255.;
    let i = (t as usize).min(COLORS.len() - 2);
    std::array::from_fn(|ch| {
        let a = f32::from(COLORS[i][ch]);
        let b = f32::from(COLORS[i + 1][ch]);
        (a + (b - a) * (t - i as f32)).round() as u8
    })
}

/// Called once on the analysis worker. GPUI expects BGRA and the first image
/// row is the top of the plot, whereas FFT bins start at DC.
pub(crate) fn spectrogram_image(data: &AudioContext) -> RgbaImage {
    let lut: [_; 256] = std::array::from_fn(|level| {
        let [r, g, b] = palette(level as u8);
        Rgba([b, g, r, 255])
    });
    // Reducing 513 FFT bins to the height of the chart with bilinear sampling
    // can skip a narrow tone entirely. Pool the strongest bin in each band.
    let rows = data.bins.min(SPECTROGRAM_HEIGHT);
    let max_hz = data.pcm.sample_rate as f32 * 0.5;
    let bands: Vec<_> = (0..rows)
        .map(|i| {
            let boundary = |j: usize| {
                let hz = (j as f32 / rows as f32 * (max_hz / 700.).ln_1p()).exp_m1() * 700.;
                (hz / max_hz * data.bins as f32).round() as usize
            };
            let start = boundary(i).min(data.bins - 1);
            start..boundary(i + 1).clamp(start + 1, data.bins)
        })
        .collect();
    RgbaImage::from_fn(data.columns as u32, rows as u32, |x, y| {
        let band = &bands[rows - 1 - y as usize];
        let offset = x as usize * data.bins;
        let level = data.spectrogram[offset + band.start..offset + band.end]
            .iter()
            .copied()
            .max()
            .unwrap_or(0);
        lut[level as usize]
    })
}

/// Select exactly the visible undecoded interval, including an undecodable
/// tail. No adjacent packet is selected and no manufactured zero is measured.
fn gap_at(data: &AudioContext, visible: Range<usize>, sample: usize) -> Option<Range<usize>> {
    if !visible.contains(&sample) || sample >= data.samples() {
        return None;
    }
    let i = data.spans.partition_point(|s| s.samples.end <= sample);
    let left = i.checked_sub(1).map_or(0, |j| data.spans[j].samples.end);
    let right = data
        .spans
        .get(i)
        .map_or_else(|| data.samples(), |s| s.samples.start);
    (sample < right).then(|| left.max(visible.start)..right.min(visible.end))
}

/// All layers and hit tests use half-open, per-channel sample coordinates.
#[derive(Clone, Copy)]
struct Axis {
    left: f32,
    width: f32,
    start: usize,
    end: usize,
}

impl Axis {
    fn x(self, sample: usize) -> f32 {
        let relative = sample as f64 - self.start as f64;
        self.left + (relative * self.width as f64 / (self.end - self.start) as f64) as f32
    }

    fn sample(self, x: f32) -> usize {
        let fraction = (f64::from(x - self.left) / f64::from(self.width)).clamp(0., 1.);
        self.start + (fraction * (self.end - self.start) as f64) as usize
    }

    fn playhead_x(self, sample: usize) -> Option<f32> {
        (self.start..self.end)
            .contains(&sample)
            .then(|| self.x(sample))
    }

    fn clipped(self, range: Range<usize>) -> Option<(f32, f32)> {
        let start = range.start.max(self.start);
        let end = range.end.min(self.end);
        (start < end).then(|| (self.x(start), self.x(end)))
    }

    fn drag(self, from: f32, to: f32) -> Option<Range<usize>> {
        if (to - from).abs() < 3. {
            return None;
        }
        let first = self.sample(from.min(to)).min(self.end - 1);
        Some(first..self.sample(from.max(to)).max(first + 1))
    }
}

fn rectangle(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
}

fn label(window: &mut Window, cx: &mut App, x: f32, y: f32, align: f32, text: &str) {
    let mut style = window.text_style();
    style.color = colors::text_secondary();
    let rem = window.rem_size();
    let line = window.text_system().shape_line(
        text.to_owned().into(),
        rem * 0.7,
        &[style.to_run(text.len())],
        None,
    );
    let origin = point(px(x) - line.width() * align, px(y) - rem * 0.5);
    let _ = line.paint(origin, rem, TextAlign::Left, None, window, cx);
}

fn clock(seconds: f64) -> String {
    let ms = (seconds * 1000.).round() as i64;
    let sign = if ms < 0 { "−" } else { "" };
    let ms = ms.unsigned_abs();
    if ms < 60_000 {
        format!("{sign}{}.{:03} s", ms / 1000, ms % 1000)
    } else {
        format!(
            "{sign}{}:{:02}.{:03}",
            ms / 60_000,
            (ms / 1000) % 60,
            ms % 1000
        )
    }
}

fn waveform_columns(
    data: &AudioContext,
    axis: Axis,
    count: usize,
) -> impl Iterator<Item = (f32, f32)> {
    // At high zoom a single overview bin can cover most of a frame. Recover
    // the individual samples, bounding that extra work regardless of duration.
    let len = axis.end - axis.start;
    let stride = usize::from(data.pcm.channels);
    let exact = len <= 16_384;
    let scale = if exact {
        1.
    } else {
        data.waveform.len() as f64 / data.samples() as f64
    };
    let index = move |i: usize| (axis.start as f64 + len as f64 * i as f64 / count as f64) * scale;
    (0..count).map(move |i| {
        let start = index(i) as usize;
        let end = index(i + 1).ceil() as usize;
        let mut limits = (f32::INFINITY, f32::NEG_INFINITY);
        if exact {
            for &sample in &data.pcm.samples[start * stride..end.min(axis.end) * stride] {
                limits.0 = limits.0.min(sample);
                limits.1 = limits.1.max(sample);
            }
        } else {
            for &(lo, hi) in &data.waveform[start..end.min(data.waveform.len())] {
                limits.0 = limits.0.min(lo);
                limits.1 = limits.1.max(hi);
            }
        }
        limits
    })
}

fn paint_waveform(data: &AudioContext, axis: Axis, top: f32, height: f32, window: &mut Window) {
    let center = top + height * 0.5;
    window.paint_quad(fill(
        rectangle(axis.left, top, axis.width, height),
        colors::bg_panel(),
    ));
    window.paint_quad(fill(
        rectangle(axis.left, center, axis.width, 1.),
        colors::border_bright(),
    ));
    let count = (axis.width as usize).min(2048);
    let y = |v: f32| center - v.clamp(-1., 1.) * (height - 1.) * 0.5 - 0.5;
    for (i, (lo, hi)) in waveform_columns(data, axis, count).enumerate() {
        let x0 = (axis.width * i as f32 / count as f32).round();
        let x1 = (axis.width * (i + 1) as f32 / count as f32).round();
        window.paint_quad(fill(
            rectangle(axis.left + x0, y(hi), x1 - x0, y(lo) - y(hi) + 1.),
            colors::audio(),
        ));
    }
}

fn paint_gap(window: &mut Window, left: f32, right: f32, top: f32, height: f32) {
    window.paint_quad(fill(
        rectangle(left, top, (right - left).max(1.), height),
        colors::bg_elevated(),
    ));
    if right - left < 3. {
        return;
    }
    let mut lines = PathBuilder::stroke(px(1.));
    let mut x = left - height;
    while x < right {
        let start = x.max(left);
        let end = (x + height).min(right);
        lines.move_to(point(px(start), px(top + height - (start - x))));
        lines.line_to(point(px(end), px(top + height - (end - x))));
        x += 9.;
    }
    if let Ok(path) = lines.build() {
        window.paint_path(path, colors::border_bright());
    }
}

fn paint_legend(window: &mut Window, cx: &mut App, x: f32, top: f32, height: f32) {
    for i in 0..48 {
        let [r, g, b] = palette((255 - i * 255 / 47) as u8);
        let color = rgb(u32::from_be_bytes([0, r, g, b]));
        let y = top + height * i as f32 / 48.;
        window.paint_quad(fill(rectangle(x, y, 5., height / 48. + 0.5), color));
    }
    for (frac, text) in [
        (0., "0"),
        (0.25, "−24"),
        (0.5, "−48"),
        (0.75, "−72"),
        (1., "−96"),
    ] {
        label(window, cx, x + 9., top + frac * height, 0., text);
    }
}

fn paint_playhead(window: &mut Window, x: f32, top: f32, bottom: f32) {
    // When only the spectrogram is visible, keep the pointer at the top of
    // the scrolled viewport. Its position always comes from the audio clock.
    let mask = window.content_mask().bounds;
    let y = (top - 10.).max(f32::from(mask.top()) + 1.);
    if y >= bottom || y >= f32::from(mask.bottom()) {
        return;
    }
    let line = y + 6.;
    if line < bottom {
        window.paint_quad(fill(
            rectangle(x - 2., line, 4., bottom - line),
            colors::bg_canvas().opacity(0.78),
        ));
        window.paint_quad(fill(
            rectangle(x - 0.875, line, 1.75, bottom - line),
            colors::text_primary(),
        ));
    }
    let mut cap = PathBuilder::fill();
    cap.move_to(point(px(x - 6.), px(y)));
    cap.line_to(point(px(x + 6.), px(y)));
    cap.line_to(point(px(x + 6.), px(y + 5.)));
    cap.line_to(point(px(x), px(y + 11.)));
    cap.line_to(point(px(x - 6.), px(y + 5.)));
    cap.close();
    if let Ok(path) = cap.build() {
        window.paint_path(path, rgb(0xff728b));
    }
}

impl Charts {
    fn paint(
        self,
        bounds: Bounds<Pixels>,
        axis: Axis,
        legend: bool,
        playhead: Option<usize>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let rem = f32::from(window.rem_size());
        let top = f32::from(bounds.origin.y) + rem * 0.75;
        let bottom = f32::from(bounds.bottom()) - rem * 1.5;
        // In Workbench the inspector shares the window with this panel.
        // Keep the low frequencies and time axis in view as the pane grows.
        let wave_h = ((bottom - top - rem) * 0.215).clamp(36., WAVEFORM_HEIGHT);
        let heat_top = top + wave_h + rem;
        let heat_h = bottom - heat_top;
        let right = axis.left + axis.width;
        let duration = (axis.end - axis.start) as f64 / self.data.pcm.sample_rate as f64;
        let start_s = self.data.start_us as f64 / 1_000_000.
            + axis.start as f64 / self.data.pcm.sample_rate as f64;
        paint_waveform(&self.data, axis, top, wave_h, window);

        // Clip the original texture rather than cropping to integer image
        // columns. Zoomed-in frame markers must still line up with the waveform.
        let heat = rectangle(axis.left, heat_top, axis.width, heat_h);
        let whole = rectangle(
            axis.x(0),
            heat_top,
            axis.x(self.data.samples()) - axis.x(0),
            heat_h,
        );
        window.with_content_mask(Some(ContentMask { bounds: heat }), |window| {
            let _ = window.paint_image(whole, whole, Corners::all(px(0.)), self.image, 0, false);
        });

        let label_x = axis.left - 5.;
        for (fraction, text) in [(0., "+1"), (0.5, "0"), (1., "−1")] {
            label(window, cx, label_x, top + wave_h * fraction, 1., text);
        }
        let nyquist = self.data.pcm.sample_rate as f32 * 0.5;
        let mut last_y = bottom;
        for hz in [
            0., 250., 500., 1000., 2000., 4000., 8000., 12_000., 16_000., nyquist,
        ] {
            let y = bottom - heat_h * frequency_fraction(hz, nyquist);
            let min_gap = rem * 0.9;
            if hz > nyquist
                || (hz > 0. && last_y - y < min_gap)
                || (hz < nyquist && y - heat_top < min_gap)
            {
                continue;
            }
            let text = if hz == 0. {
                "0 Hz".to_owned()
            } else if hz < 1000. {
                format!("{hz:.0}")
            } else if hz % 1000. == 0. {
                format!("{}k", hz as usize / 1000)
            } else {
                format!("{:.2}k", hz / 1000.)
            };
            label(window, cx, label_x, y, 1., &text);
            if hz > 0. && hz < nyquist {
                window.paint_quad(fill(
                    rectangle(axis.left, y, axis.width, 1.),
                    colors::text_secondary().opacity(0.11),
                ));
            }
            last_y = y;
        }
        if legend {
            paint_legend(window, cx, right + 7., heat_top, heat_h);
            label(window, cx, right + 7., heat_top - rem, 0., "dBFS");
        }

        let fine = duration < 0.025;
        let spacing = if fine || start_s.abs() >= 600. {
            8.5
        } else {
            6.
        };
        let intervals = ((axis.width / (spacing * rem)).floor() as usize).clamp(1, 12);
        for i in 0..=intervals {
            let fraction = i as f32 / intervals as f32;
            let x = axis.left + axis.width * fraction;
            let align = if i == 0 {
                0.
            } else if i == intervals {
                1.
            } else {
                0.5
            };
            if i > 0 && i < intervals {
                window.paint_quad(fill(
                    rectangle(x, top, 1., bottom - top),
                    colors::text_secondary().opacity(0.18),
                ));
            }
            if i == 0 || axis.width > 1.5 * spacing * rem {
                let seconds = start_s + duration * f64::from(fraction);
                let text = if fine {
                    format!("{seconds:.6} s")
                } else {
                    clock(seconds)
                };
                label(window, cx, x, bottom + rem * 0.9, align, &text);
            }
        }

        // Zero-filled holes represent unavailable PCM, not measured silence.
        let spans = &self.data.spans;
        let from = spans.partition_point(|span| span.samples.end <= axis.start);
        let mut cursor = axis.start;
        for span in spans[from..]
            .iter()
            .take_while(|span| span.samples.start < axis.end)
        {
            if cursor < span.samples.start {
                paint_gap(
                    window,
                    axis.x(cursor),
                    axis.x(span.samples.start),
                    top,
                    bottom - top,
                );
            }
            cursor = span.samples.end;
        }
        if cursor < axis.end {
            paint_gap(window, axis.x(cursor), right, top, bottom - top);
        }

        if let Some((a, b)) = self.selection.and_then(|s| axis.clipped(s)) {
            let edge = colors::config();
            window.paint_quad(fill(
                rectangle(a, top, b - a, bottom - top),
                colors::field().opacity(0.26),
            ));
            for x in [a, b] {
                window.paint_quad(fill(rectangle(x - 0.75, top, 1.5, bottom - top), edge));
                window.paint_quad(fill(rectangle(x - 3., top - 2., 6., 4.), edge));
            }
        }
        if let Some((a, b)) = self.data.span(self.selected).and_then(|s| axis.clipped(s)) {
            let mark = colors::warning();
            window.paint_quad(fill(
                rectangle(a, top, b - a, bottom - top),
                mark.opacity(0.16),
            ));
            window.paint_quad(fill(rectangle(a, top, 1.5, bottom - top), mark));
            window.paint_quad(fill(rectangle(a, top - 2., (b - a).max(3.), 2.), mark));
        }
        if let Some(x) = playhead.and_then(|sample| axis.playhead_x(sample)) {
            paint_playhead(window, x, top, bottom);
        }
    }
}

#[derive(IntoElement)]
struct Charts {
    services: AppServices,
    data: Arc<AudioContext>,
    image: Arc<RenderImage>,
    selected: FrameId,
    visible: Range<usize>,
    selection: Option<Range<usize>>,
}

pub(super) fn render_charts(
    services: &AppServices,
    data: Arc<AudioContext>,
    image: Arc<RenderImage>,
    selected: FrameId,
    visible: Range<usize>,
    selection: Option<Range<usize>>,
) -> impl IntoElement + use<> {
    Charts {
        services: services.clone(),
        data,
        image,
        selected,
        visible,
        selection,
    }
}

impl RenderOnce for Charts {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let sid = self.services.engine.read(cx).active_tab().id;
        let playhead = self.services.audio_context.read(cx).playhead();
        let first = self.visible.start;
        let last = self.visible.end.min(self.data.samples());
        let gesture_key = format!("context-{:p}-{first}-{last}", Arc::as_ptr(&self.data));
        // Selection updates re-render this element while the button is down.
        // A different decoded window or zoom level must not inherit that press.
        let press = window
            .use_keyed_state(gesture_key, cx, |_, _| Rc::new(Cell::new(None::<f32>)))
            .read(cx)
            .clone();
        let hit = Rc::new(Cell::new(None::<Axis>));
        let focus = self.services.audio_context.read(cx).focus.clone();
        let down = press.clone();
        let down_hit = hit.clone();
        let moving = press.clone();
        let move_hit = hit.clone();
        let move_svc = self.services.clone();
        let up_hit = hit.clone();
        let up_svc = self.services.clone();
        let up_data = self.data.clone();
        let original = self.data.clone();
        let is_current = move |services: &AppServices, cx: &App| {
            services
                .engine
                .read(cx)
                .engine
                .try_active_tab()
                .is_some_and(|tab| tab.id == sid)
                && services
                    .audio_context
                    .read(cx)
                    .plot
                    .as_ref()
                    .is_some_and(|plot| {
                        Arc::ptr_eq(&plot.data, &original) && plot.visible == (first..last)
                    })
        };
        let move_current = is_current.clone();
        let release = move |x: f32, inside: bool, window: &mut Window, cx: &mut App| {
            let (Some(from), Some(axis)) = (press.take(), up_hit.get()) else {
                return;
            };
            if !is_current(&up_svc, cx) {
                return;
            }
            if let Some(range) = axis.drag(from, x) {
                up_svc
                    .audio_context
                    .update(cx, |state, cx| state.select(Some(range), cx));
            } else if inside {
                let sample = axis.sample(from).min(axis.end - 1);
                let gap = gap_at(&up_data, first..last, sample);
                up_svc
                    .audio_context
                    .update(cx, |state, cx| state.select(gap, cx));
                if let Some(frame) = up_data.frame_at(sample) {
                    up_svc.dispatch(
                        AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
                        Some(window),
                        cx,
                    );
                }
            }
        };
        let release_out = release.clone();
        div()
            .id("audio-context-charts")
            .w_full()
            .h(px(WAVEFORM_HEIGHT + SPECTROGRAM_HEIGHT as f32) + window.rem_size() * 3.25)
            .min_h(px(180.))
            .flex_initial()
            .overflow_hidden()
            .cursor_crosshair()
            .on_mouse_down(MouseButton::Left, move |ev, w, cx| {
                w.focus(&focus, cx);
                let x = f32::from(ev.position.x);
                if let Some(axis) = down_hit.get()
                    && (axis.left..=axis.left + axis.width).contains(&x)
                {
                    down.set(Some(x));
                }
            })
            .on_mouse_move(move |ev, _, cx| {
                if ev.pressed_button == Some(MouseButton::Left)
                    && let (Some(from), Some(axis)) = (moving.get(), move_hit.get())
                    && let Some(range) = axis.drag(from, ev.position.x.into())
                    && move_current(&move_svc, cx)
                {
                    move_svc
                        .audio_context
                        .update(cx, |state, cx| state.select(Some(range), cx));
                }
            })
            .on_mouse_up(MouseButton::Left, move |ev, w, cx| {
                release(ev.position.x.into(), true, w, cx)
            })
            .on_mouse_up_out(MouseButton::Left, move |ev, w, cx| {
                release_out(ev.position.x.into(), false, w, cx)
            })
            .child(
                canvas(
                    move |bounds, window, _| {
                        let rem = f32::from(window.rem_size());
                        let w = f32::from(bounds.size.width);
                        let legend = w >= 20. * rem;
                        let axis = Axis {
                            left: f32::from(bounds.origin.x) + 2.8 * rem,
                            width: w - if legend { 6. * rem } else { 3. * rem },
                            start: first,
                            end: last,
                        };
                        hit.set((axis.width > 1. && first < last).then_some(axis));
                        (hit.get(), legend)
                    },
                    move |bounds, (axis, legend), window, cx| {
                        if let Some(axis) = axis
                            && self.data.pcm.sample_rate > 0
                        {
                            self.paint(bounds, axis, legend, playhead, window, cx);
                        }
                    },
                )
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_decode::DecodedAudioChunk;

    fn fixture() -> AudioContext {
        AudioContext {
            start_us: -100_000,
            pcm: DecodedAudioChunk {
                sample_rate: 48_000,
                channels: 2,
                samples: vec![1., -1., -0.5, 0.25, 0.25, 0.1, 0., 0.],
            },
            spans: Vec::new(),
            waveform: vec![(-1., 1.)],
            spectrogram: vec![0; 2 * 513],
            columns: 2,
            bins: 513,
            skipped: 0,
        }
    }

    #[test]
    fn a_gap_click_is_clipped_to_the_visible_window_and_excludes_real_silence() {
        let mut data = fixture();
        data.spans = vec![
            analyzer_decode::AudioSpan {
                frame_id: FrameId(1),
                samples: 1..2,
            },
            analyzer_decode::AudioSpan {
                frame_id: FrameId(3),
                samples: 3..4,
            },
        ];
        assert_eq!(gap_at(&data, 0..4, 0), Some(0..1));
        assert_eq!(gap_at(&data, 0..4, 2), Some(2..3));
        assert_eq!(gap_at(&data, 0..4, 3), None);
        assert_eq!(gap_at(&data, 0..4, 4), None);
        data.spans.pop();
        assert_eq!(gap_at(&data, 3..4, 3), Some(3..4));
    }

    #[test]
    fn shared_axis_clips_frames_and_normalizes_backward_drags_after_zoom() {
        let axis = Axis {
            left: 50.,
            width: 400.,
            start: 500,
            end: 1500,
        };
        assert_eq!(axis.sample(axis.x(750)), 750);
        assert_eq!(axis.sample(axis.x(1000)), 1000);
        assert_eq!(axis.clipped(300..500), None);
        assert_eq!(axis.clipped(300..750), Some((50., 150.)));
        assert_eq!(axis.clipped(1250..1700), Some((350., 450.)));
        assert_eq!(axis.drag(350., 150.), Some(750..1250));
        assert_eq!(axis.drag(150., 350.), Some(750..1250));
        assert_eq!(axis.drag(80., 82.), None);
        assert_eq!(axis.drag(20., 900.), Some(500..1500));
        assert_eq!(clock(-0.125), "−0.125 s");
        assert_eq!(clock(59.9999), "1:00.000");
    }

    #[test]
    fn playback_tracks_samples_without_snapping_to_frames_or_visible_edges() {
        let axis = Axis {
            left: 139.25,
            width: 640.5,
            start: 1_234_560,
            end: 1_234_624,
        };
        assert_eq!(axis.playhead_x(axis.start - 1), None);
        assert_eq!(axis.playhead_x(axis.start), Some(axis.left));
        assert_eq!(axis.playhead_x(axis.end), None);
        assert_eq!(axis.playhead_x(axis.end + 1), None);
        for sample in axis.start..axis.end {
            let x = axis.playhead_x(sample).unwrap();
            assert_eq!(axis.sample(x), sample);
            assert_eq!(axis.clipped(sample..sample + 1).unwrap().0, x);
        }
    }

    #[test]
    fn zoomed_waveform_uses_only_visible_samples_across_both_channels() {
        let data = fixture();
        let axis = Axis {
            left: 0.,
            width: 400.,
            start: 1,
            end: 3,
        };
        assert_eq!(
            waveform_columns(&data, axis, 2).collect::<Vec<_>>(),
            [(-0.5, 0.25), (0.1, 0.25)]
        );
    }

    #[test]
    fn texture_runs_from_nyquist_to_dc_and_preserves_a_single_bin_peak() {
        let mut data = fixture();
        data.spectrogram[0] = 255;
        data.spectrogram[513 + 512] = 255;
        data.spectrogram[300] = 255;
        let image = spectrogram_image(&data);
        assert_eq!(image.height(), SPECTROGRAM_HEIGHT as u32);
        let top = 0;
        let bottom = image.height() - 1;
        let bright = Rgba([119, 234, 255, 255]);
        let dark = Rgba([23, 13, 9, 255]);
        assert_eq!(*image.get_pixel(0, top), dark);
        assert_eq!(*image.get_pixel(0, bottom), bright);
        assert_eq!(*image.get_pixel(1, top), bright);
        assert_eq!(*image.get_pixel(1, bottom), dark);
        assert!((1..bottom - 1).any(|y| *image.get_pixel(0, y) == bright));
    }

    #[test]
    fn frequency_ticks_follow_the_energy_of_the_corresponding_fft_bins() {
        let mut data = fixture();
        let nyquist = data.pcm.sample_rate as f32 * 0.5;
        for hz in [250., 500., 1000., 2000., 4000., 8000., 12_000., 16_000.] {
            let bin = (hz / nyquist * (data.bins - 1) as f32).round() as usize;
            data.spectrogram.fill(0);
            data.spectrogram[bin] = 255;
            let image = spectrogram_image(&data);
            let y = (1. - frequency_fraction(hz, nyquist)) * image.height() as f32;
            assert!(
                (0..image.height()).any(|row| {
                    (row as f32 + 0.5 - y).abs() <= 2. && image.get_pixel(0, row)[2] == 255
                }),
                "missing energy at {hz} Hz"
            );
        }
    }
}
