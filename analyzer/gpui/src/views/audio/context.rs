use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

use analyzer_app::AppCommand;
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_playback::{AudioAnalysis, AudioContext, frame::measured_ranges};
use gpui::StatefulInteractiveElement as _;
use gpui::{
    App, Bounds, ContentMask, Corners, InteractiveElement, IntoElement, MouseButton, ParentElement,
    PathBuilder, Pixels, RenderImage, RenderOnce, Styled, TextAlign, Window, canvas, div, fill,
    point, px, rgb, size,
};
use image::{Rgba, RgbaImage};
use rust_i18n::t;

use crate::{design::colors, stores::AppServices};

const SPECTROGRAM_HEIGHT: usize = 384;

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

/// Rendered off the UI thread. GPUI expects BGRA and the first image
/// row is the top of the plot, whereas FFT bins start at DC.
pub(crate) fn spectrogram_image(data: &AudioContext, channel: Option<usize>) -> RgbaImage {
    let planes = match channel {
        Some(i) => &data.channels[i..=i],
        None => &data.channels,
    };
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
        let level = planes
            .iter()
            .flat_map(|ch| &ch.spectrogram[offset + band.start..offset + band.end])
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
    style.color = rgb(0xc3d0db).into();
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
    channel: usize,
) -> impl Iterator<Item = Option<(f32, f32)>> {
    // Resolve small windows from PCM. A zoomed-out view touches at most
    // the envelope bins of this channel, regardless of recording length.
    let len = axis.end - axis.start;
    let exact = len <= 16_384;
    let bins = &data.channels[channel].waveform;
    let stride = data.pcm.layout.len();
    let full = data.samples();
    (0..count).map(move |i| {
        let edge = |n: usize| axis.start + (len as u64 * n as u64 / count as u64) as usize;
        let range = edge(i)..edge(i + 1).max(edge(i) + 1).min(axis.end);
        let mut runs = measured_ranges(&data.pcm.gaps, range.clone());
        let combine = |(lo, hi): (f32, f32), (a, b)| (lo.min(a), hi.max(b));
        if exact {
            runs.flat_map(|r| {
                data.pcm.samples[r.start * stride..r.end * stride].chunks_exact(stride)
            })
            .map(|v| (v[channel], v[channel]))
            .reduce(combine)
        } else {
            // A partly covered envelope bin can also intersect a column that
            // is entirely missing. Do not copy a neighboring peak into it.
            runs.next()?;
            let at = |n: usize| (((n as u64 + 1) * bins.len() as u64 - 1) / full as u64) as usize;
            bins[at(range.start)..=at(range.end - 1)]
                .iter()
                .flatten()
                .copied()
                .reduce(combine)
        }
    })
}

fn paint_waveform(
    data: &AudioContext,
    axis: Axis,
    top: f32,
    height: f32,
    window: &mut Window,
    cx: &mut App,
) {
    let count = (axis.width as usize).clamp(1, 2048);
    let lane_height = height / data.channels.len() as f32;
    let mut lanes: Vec<_> = (0..data.channels.len())
        .map(|ch| waveform_columns(data, axis, count, ch).collect::<Vec<_>>())
        .collect();
    let peak = lanes
        .iter()
        .flatten()
        .flatten()
        .fold(0_f32, |p, (lo, hi)| p.max(lo.abs()).max(hi.abs()));
    // A common power-of-two display gain preserves channel balance,
    // never amplifies silence, and never changes measurements or output.
    let gain = display_gain(peak);
    if gain > 1. {
        label(
            window,
            cx,
            axis.left + axis.width + 7.,
            top + 9.,
            0.,
            &format!("×{gain:.0}"),
        );
    }
    for (channel, lane) in lanes.drain(..).enumerate() {
        let y0 = top + lane_height * channel as f32;
        let center = y0 + lane_height * 0.5;
        let ink = if channel.is_multiple_of(2) {
            rgb(0x4adecb)
        } else {
            rgb(0x80baff)
        };
        let title = data.pcm.layout.label(channel);
        label(window, cx, axis.left - 7., center, 1., &title);
        window.paint_quad(fill(
            rectangle(axis.left, y0, axis.width, lane_height - 1.),
            rgb(0x152027),
        ));
        window.paint_quad(fill(
            rectangle(axis.left, center, axis.width, 1.),
            rgb(0x52646d),
        ));
        let y = |v: f32| center - (v * gain).clamp(-1., 1.) * (lane_height - 5.) * 0.5 - 0.5;
        let mut path = PathBuilder::stroke(px(1.15));
        let mut connected = false;
        for (i, column) in lane.into_iter().enumerate() {
            let Some((lo, hi)) = column else {
                connected = false;
                continue;
            };
            let x0 = (axis.width * i as f32 / count as f32).round();
            let x1 = (axis.width * (i + 1) as f32 / count as f32).round();
            if axis.end - axis.start < count * 2 {
                let at = point(px(axis.left + x0), px(y((lo + hi) * 0.5)));
                if connected {
                    path.line_to(at)
                } else {
                    path.move_to(at);
                    connected = true;
                }
            }
            window.paint_quad(fill(
                rectangle(axis.left + x0, y(hi), x1 - x0, y(lo) - y(hi) + 1.),
                ink,
            ));
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, ink);
        }
    }
}

fn display_gain(peak: f32) -> f32 {
    if !peak.is_finite() || peak <= 0. {
        return 1.;
    }
    2_f32.powi((-peak.log2()).floor().clamp(0., 4.) as i32)
}

pub(super) fn paint_gap(window: &mut Window, left: f32, right: f32, top: f32, height: f32) {
    window.paint_quad(fill(
        rectangle(left, top, (right - left).max(1.), height),
        rgb(0x26323c),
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
        window.paint_path(path, rgb(0x3d4b55));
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
            gpui::black().opacity(0.65),
        ));
        window.paint_quad(fill(
            rectangle(x - 0.875, line, 1.75, bottom - line),
            rgb(0xff728b),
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

/// Leave one line for the cursor, the time ruler and dBFS, five level
/// ticks, and a readable waveform for each channel. A larger stage uses
/// all remaining room. Only a smaller stage needs vertical scrolling.
pub(super) fn minimum_height(rem: Pixels, channels: usize) -> Pixels {
    rem * 9. + px(24. * channels as f32)
}

/// Display and hit testing share exactly the same time and frequency axes.
#[derive(Clone, Copy)]
struct ChartLayout {
    top: f32,
    bottom: f32,
    wave_height: f32,
    heat_top: f32,
}
impl ChartLayout {
    fn new(bounds: Bounds<Pixels>, rem: f32, channels: usize) -> Self {
        let top = f32::from(bounds.top()) + rem * 1.85;
        let bottom = f32::from(bounds.bottom()) - rem * 1.6;
        let available = bottom - top - rem;
        let wave_height = (available * 0.32)
            .min(available - rem * 4.5)
            .clamp(24. * channels as f32, 73. * channels as f32);
        Self {
            top,
            bottom,
            wave_height,
            heat_top: top + wave_height + rem,
        }
    }
    fn inside(self, y: f32) -> bool {
        (self.top..self.top + self.wave_height).contains(&y)
            || (self.heat_top..self.bottom).contains(&y)
    }
    fn cursor(self, data: &AudioContext, axis: Axis, window: &mut Window, cx: &mut App) {
        let mouse = window.mouse_position();
        let (x, y) = (f32::from(mouse.x), f32::from(mouse.y));
        let caption = if (axis.left..axis.left + axis.width).contains(&x)
            && self.inside(y)
            && window.content_mask().bounds.contains(&mouse)
        {
            let sample = axis.sample(x).min(axis.end - 1);
            let point = if y >= self.heat_top {
                window.paint_quad(fill(
                    rectangle(axis.left, y, axis.width, 1.),
                    gpui::white().opacity(0.49),
                ));
                Some(frequency_bin(
                    (self.bottom - y) / (self.bottom - self.heat_top),
                    data.pcm.sample_rate,
                    data.bins,
                ))
            } else {
                None
            };
            window.paint_quad(fill(
                rectangle(x, self.top, 1., self.bottom - self.top),
                gpui::white().opacity(0.72),
            ));
            probe_description(data, sample, point)
        } else {
            t!("audio_legend").into_owned()
        };
        let txt = if axis.width < 420. {
            caption.split("      ").next().unwrap_or(&caption)
        } else {
            &caption
        };
        label(
            window,
            cx,
            axis.left,
            self.top - f32::from(window.rem_size()) * 0.95,
            0.,
            txt,
        );
    }
}

fn frequency_bin(fraction: f32, sample_rate: u32, bins: usize) -> usize {
    let nyquist = sample_rate as f32 * 0.5;
    let hz = (fraction.clamp(0., 1.) * (nyquist / 700.).ln_1p()).exp_m1() * 700.;
    let last = bins.saturating_sub(1);
    ((hz / nyquist * last as f32).round() as usize).min(last)
}

/// The visible window can start in the middle of an access unit. Only an
/// exact frame and layout match can carry a cursor into its measurements.
pub(super) fn local_sample(
    data: &AudioContext,
    frame: FrameId,
    sample: usize,
    analysis: &AudioAnalysis,
) -> Option<usize> {
    let (source, local) = data.frame_sample(sample)?;
    (source == frame
        && data.pcm.sample_rate == analysis.sample_rate
        && data.pcm.layout == analysis.layout
        && analysis.sample(0, local).is_some())
    .then_some(local)
}

pub(super) fn probe_description(data: &AudioContext, sample: usize, bin: Option<usize>) -> String {
    let time = clock(data.start_us as f64 / 1e6 + sample as f64 / f64::from(data.pcm.sample_rate));
    let Some(frame) = data.frame_at(sample) else {
        return t!("audio_no_samples", frame = time).into_owned();
    };
    let count = data.pcm.layout.len();
    let mut caption = format!("{time} · #{}", frame.0);
    if let Some(i) = bin {
        let Some(hz) = data.frequency_hz(i) else {
            return caption;
        };
        caption.push_str(&t!("audio_column", frequency = hz : {:.2}));
    } else {
        caption.push_str(" · PCM");
    }
    for ch in 0..count {
        let name = data.pcm.layout.label(ch);
        let value = match bin {
            Some(i) => data
                .spectrum_at(sample, ch)
                .and_then(|s| s.get(i))
                .map(|&level| {
                    if level == 0 {
                        "≤−96 dBFS".to_string()
                    } else {
                        format!("{:.1} dBFS", f32::from(level) * 96. / 255. - 96.)
                    }
                }),
            None => data
                .pcm
                .samples
                .get(sample * count + ch)
                .map(|v| format!("{v:+.4}")),
        };
        if let Some(text) = value {
            caption.push_str(&format!(" · {name} {text}"));
        }
    }
    caption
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
        let layout = ChartLayout::new(bounds, rem, self.data.channels.len());
        let ChartLayout {
            top,
            bottom,
            heat_top,
            ..
        } = layout;
        let wave_h = layout.wave_height;
        let heat_h = bottom - heat_top;
        let right = axis.left + axis.width;
        let duration = (axis.end - axis.start) as f64 / self.data.pcm.sample_rate as f64;
        let start_s = self.data.start_us as f64 / 1_000_000.
            + axis.start as f64 / self.data.pcm.sample_rate as f64;
        paint_waveform(&self.data, axis, top, wave_h, window, cx);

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

        let label_x = axis.left - 7.;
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
                    gpui::white().opacity(0.13),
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
                    gpui::white().opacity(0.16),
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
            let edge: gpui::Hsla = rgb(0x84beff).into();
            window.paint_quad(fill(
                rectangle(a, top, b - a, bottom - top),
                edge.opacity(0.21),
            ));
            for x in [a, b] {
                window.paint_quad(fill(rectangle(x - 0.75, top, 1.5, bottom - top), edge));
                window.paint_quad(fill(rectangle(x - 3., top - 2., 6., 4.), edge));
            }
        }
        for (a, b) in self
            .data
            .frame_spans(self.selected)
            .iter()
            .filter_map(|s| axis.clipped(s.samples.clone()))
        {
            let mark: gpui::Hsla = rgb(0xffd068).into();
            window.paint_quad(fill(
                rectangle(a, top, b - a, bottom - top),
                mark.opacity(0.16),
            ));
            window.paint_quad(fill(rectangle(a, top, 1.5, bottom - top), mark));
            window.paint_quad(fill(rectangle(a, top - 2., (b - a).max(3.), 2.), mark));
        }
        if let Some((n, bin)) = self
            .services
            .audio_context
            .read(cx)
            .visible_plot(cx)
            .and_then(|plot| plot.probe)
            && let Some(x) = axis.playhead_x(n)
        {
            let ink = rgb(0xffdc83);
            window.paint_quad(fill(rectangle(x - 0.75, top, 1.5, bottom - top), ink));
            if let Some(hz) = bin.and_then(|i| self.data.frequency_hz(i)) {
                let y = bottom - heat_h * frequency_fraction(hz as f32, nyquist);
                window.paint_quad(fill(rectangle(x - 6., y - 1., 12., 2.), ink));
            }
        }
        layout.cursor(&self.data, axis, window, cx);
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
        let channels = self.data.channels.len();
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
        let drawing = Rc::new(Cell::new(None::<ChartLayout>));
        let mouse_area = drawing.clone();
        let release_area = drawing.clone();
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
                    .visible_plot(cx)
                    .is_some_and(|plot| {
                        Arc::ptr_eq(&plot.data, &original) && plot.visible == (first..last)
                    })
        };
        let move_current = is_current.clone();
        let release = move |x: f32, y: f32, inside: bool, window: &mut Window, cx: &mut App| {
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
                    let bin = release_area
                        .get()
                        .filter(|r| y >= r.heat_top && y <= r.bottom)
                        .map(|r| {
                            frequency_bin(
                                (r.bottom - y) / (r.bottom - r.heat_top),
                                up_data.pcm.sample_rate,
                                up_data.bins,
                            )
                        });
                    up_svc
                        .audio_context
                        .update(cx, |state, cx| state.measure(sample, bin, cx));
                    up_svc.dispatch(
                        AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
                        Some(window),
                        cx,
                    );
                }
            }
        };
        let release_out = release.clone();
        // Capture the owning view during layout. A deferred hover callback
        // runs outside the paint stack and cannot call Window::current_view.
        let chart_view = window.current_view();
        div()
            .id("audio-context-charts")
            .w_full()
            .flex_1()
            .min_h_0()
            .bg(colors::screen())
            .role(gpui::Role::Group)
            .aria_label(format!(
                "{} · {}",
                t!("audio_description"),
                super::frame::layout_name(&self.data.pcm.layout)
            ))
            .overflow_hidden()
            .cursor_crosshair()
            .on_mouse_down(MouseButton::Left, move |ev, w, cx| {
                w.focus(&focus, cx);
                let x = f32::from(ev.position.x);
                if let Some(axis) = down_hit.get()
                    && (axis.left..=axis.left + axis.width).contains(&x)
                    && mouse_area
                        .get()
                        .is_some_and(|r| r.inside(f32::from(ev.position.y)))
                {
                    down.set(Some(x));
                }
            })
            .on_hover(move |_, _, cx| cx.notify(chart_view))
            .on_mouse_move(move |ev, _, cx| {
                cx.notify(chart_view);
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
                release(ev.position.x.into(), ev.position.y.into(), true, w, cx)
            })
            .on_mouse_up_out(MouseButton::Left, move |ev, w, cx| {
                release_out(ev.position.x.into(), ev.position.y.into(), false, w, cx)
            })
            .child(
                canvas(
                    move |bounds, window, _| {
                        let rem = f32::from(window.rem_size());
                        let w = f32::from(bounds.size.width);
                        let legend = w >= 20. * rem;
                        let axis = Axis {
                            left: f32::from(bounds.origin.x) + 3.4 * rem,
                            width: w - if legend { 6.6 * rem } else { 3.6 * rem },
                            start: first,
                            end: last,
                        };
                        drawing.set(Some(ChartLayout::new(bounds, rem, channels)));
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
    use analyzer_playback::DecodedAudioChunk;

    #[test]
    fn a_short_plot_still_exposes_both_waveforms_and_the_full_frequency_axis() {
        for rem in [14., 16., 20.] {
            for channels in [1, 2, 6, 8] {
                let minimum = f32::from(minimum_height(px(rem), channels));
                assert!(minimum <= 9. * rem + 24. * channels as f32);
                for h in [minimum, 244., 390., 640.]
                    .into_iter()
                    .filter(|&h| h >= minimum)
                {
                    let layout = ChartLayout::new(rectangle(10., 12., 748., h), rem, channels);
                    assert!(layout.bottom - layout.heat_top >= rem * 4.5);
                    assert!(layout.wave_height >= 24. * channels as f32);
                    assert!(layout.inside(layout.top + 0.5));
                    assert!(!layout.inside(layout.heat_top - 1.));
                    assert!(layout.inside(layout.bottom - 0.5));
                    assert!(layout.bottom + rem < 12. + h);
                }
            }
        }
    }

    fn fixture() -> AudioContext {
        AudioContext {
            start_us: -100_000,
            pcm: DecodedAudioChunk {
                gaps: Vec::new(),
                sample_rate: 48_000,
                layout: analyzer_playback::ChannelLayout::stereo(),
                probe: None,
                samples: vec![1., -1., -0.5, 0.25, 0.25, 0.1, 0., 0.],
            },
            spans: Vec::new(),
            channels: vec![
                analyzer_playback::AudioChannelPlot {
                    waveform: vec![Some((-1., 1.))],
                    spectrogram: vec![0; 2 * 513]
                };
                2
            ],
            columns: 2,
            bins: 513,
            skipped: 0,
        }
    }

    #[test]
    fn a_gap_click_is_clipped_to_the_visible_window_and_excludes_real_silence() {
        let mut data = fixture();
        data.spans = vec![
            analyzer_playback::AudioSpan {
                frame_id: FrameId(1),
                first_sample: 0,
                samples: 1..2,
            },
            analyzer_playback::AudioSpan {
                frame_id: FrameId(3),
                first_sample: 0,
                samples: 3..4,
            },
        ];
        assert_eq!(data.span_levels(FrameId(1), 0).map(|v| v.rms), Some(0.5));
        assert_eq!(data.span_levels(FrameId(1), 1).map(|v| v.rms), Some(0.25));
        assert_eq!(data.span_levels(FrameId(1), 2), None);
        assert_eq!(data.span_levels(FrameId(2), 0), None);
        assert_eq!(data.span_levels(FrameId(3), 0).map(|v| v.rms), Some(0.));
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
            waveform_columns(&data, axis, 2, 0).collect::<Vec<_>>(),
            [Some((-0.5, -0.5)), Some((0.25, 0.25))]
        );
        assert_eq!(
            waveform_columns(&data, axis, 2, 1).collect::<Vec<_>>(),
            [Some((0.25, 0.25)), Some((0.1, 0.1))]
        );
    }

    #[test]
    fn waveform_excludes_missing_samples_even_in_a_mixed_pixel() {
        let mut data = fixture();
        data.pcm.gaps = vec![0..1, 2..3];
        let axis = Axis {
            left: 0.,
            width: 4.,
            start: 0,
            end: 4,
        };
        assert_eq!(
            waveform_columns(&data, axis, 4, 0).collect::<Vec<_>>(),
            [None, Some((-0.5, -0.5)), None, Some((0., 0.))]
        );
        assert_eq!(
            waveform_columns(&data, axis, 2, 0).collect::<Vec<_>>(),
            [Some((-0.5, -0.5)), Some((0., 0.))]
        );
    }

    #[test]
    fn signed_context_gain_is_shared_and_never_changes_silence() {
        assert_eq!(display_gain(0.), 1.);
        assert_eq!(display_gain(0.4), 2.);
        assert_eq!(display_gain(0.001), 16.);
        let layout = ChartLayout::new(rectangle(0., 0., 800., 390.), 16., 2);
        assert!(layout.bottom - layout.heat_top >= 210.);
        assert!(!layout.inside(layout.bottom + 1.));
    }

    #[test]
    fn matching_context_readings_distinguish_left_right_and_gaps() {
        let mut data = fixture();
        data.spans.push(analyzer_playback::AudioSpan {
            frame_id: FrameId(3),
            first_sample: 0,
            samples: 0..2,
        });
        let bin = frequency_bin(frequency_fraction(750., 24000.), 48_000, 513);
        assert_eq!(bin, 16);
        data.channels[0].spectrogram[bin] = 255;
        data.channels[1].spectrogram[bin] = 128;
        let probe = probe_description(&data, 1, Some(bin));
        assert!(
            probe.contains("750.00 Hz")
                && probe.contains("FL 0.0 dBFS")
                && probe.contains("FR -47.8 dBFS"),
            "{probe}"
        );
        assert!(probe_description(&data, 2, Some(bin)).contains("No decoded samples"));
        assert!(!probe_description(&data, 2, None).contains("PCM"));
    }

    #[test]
    fn six_native_planes_share_a_clock_and_the_display_can_isolate_a_band() {
        let mut data = fixture();
        data.pcm.layout = analyzer_playback::ChannelLayout::surround_5_1();
        data.pcm.samples = vec![
            0.1, -0.1, 0.2, -0.25, 0.5, -0.75, 0.2, -0.2, 0.4, -0.5, 1., -1.,
        ];
        data.channels.resize(6, data.channels[0].clone());
        data.channels[5].spectrogram[0] = 255;
        data.spans.push(analyzer_playback::AudioSpan {
            frame_id: FrameId(42),
            first_sample: 256,
            samples: 0..2,
        });
        let axis = Axis {
            left: 0.,
            width: 2.,
            start: 0,
            end: 2,
        };
        assert_eq!(
            waveform_columns(&data, axis, 2, 5).collect::<Vec<_>>(),
            [Some((-0.75, -0.75)), Some((-1., -1.))]
        );
        let levels = probe_description(&data, 0, None);
        assert!(
            levels.contains("LFE -0.2500") && levels.contains("SR -0.7500"),
            "{levels}"
        );
        assert!(probe_description(&data, 0, Some(0)).contains("SR 0.0 dBFS"));
        let right = spectrogram_image(&data, Some(5));
        assert_eq!(right, spectrogram_image(&data, None));
        assert_ne!(right, spectrogram_image(&data, Some(4)));
        assert_eq!(data.frame_sample(1), Some((FrameId(42), 257)));
        assert!(data.span_levels(FrameId(42), 5).unwrap().rms > 0.8);
    }

    #[test]
    fn clipped_probe_keeps_frame_relative_sample_and_rejects_other_epochs_and_gaps() {
        let mut data = fixture();
        let id = FrameId(7);
        data.spans.push(analyzer_playback::AudioSpan {
            frame_id: id,
            first_sample: 2,
            samples: 1..3,
        });
        let mut analysis = data.pcm.analysis();
        assert_eq!(local_sample(&data, id, 1, &analysis), Some(2));
        assert_eq!(local_sample(&data, id, 2, &analysis), Some(3));
        assert_eq!(local_sample(&data, id, 3, &analysis), None);
        assert_eq!(local_sample(&data, FrameId(6), 1, &analysis), None);
        analysis.sample_rate = 44_100;
        assert_eq!(local_sample(&data, id, 1, &analysis), None);
        analysis.sample_rate = data.pcm.sample_rate;
        analysis.layout = analyzer_playback::ChannelLayout::discrete(2);
        assert_eq!(local_sample(&data, id, 1, &analysis), None);
    }

    #[test]
    fn texture_runs_from_nyquist_to_dc_and_preserves_a_single_bin_peak() {
        let mut data = fixture();
        data.channels[0].spectrogram[0] = 255;
        data.channels[1].spectrogram[513 + 512] = 255;
        data.channels[0].spectrogram[300] = 255;
        let image = spectrogram_image(&data, None);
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
            data.channels[0].spectrogram.fill(0);
            data.channels[0].spectrogram[bin] = 255;
            let image = spectrogram_image(&data, None);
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
