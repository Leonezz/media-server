//! Single-frame amplitude, shared probe and exact per-channel bin values.
use super::*;
use rust_i18n::t;
const SPECTRUM_FLOOR_DB: f32 = -96.;

// A logarithmic scale with a 100 Hz offset keeps DC visible and leaves room
// to compare low notes without letting the first FFT bin dominate the plot.
fn frequency_position(hz: f32, nyquist: f32) -> f32 {
    (hz / 100.).ln_1p() / (nyquist / 100.).ln_1p()
}

fn spectrum_y(magnitude: f32) -> f32 {
    (20. * magnitude.log10() / SPECTRUM_FLOOR_DB).clamp(0., 1.)
}

fn frequency_ticks(
    nyquist: f32,
    width: f32,
    rem: f32,
) -> impl Iterator<Item = (f32, &'static str)> {
    let mut previous = 0.;
    [
        (100., "100"),
        (200., "200"),
        (500., "500"),
        (1000., "1k"),
        (2000., "2k"),
        (5000., "5k"),
        (10000., "10k"),
        (20000., "20k"),
    ]
    .into_iter()
    .filter_map(move |(hz, label)| {
        let x = frequency_position(hz, nyquist) * width;
        if x - previous < 2.6 * rem || width - x < 4.5 * rem {
            return None;
        }
        previous = x;
        Some((x, label))
    })
}

pub(super) fn frequency_axis(nyquist: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let w = f32::from(bounds.size.width);
            let rem = f32::from(window.rem_size());
            let style = window.text_style();
            let mut label = |x, align: f32, text: &str| {
                let line = window.text_system().shape_line(
                    text.to_owned().into(),
                    px(rem * 0.75),
                    &[style.to_run(text.len())],
                    None,
                );
                let origin = bounds.origin + point(px(x) - line.width() * align, px(0.));
                let _ = line.paint(
                    origin,
                    bounds.size.height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            };
            if w >= 6. * rem {
                label(0., 0., "0 Hz");
            }
            for (x, text) in frequency_ticks(nyquist, w, rem) {
                label(x, 0.5, text);
            }
            if w >= 4. * rem {
                label(w, 1., &format!("{nyquist:.0} Hz"));
            }
        },
    )
    .flex_1()
    .min_w_0()
    .h(rems(1.1))
}

// Keep the loudest bin per screen column, including narrow high-frequency
// peaks that would be lost by taking every nth sample on a logarithmic scale.
fn spectrum_columns(spectrum: &Spectrum, width: usize) -> Vec<(usize, f32)> {
    let bins = &spectrum.magnitudes;
    if width == 0 || bins.len() < 2 {
        return Vec::new();
    }
    let nyquist = spectrum.bin_hz * (bins.len() - 1) as f32;
    let mut columns: Vec<(usize, f32)> = Vec::with_capacity(width.min(bins.len()));
    for (i, &mag) in bins.iter().enumerate() {
        let x = (frequency_position(i as f32 * spectrum.bin_hz, nyquist) * (width - 1) as f32)
            .round() as usize;
        if let Some((prev_x, prev_mag)) = columns.last_mut()
            && *prev_x == x
        {
            *prev_mag = prev_mag.max(mag);
        } else {
            columns.push((x, mag));
        }
    }
    columns
}

pub(super) fn peak_frequency(spectrum: &Spectrum) -> Option<f32> {
    let nyquist = spectrum.bin_hz * spectrum.magnitudes.len().saturating_sub(1) as f32;
    spectrum
        .peak_hz
        .filter(|&hz| hz.is_finite() && hz > 0. && hz <= nyquist)
}

// Invert the same scale used to render the spectrum. Read the actual FFT
// bin, not the loudest point in a screen column.
fn bin_at(fraction: f32, bin_hz: f32, last: usize) -> usize {
    let nyquist = bin_hz * last as f32;
    let hz = (fraction.clamp(0., 1.) * (nyquist / 100.).ln_1p()).exp_m1() * 100.;
    ((hz / bin_hz).round() as usize).min(last)
}

/// The shared cursor follows one measured bin across all channels. The
/// interpolated peak for each channel remains a separate estimate.
pub(super) fn dominant(analysis: &analyzer_playback::AudioAnalysis) -> Option<usize> {
    analysis
        .channels
        .iter()
        .filter_map(|ch| strongest_bin(&ch.spectrum))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(bin, _)| bin)
}

pub(super) fn strongest_bin(spectrum: &Spectrum) -> Option<(usize, f32)> {
    spectrum
        .magnitudes
        .iter()
        .copied()
        .enumerate()
        .skip(1)
        .filter(|(_, v)| v.is_finite() && *v >= 10_f32.powf(SPECTRUM_FLOOR_DB / 20.))
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

pub(super) fn spectrum_control(
    services: &AppServices,
    spectrum: &Spectrum,
    bin: Option<usize>,
    fixed: bool,
) -> gpui::Div {
    let hz = spectrum.bin_hz;
    let caption = bin.map_or_else(
        || t!("audio_bin_empty").into_owned(),
        |i| {
            t!("audio_bin", bin = i, label = if fixed {
                    t!("audio_pin")
                } else {
                    t!("audio_follow")
                }, frequency = i as f32 * hz : {:.3})
            .into_owned()
        },
    );
    super::controls::probe_controls(
        services,
        AudioPlot::Spectrum,
        bin,
        spectrum.magnitudes.len(),
        caption,
        t!("audio_resolution", spacing = hz : {:.3}).into_owned(),
    )
}

pub(super) fn spectrum_trace(
    services: &AppServices,
    spectrum: Spectrum,
    peak: Option<f32>,
    color: Hsla,
    bin: Option<usize>,
    channel: usize,
) -> impl IntoElement + use<> {
    let svc = services.clone();
    let hit = std::rc::Rc::new(std::cell::Cell::new((0_f32, 0_f32)));
    let layout = hit.clone();
    let bin_hz = spectrum.bin_hz;
    let last = spectrum.magnitudes.len() - 1;
    div()
        .id(("spectrum-trace", channel))
        .flex_1()
        .min_w_0()
        .h_full()
        .cursor_crosshair()
        .on_mouse_down(gpui::MouseButton::Left, move |ev, w, cx| {
            let (start, width) = hit.get();
            if width > 1. {
                let fraction = (f32::from(ev.position.x) - start) / (width - 1.);
                svc.dispatch(
                    AppCommand::SetSpectrumBin(Some(bin_at(fraction, bin_hz, last))),
                    Some(w),
                    cx,
                );
            }
        })
        .child(
            canvas(
                move |bounds, _, _| layout.set((bounds.origin.x.into(), bounds.size.width.into())),
                move |bounds, _, window, _| {
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    let rem = f32::from(window.rem_size());
                    if w < 2. || h <= rem {
                        return;
                    }
                    let nyquist = spectrum.bin_hz * (spectrum.magnitudes.len() - 1) as f32;
                    let origin = bounds.origin + point(px(0.), px(rem * 0.5));
                    let h = h - rem;
                    for (x, _) in frequency_ticks(nyquist, w, rem) {
                        window.paint_quad(fill(
                            Bounds::new(origin + point(px(x), px(0.)), size(px(1.), px(h))),
                            colors::border(),
                        ));
                    }
                    for fraction in [0., 0.5, 1.] {
                        window.paint_quad(fill(
                            Bounds::new(
                                origin + point(px(0.), px(h * fraction)),
                                size(px(w), px(1.)),
                            ),
                            colors::border_bright(),
                        ));
                    }
                    let mut trace = PathBuilder::stroke(px(1.5));
                    let mut area = PathBuilder::fill();
                    area.move_to(origin + point(px(0.), px(h)));
                    for (x, magnitude) in spectrum_columns(&spectrum, w as usize) {
                        let pos = origin + point(px(x as f32), px(h * spectrum_y(magnitude)));
                        if x == 0 {
                            trace.move_to(pos);
                        } else {
                            trace.line_to(pos);
                        }
                        area.line_to(pos);
                    }
                    area.line_to(origin + point(px(w - 1.), px(h)));
                    area.close();
                    if let Ok(path) = area.build() {
                        window.paint_path(path, color.opacity(0.2));
                    }
                    if let Ok(path) = trace.build() {
                        window.paint_path(path, color);
                    }
                    if let Some(hz) = peak {
                        let x = frequency_position(hz, nyquist) * (w - 1.);
                        window.paint_quad(fill(
                            Bounds::new(origin + point(px(x), px(0.)), size(px(1.), px(h))),
                            color.opacity(0.7),
                        ));
                    }
                    if let Some(i) = bin
                        && let Some(&mag) = spectrum.magnitudes.get(i)
                    {
                        let x = frequency_position(bin_hz * i as f32, nyquist) * (w - 1.);
                        let y = h * spectrum_y(mag);
                        let ink = colors::warning();
                        window.paint_quad(fill(
                            Bounds::new(origin + point(px(x), px(0.)), size(px(1.5), px(h))),
                            ink,
                        ));
                        window.paint_quad(fill(
                            Bounds::new(origin + point(px(0.), px(y)), size(px(w), px(1.))),
                            ink.opacity(0.45),
                        ));
                        window.paint_quad(
                            fill(
                                Bounds::centered_at(
                                    origin + point(px(x), px(y)),
                                    size(px(7.), px(7.)),
                                ),
                                ink,
                            )
                            .corner_radii(px(4.)),
                        );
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
    fn picking_a_frequency_round_trips_every_bin_including_dc_and_nyquist() {
        let hz = 48000. / 1024.;
        for i in 0..=512 {
            assert_eq!(
                bin_at(frequency_position(i as f32 * hz, 24000.), hz, 512),
                i
            );
        }
        assert_eq!(bin_at(-0.5, hz, 512), 0);
        assert_eq!(bin_at(2., hz, 512), 512);
        assert_eq!(bin_at(frequency_position(140.625, 24000.), hz, 512), 3);
    }
    #[test]
    fn spectrum_axes_span_dc_through_nyquist_and_use_a_fixed_dbfs_scale() {
        let nyquist = 24_000.;
        assert_eq!(frequency_position(0., nyquist), 0.);
        assert_eq!(frequency_position(nyquist, nyquist), 1.);
        let octave = |hz| frequency_position(hz * 2., nyquist) - frequency_position(hz, nyquist);
        assert!(octave(220.) > 0.08 && octave(440.) > 0.08);
        assert_eq!(spectrum_y(1.), 0.);
        assert_eq!(spectrum_y(2.), 0.);
        assert!((spectrum_y(10_f32.powf(-48. / 20.)) - 0.5).abs() < 1e-5);
        assert_eq!(spectrum_y(0.), 1.);
        assert_eq!(spectrum_y(1e-8), 1.);
    }

    #[test]
    fn frequency_labels_leave_space_for_the_endpoints_when_resized() {
        let ticks = frequency_ticks(22_050., 690., 16.).collect::<Vec<_>>();
        assert!(ticks.iter().any(|&(_, label)| label == "100"));
        assert!(ticks.iter().any(|&(_, label)| label == "1k"));
        assert!(ticks.iter().any(|&(_, label)| label == "10k"));
        assert!(ticks.windows(2).all(|p| p[1].0 - p[0].0 > 40.));
        assert!(ticks.last().unwrap().0 < 690. - 70.);
        assert!(frequency_ticks(4_000., 100., 16.).next().is_none());
    }

    #[test]
    fn narrow_spectra_keep_high_frequency_peaks_without_guessing_a_tone() {
        let mut spectrum = Spectrum {
            bin_hz: 46.875,
            magnitudes: vec![0.; 513],
            peak_hz: None,
        };
        assert_eq!(peak_frequency(&spectrum), None);
        spectrum.magnitudes[0] = 0.25;
        assert_eq!(peak_frequency(&spectrum), None);
        spectrum.magnitudes[511] = 0.8;
        spectrum.peak_hz = Some(511. * spectrum.bin_hz);
        assert_eq!(peak_frequency(&spectrum), spectrum.peak_hz);
        let columns = spectrum_columns(&spectrum, 40);
        assert_eq!(columns.first(), Some(&(0, 0.25)));
        assert_eq!(columns.last(), Some(&(39, 0.8)));
        assert!(columns.windows(2).all(|p| p[0].0 < p[1].0));
        assert!(spectrum_columns(&spectrum, 0).is_empty());
        for invalid in [0., -1., f32::NAN, 24_001.] {
            spectrum.peak_hz = Some(invalid);
            assert_eq!(peak_frequency(&spectrum), None);
        }
    }
}
