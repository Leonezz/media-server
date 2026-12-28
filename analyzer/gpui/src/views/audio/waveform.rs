//! Sample-preserving display envelope and a probe in PCM sample coordinates.
use super::*;

/// Reduce to visible columns only when several samples share a pixel. Keep
/// signed extrema, including the last sample in uneven-width groups.
fn waveform_columns(samples: &[f32], width: usize) -> impl ExactSizeIterator<Item = (f32, f32)> {
    let count = samples.len().min(width);
    (0..count).map(move |i| {
        let group = &samples[i * samples.len() / count..(i + 1) * samples.len() / count];
        group
            .iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &value| {
                (lo.min(value), hi.max(value))
            })
    })
}

pub(super) fn sample_at(fraction: f32, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    fraction
        .is_finite()
        .then(|| ((fraction.clamp(0., 1.) * count as f32) as usize).min(last))
}

fn sample_center(index: usize, count: usize) -> f32 {
    (index as f32 + 0.5) / count as f32
}

pub(super) fn pcm_level(value: impl Into<f64>) -> String {
    let value = value.into();
    if value == 0. {
        return "0".to_owned();
    }
    if value.abs() < 0.00001 {
        format!("{value:+.3e}")
    } else {
        format!("{value:+.6}")
    }
}

pub(super) fn waveform(
    samples: std::sync::Arc<[f32]>,
    gaps: std::sync::Arc<[std::ops::Range<usize>]>,
    color: Hsla,
    channel: usize,
    probe: Option<usize>,
    interactive: Option<&AppServices>,
) -> impl IntoElement + use<> {
    let count = samples.len();
    let hit = std::rc::Rc::new(std::cell::Cell::new((0_f32, 0_f32)));
    let layout = hit.clone();
    div()
        .id(("waveform-trace", channel))
        .h_full()
        .flex_1()
        .min_w_0()
        .when_some(interactive.cloned(), |el, svc| {
            el.cursor_crosshair()
                .on_mouse_down(gpui::MouseButton::Left, move |ev, w, cx| {
                    let (start, width) = hit.get();
                    if width > 0.
                        && let Some(index) =
                            sample_at((f32::from(ev.position.x) - start) / width, count)
                    {
                        svc.dispatch(AppCommand::SetAudioSample(Some(index)), Some(w), cx);
                    }
                })
        })
        .child(
            canvas(
                move |bounds, _, _| layout.set((bounds.origin.x.into(), bounds.size.width.into())),
                move |bounds, _, window, _| {
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    if samples.is_empty() || w < 1. || h < 2. {
                        return;
                    }
                    let mut rect = |x, y, width, height, color| {
                        window.paint_quad(fill(
                            Bounds::new(
                                bounds.origin + point(px(x), px(y)),
                                size(px(width), px(height)),
                            ),
                            color,
                        ));
                    };
                    rect(0., h * 0.5 - 0.5, w, 1., colors::border_bright());
                    let y = |amplitude: f32| (1. - amplitude.clamp(-1., 1.)) * 0.5 * (h - 1.);
                    let x_at = |index: usize| index as f32 * w / count as f32;
                    let mut trace = PathBuilder::stroke(px(1.));
                    for run in analyzer_playback::frame::measured_ranges(&gaps, 0..count) {
                        let left = x_at(run.start);
                        let width = x_at(run.end) - left;
                        let columns =
                            waveform_columns(&samples[run.clone()], (width as usize).max(1));
                        let step = width / columns.len() as f32;
                        for (i, (lo, hi)) in columns.enumerate() {
                            let x = (left + i as f32 * step).round();
                            let end = (left + (i + 1) as f32 * step).round().min(w);
                            let center = bounds.origin
                                + point(px((x + end) * 0.5), px(y((lo + hi) * 0.5) + 0.5));
                            if i == 0 {
                                trace.move_to(center);
                            } else {
                                trace.line_to(center);
                            }
                            if lo != hi || run.len() == 1 {
                                rect(x, y(hi), (end - x).max(1.), y(lo) - y(hi) + 1., color);
                            }
                        }
                    }
                    if let Ok(path) = trace.build() {
                        window.paint_path(path, color);
                    }
                    for gap in gaps.iter() {
                        let left = f32::from(bounds.left());
                        super::context::paint_gap(
                            window,
                            left + x_at(gap.start),
                            left + x_at(gap.end),
                            bounds.top().into(),
                            h,
                        );
                    }
                    if let Some(index) = probe
                        && let Some(&v) = samples.get(index)
                    {
                        let x = (sample_center(index, count) * w).min(w - 1.);
                        let center = bounds.origin + point(px(x), px(y(v)));
                        window.paint_quad(fill(
                            Bounds::new(point(center.x, bounds.top()), size(px(1.), px(h))),
                            colors::warning(),
                        ));
                        let marker =
                            Bounds::new(center - point(px(3.), px(3.)), size(px(6.), px(6.)));
                        window.paint_quad(fill(marker, colors::warning()).corner_radii(px(3.)));
                    }
                },
            )
            .size_full(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_waveforms_preserve_extrema_and_the_last_sample() {
        let samples = [0.1, 1., -0.9, -0.5, -0.1];
        assert_eq!(
            waveform_columns(&samples, 2).collect::<Vec<_>>(),
            [(0.1, 1.), (-0.9, -0.1)]
        );
        assert_eq!(waveform_columns(&samples, 1).next(), Some((-0.9, 1.)));
        assert_eq!(
            waveform_columns(&samples, 800).collect::<Vec<_>>(),
            samples.map(|v| (v, v))
        );
        assert!(waveform_columns(&samples, 0).next().is_none());
        assert!(waveform_columns(&[], 800).next().is_none());
        let mut uneven = [0.; 513];
        uneven[512] = 0.75;
        assert_eq!(waveform_columns(&uneven, 512).last(), Some((0., 0.75)));
    }

    #[test]
    fn pcm_probe_reaches_both_ends_and_distinguishes_silence_from_small_values() {
        for n in [1, 513, 960, 1024, 5760] {
            for i in 0..n {
                assert_eq!(sample_at(sample_center(i, n), n), Some(i));
            }
            assert_eq!(sample_at(1., n), Some(n - 1));
            assert_eq!(sample_at(-0.5, n), Some(0));
        }
        assert_eq!(sample_at(0.4, 0), None);
        assert_eq!(sample_at(f32::NAN, 100), None);
        assert_eq!(pcm_level(0.), "0");
        assert_eq!(pcm_level(-1e-60_f64), "-1.000e-60");
        assert_eq!(pcm_level(-0.125), "-0.125000");
        assert_eq!(pcm_level(0.5), "+0.500000");
        assert!(pcm_level(-0.0000001).starts_with("-1.000e"));
    }
}
