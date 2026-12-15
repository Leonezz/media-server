use super::{frame::dbfs, spectrum::peak_frequency};
use crate::{
    components::heading,
    design::colors,
    stores::AppServices,
    widgets::inspector::{group, note, value},
};
use gpui::{
    App, Div, InteractiveElement as _, ParentElement, StatefulInteractiveElement as _, Styled, div,
    px, relative,
};

fn level_width(peak: f32) -> f32 {
    if !peak.is_finite() || peak <= 0. {
        return 0.;
    }
    (1. + 20. * peak.log10() / 96.).clamp(0., 1.)
}

pub(crate) fn measurements(services: &AppServices, cx: &App) -> Div {
    let analysis = match services.engine.read(cx).active_audio_analysis() {
        Some(Ok(a)) if a.sample_rate > 0 && a.samples_per_channel > 0 && !a.channels.is_empty() => {
            a
        }
        Some(Ok(_)) => return group().child(note("Empty or invalid PCM frame")),
        Some(Err(reason)) => {
            return group()
                .child(heading("PCM unavailable"))
                .child(note(reason.to_owned()));
        }
        None => return group().child(note("Decoding samples…")),
    };
    let seconds = analysis.samples_per_channel as f64 / analysis.sample_rate as f64;
    let mut panel = div().w_full().flex().flex_col().flex_none().child(
        group()
            .child(heading("Decoded PCM"))
            .child(value("Sample rate", format!("{} Hz", analysis.sample_rate)))
            .child(value(
                "Samples / ch",
                analysis.samples_per_channel.to_string(),
            ))
            .child(value("Duration", format!("{:.3} ms", seconds * 1000.))),
    );
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let probe = tab.audio_focus.sample.filter(|&n| {
        tab.audio_focus.scope == analyzer_app::AudioScope::Frame
            && tab.audio_focus.plot == analyzer_app::AudioPlot::Waveform
            && store.engine.secondary_tab().is_none()
            && n < analysis.samples_per_channel
    });
    if let Some(n) = probe {
        let offset = n as f64 * 1000. / f64::from(analysis.sample_rate);
        panel = panel.child(
            group()
                .child(heading("Sample probe"))
                .child(value("Index", n.to_string()))
                .child(value("Frame offset", format!("+{offset:.6} ms"))),
        );
    }
    let stage = &tab.stage_data;
    if let analyzer_app::StageDataKind::Audio {
        params,
        av_offset_ms,
        ..
    } = stage
    {
        let mut info = group()
            .child(heading("Encoded frame"))
            .child(value("Codec", params.codec.clone()));
        if let Some(kbps) = params.approx_kbps {
            info = info.child(value("Record rate", format!("≈ {kbps} kbit/s")));
        }
        if let Some(ms) = av_offset_ms {
            info = info
                .child(value("Nearest video", format!("{ms:+} ms")))
                .child(note("Audio PTS minus the nearest video PTS."));
        }
        panel = panel.child(info);
    }
    for (i, ch) in analysis.channels.iter().enumerate() {
        let title = super::frame::channel_name(analysis.channels.len(), i);
        let mut section =
            group()
                .id(("audio-channel-levels", i))
                .role(gpui::Role::Group)
                .aria_label(title.clone())
                .child(heading(title))
                .child(value("Sample peak", format!("{} dBFS", dbfs(ch.peak))))
                .child(
                    div()
                        .w_full()
                        .h(px(5.))
                        .rounded_sm()
                        .bg(colors::border())
                        .overflow_hidden()
                        .child(div().w(relative(level_width(ch.peak))).h_full().bg(
                            if ch.peak >= 1. {
                                colors::warning()
                            } else {
                                colors::audio()
                            },
                        )),
                )
                .child(value("RMS", format!("{} dBFS", dbfs(ch.rms))));
        if let Some(v) = probe.and_then(|n| ch.samples.get(n)) {
            section = section
                .child(value("Signed PCM", super::waveform::pcm_level(*v)))
                .child(value("At probe", format!("{} dBFS", dbfs(v.abs()))));
        }
        section = if ch.peak == 0. && ch.rms == 0. {
            section.child(note("Silent · All decoded samples are zero."))
        } else if let Some(hz) = peak_frequency(&ch.spectrum) {
            section.child(value("Peak frequency", format!("{hz:.1} Hz")))
        } else {
            section.child(note("No AC peak above the display floor."))
        };
        panel = panel.child(section);
    }
    panel.child(group().child(note(
        "Levels are for this frame. Meter range −96 to 0 dBFS.",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn meter_uses_the_declared_range() {
        for (peak, fraction) in [
            (0., 0.),
            (f32::NAN, 0.),
            (1., 1.),
            (1.3, 1.),
            (10_f32.powf(-48. / 20.), 0.5),
        ] {
            assert!((level_width(peak) - fraction).abs() < 1e-5);
        }
    }
}
