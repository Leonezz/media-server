//! Selected-sample evidence. Clock edits and speaker order stay with the
//! playback layer. Spatial regions can contribute to both outputs.
mod spatial;
use analyzer_playback::{
    AudioChannels, AudioOrigin, AudioProbe, AudioRegion, AudioSynthesis, ChannelLayout, Speaker,
};
use codec_aac::{
    decode::{
        LowBandInput, SbrEvidence, WindowInput, WindowSpan,
        usac::{
            ChannelEvidence, CoreEvidence, DecodedFrame, FadeIn, FdEvidence, FdInput,
            LpdBlockEvidence, LpdEvidence, LpdInput, LpdKind, Windowing,
        },
    },
    mpeg4_configuration::{sbr_header::SbrPatches, usac_specific_config::UsacConfig},
};
use spatial::Route;

use crate::{
    aac_evidence::{RenderedPcm, append_windows, input_origins, plot},
    audio::Access,
    errors::AudioIssue,
};

fn current(bits: std::ops::Range<usize>) -> WindowInput {
    WindowInput {
        inputs_back: 0,
        bits,
    }
}

// The post-QMF PCM is not a pointwise sum of the core windows. Record
// the actual filterbank input, including any preceding PVC controls.
fn qmf_sources(
    ch: &ChannelEvidence,
    packet: &SbrEvidence,
) -> (Vec<WindowInput>, Option<(&'static str, &'static str)>) {
    let mut timing = None;
    let mut sources = Vec::with_capacity(2 + usize::from(packet.pvc_overlap.is_some()));
    match &packet.low_band_input {
        LowBandInput::Current => sources.push(current(ch.bits.clone())),
        LowBandInput::StartupSilence => timing = Some("Startup silence"),
        LowBandInput::Delayed(input) => {
            timing = Some(if input.inputs_back == 0 {
                "Embedded pre-roll"
            } else {
                "Previous access unit"
            });
            sources.push(input.clone());
        }
    }
    let timing = timing.map(|input| {
        let core = if matches!(packet.patches, SbrPatches::Harmonic { .. }) {
            sources.push(current(ch.bits.clone()));
            "Harmonic analysis and next frame"
        } else {
            "Held for the next frame"
        };
        (input, core)
    });
    let predecessor = match &ch.core {
        CoreEvidence::Lpd(ac) => ac.input.previous(),
        CoreEvidence::Fd(FdEvidence {
            input: FdInput::Lpd { prior, .. },
            ..
        }) => Some(prior),
        CoreEvidence::Fd(_) => None,
    };
    if (timing.is_none() || matches!(packet.patches, SbrPatches::Harmonic { .. }))
        && let Some(previous) = predecessor
        && !sources.contains(previous)
    {
        sources.push(previous.clone());
    }
    if let Some(overlap) = &packet.pvc_overlap {
        sources.push(overlap.input.clone());
    }
    sources.push(current(packet.bits.clone()));
    (sources, timing)
}

fn fd_measurements(region: &mut AudioRegion, ch: FdEvidence) {
    region.series = vec![
        plot(
            "Quantized coefficients",
            "Spectral line",
            "index",
            ch.quantized.into_iter().map(|v| v as f32).collect(),
        ),
        plot(
            "Reconstructed spectrum",
            "Spectral line",
            "amplitude",
            ch.spectrum,
        ),
        plot("Inverse MDCT", "Transform output", "amplitude", ch.imdct),
        plot("Windowed block", "Window position", "FS", ch.windowed),
    ];
    region.fields = vec![
        ("Window sequence", format!("{:?}", ch.info.window_sequence)),
        ("Window shape", format!("{:?}", ch.info.window_shape)),
        ("Window groups", ch.info.groups().to_string()),
        ("Maximum SFB", ch.info.max_sfb.to_string()),
        ("Global gain", ch.global_gain.to_string()),
    ];

    match ch.input {
        FdInput::Overlap {
            prior: Some(prior), ..
        } => {
            region
                .fields
                .push(("Left window shape", format!("{:?}", prior.left_shape)));
            region
                .series
                .push(plot("Prior overlap", "Core sample", "FS", prior.samples));
        }
        FdInput::Lpd {
            last,
            prior,
            core_pcm,
        } => {
            region.fields.push(("Previous core", lp_name(last).into()));
            region.fields.push((
                "Filter history",
                if prior.inputs_back == 0 {
                    "Embedded pre-roll"
                } else {
                    "Previous access unit"
                }
                .into(),
            ));
            region
                .series
                .push(plot("Transition core PCM", "Core sample", "FS", core_pcm));
        }
        FdInput::Overlap { prior: None, .. } => {}
    }
    match ch.windowing {
        Windowing::StopStart => region.fields.push(("Effective window", "StopStart".into())),
        Windowing::Standard(seq) if seq != ch.info.window_sequence => {
            region.fields.push(("Effective window", format!("{seq:?}")));
        }
        _ => {}
    }
}

fn lp_name(kind: LpdKind) -> &'static str {
    match kind {
        LpdKind::Acelp => "ACELP",
        LpdKind::Tcx => "TCX",
    }
}

fn excitation_plots(
    region: &mut AudioRegion,
    first: usize,
    label: &str,
    raw: Vec<f32>,
    enhanced: Vec<f32>,
) {
    for (name, values) in [
        ("Adaptive and fixed excitation", raw),
        ("Enhanced excitation", enhanced),
    ] {
        let mut series = plot(
            &format!("{label}{name}"),
            "Core sample",
            "amplitude",
            values,
        );
        series.first_index = first;
        region.series.push(series);
    }
}

fn lpd_measurements(region: &mut AudioRegion, ch: LpdEvidence) -> Result<(), AudioIssue> {
    let state = match ch.input.previous() {
        Some(previous) if previous.inputs_back == 0 => "Embedded pre-roll",
        Some(_) => "Previous access unit",
        None => "Initial overlap",
    };
    region.fields = vec![
        ("Filter history", state.into()),
        (
            "Bass post-filter flag",
            if ch.bpf_control_info { "On" } else { "Off" }.into(),
        ),
        ("Core delay", format!("{} samples", ch.core_pcm.len() / 2)),
    ];
    let has_tcx = ch.blocks.iter().any(|block| block.kind() == LpdKind::Tcx);
    let mut offset = 0;
    let mut speech = Vec::new();
    let mut processed = Vec::new();
    let mut schedule = Vec::new();
    for (index, block) in ch.blocks.into_iter().enumerate() {
        let number = index + 1;
        match block {
            LpdBlockEvidence::Acelp {
                excitation,
                enhanced,
            } => {
                let n = excitation.len();
                if n != enhanced.len() {
                    return Err(AudioIssue::InvalidUnit);
                }
                if has_tcx {
                    // Do not concatenate excitation across intervening transforms.
                    schedule.push(format!("ACELP {n}"));
                    excitation_plots(
                        region,
                        offset,
                        &format!("Block {number} · "),
                        excitation,
                        enhanced,
                    );
                } else {
                    speech.extend(excitation);
                    processed.extend(enhanced);
                }
                offset += n;
            }
            LpdBlockEvidence::Tcx { spectrum, gain } => {
                offset += spectrum.len();
                schedule.push(format!("TCX {} lines × {gain:.4}", spectrum.len()));
                region.series.push(plot(
                    &format!("TCX {number} shaped spectrum"),
                    "Spectral line",
                    "coefficient",
                    spectrum,
                ));
            }
        }
    }
    if offset != ch.core_pcm.len() || offset != ch.synthesis.len() {
        return Err(AudioIssue::InvalidUnit);
    }
    let (description, overlap) = if has_tcx {
        region
            .fields
            .push(("LPD blocks and TCX gains", schedule.join(", ")));
        ("LPD synthesis before delay", "Overlap entering LPD")
    } else {
        excitation_plots(region, 0, "", speech, processed);
        ("LP synthesis after de-emphasis", "Overlap entering ACELP")
    };
    region
        .series
        .push(plot(description, "Core sample", "amplitude", ch.synthesis));
    region
        .series
        .push(plot("Delayed core PCM", "Core sample", "FS", ch.core_pcm));
    if let LpdInput::Overlap { prior, samples } = ch.input {
        if prior.is_some() {
            region
                .fields
                .push(("Previous core", "Frequency domain".into()));
        }
        region
            .series
            .push(plot(overlap, "Overlap sample", "amplitude", samples));
    }
    Ok(())
}

/// Active cores and incoming overlap have different meanings. In
/// particular a TCX tail on an FD channel contributes no new TCX bins.
#[derive(Default)]
struct CoreUsage {
    acelp: usize,
    tcx: usize,
    from_acelp: usize,
    from_tcx: usize,
}

impl CoreUsage {
    fn extended(&self, channels: usize, has_packets: bool) -> AudioSynthesis {
        if self.from_tcx + self.from_acelp > 0 {
            AudioSynthesis {
                transform: match (self.from_acelp, self.from_tcx) {
                    (0, n) if n == channels => {
                        "TCX to inverse MDCT transition, spectral band replication and QMF synthesis"
                    }
                    (n, 0) if n == channels => {
                        "ACELP to inverse MDCT transition, spectral band replication and QMF synthesis"
                    }
                    (0, _) => {
                        "Mixed core synthesis including TCX to inverse MDCT transitions, spectral band replication and QMF synthesis"
                    }
                    (_, 0) => {
                        "Mixed core synthesis including ACELP to inverse MDCT transitions, spectral band replication and QMF synthesis"
                    }
                    _ => {
                        "Mixed LPD and inverse MDCT transitions, spectral band replication and QMF synthesis"
                    }
                },
                history: "Switching channels use the preceding delayed half-frame and the current spectrum. QMF sources identify the selected low bands and extension controls.",
            }
        } else if self.tcx + self.acelp > 0 {
            AudioSynthesis {
                transform: match (self.tcx > 0, self.acelp > 0) {
                    (true, true) => {
                        "ACELP and TCX core synthesis, spectral band replication and QMF synthesis"
                    }
                    (true, false) => {
                        "Core synthesis including TCX, spectral band replication and QMF synthesis"
                    }
                    _ => {
                        "Core synthesis including ACELP, spectral band replication and QMF synthesis"
                    }
                },
                history: "Each LPD core uses its own prediction and delayed signal. Predictor and filter state can span earlier inputs. QMF sources identify the selected low bands and extension controls.",
            }
        } else if has_packets {
            AudioSynthesis {
                transform: "Inverse MDCT, overlap-add, spectral band replication and QMF synthesis",
                history: "The core overlap, SBR predictors and QMF filter state can span earlier inputs or embedded pre-roll. Output ranges identify the current extension, the core supplying the low bands when present, and any lookahead used for harmonic transposition.",
            }
        } else {
            AudioSynthesis {
                transform: "Inverse MDCT, overlap-add and QMF upsampling",
                history: "Core overlap and QMF filter state can span earlier inputs or embedded pre-roll. Each LFE output uses the current core without high-band replication.",
            }
        }
    }

    fn native(&self, channels: usize) -> AudioSynthesis {
        if self.from_tcx > 0 {
            AudioSynthesis {
                transform: if self.from_acelp > 0 {
                    "ACELP and TCX to inverse MDCT transitions"
                } else if self.from_tcx == channels {
                    "TCX to inverse MDCT transition"
                } else {
                    "Mixed core synthesis including TCX to inverse MDCT transitions"
                },
                history: "Switching channels join the previous LPD half-frame to the current inverse transform. Each channel identifies its own input.",
            }
        } else if self.from_acelp > 0 && self.from_acelp < channels {
            AudioSynthesis {
                transform: "Mixed core synthesis including ACELP to inverse MDCT transitions",
                history: "Switching channels join delayed speech to the current transform. Other channels retain their own excitation or overlap history. Sources identify each channel's inputs.",
            }
        } else if self.from_acelp > 0 {
            AudioSynthesis {
                transform: "ACELP to inverse MDCT transition and bass post-filter",
                history: "The previous ACELP signal supplies the delayed half-frame and prediction memory. The transition uses the current spectrum and any aliasing correction. The joined signal is measured after filtering.",
            }
        } else if self.tcx > 0 {
            AudioSynthesis {
                transform: if self.acelp > 0 {
                    "Core synthesis including ACELP and TCX"
                } else {
                    "Core synthesis including TCX and transform overlap"
                },
                history: "TCX uses weighted LPC responses and delayed transform overlap. Each channel identifies its own input. Noise and prediction can depend on earlier frames.",
            }
        } else if self.acelp > 0 {
            AudioSynthesis {
                transform: if self.acelp == channels {
                    "ACELP excitation, LP synthesis, de-emphasis and bass post-filter"
                } else {
                    "ACELP synthesis and frequency-domain overlap-add"
                },
                history: "ACELP output is delayed by half a core frame. Sources identify the current element and immediate predecessor or embedded pre-roll. Excitation and filter state can depend on earlier inputs.",
            }
        } else {
            AudioSynthesis {
                transform: "Inverse MDCT, window and overlap-add",
                history: "The prior tail comes from the preceding transform or embedded pre-roll. Element ranges identify the measured blocks. Noise, prediction and window state can depend on earlier inputs.",
            }
        }
    }
}

// Treat the first output samples as one measured gain stage. The raw
// overlap-add terms remain useful only beyond this prefix.
fn after_fade_in(
    spans: &mut Vec<WindowSpan>,
    region: &mut AudioRegion,
    access: &Access<'_>,
) -> Result<(), AudioIssue> {
    if let Some(first) = spans.first() {
        for previous in &first.previous {
            region
                .sources
                .extend(input_origins(access, previous.clone())?);
        }
    }
    for span in spans.iter_mut() {
        span.samples.start = span.samples.start.max(FadeIn::SAMPLES);
    }
    spans.retain(|span| !span.samples.is_empty());
    Ok(())
}

// Keep the control and any contributing pre-roll overlap local to the
// affected interval, including when an FD join has a zero-padded tail.
fn fade_in_regions(
    fade: FadeIn,
    layout: &ChannelLayout,
    control: &[AudioOrigin],
) -> Result<Vec<AudioRegion>, AudioIssue> {
    let channels = layout.len();
    if channels == 0 || fade.input.len() != FadeIn::SAMPLES * channels {
        return Err(AudioIssue::InvalidUnit);
    }
    let mut regions = Vec::with_capacity(channels);
    for channel in 0..channels {
        let prefix = fade
            .input
            .iter()
            .skip(channel)
            .step_by(channels)
            .copied()
            .collect();
        regions.push(AudioRegion {
            sample_codes: None,
            channels: AudioChannels::Output(channel),
            label: format!("Output fade-in · {}", layout.label(channel)),
            samples: 0..FadeIn::SAMPLES,
            sources: control.to_vec(),
            fields: Vec::new(),
            series: vec![plot("Output before fade-in", "Output sample", "FS", prefix)],
        });
    }
    Ok(regions)
}

pub(super) fn build(
    access: &Access<'_>,
    layout: &ChannelLayout,
    config: &UsacConfig,
    decoded: DecodedFrame,
) -> Result<(Vec<f32>, AudioProbe), AudioIssue> {
    let DecodedFrame {
        channels,
        sbr,
        spatial,
        pcm,
        fade_in,
    } = decoded;
    let clock = config.frame_length();
    let rate = config.frequency().hz();
    let extended = clock.has_sbr();
    let rendered = RenderedPcm::try_new(layout, layout, rate, &pcm)?;
    let n = rendered.samples_per_channel();
    let core_samples = clock.core_samples() as usize;
    let core_count = channels.len();
    if core_count != config.core_channels() || n != clock.output_samples() as usize {
        return Err(AudioIssue::InvalidUnit);
    }
    let mut sources = access.origins(0..1)?; // outer independence flag
    let mut fades = Vec::new();
    if let Some(fade) = fade_in {
        let end = fade
            .flag_bit
            .checked_add(1)
            .ok_or(AudioIssue::InvalidUnit)?;
        let control = access.origins(fade.flag_bit..end)?;
        fades = fade_in_regions(fade, layout, &control)?;
        sources.extend(control);
    }
    let mut usage = CoreUsage::default();
    let mut packets = sbr.iter();
    let mut inputs = Vec::new();
    let mut regions = Vec::with_capacity(channels.len());
    let mut windows = Vec::with_capacity(channels.len());
    let routes = spatial::routes(&spatial, core_count, layout.len())?;
    for (route, ch) in routes.into_iter().zip(channels) {
        let (target, speaker) = match route {
            Route::Direct(channel) => (AudioChannels::Output(channel), layout.label(channel)),
            Route::Downmix(pair) => (spatial::shared(pair.first_output), "Downmix".to_owned()),
            Route::UnusedResidual => (
                AudioChannels::Unmapped,
                "Residual · no active bands".to_owned(),
            ),
        };
        let lfe = matches!(route, Route::Direct(i) if matches!(layout.speakers()[i], Speaker::Lfe | Speaker::Lfe2));
        let mut timing = None;
        if extended && lfe {
            inputs.push(vec![current(ch.bits.clone())]);
        } else if extended && !matches!(route, Route::UnusedResidual) {
            let packet = packets
                .next()
                .filter(|p| usize::from(p.channel) == inputs.len())
                .ok_or(AudioIssue::InvalidUnit)?;
            let (mut sources, input) = qmf_sources(&ch, packet);
            timing = input;
            if let Route::Downmix(pair) = route {
                regions.push(spatial::region(access, layout, pair, n, &mut sources)?);
                inputs.push(sources.clone());
            }
            inputs.push(sources);
        }
        let core_name = match &ch.core {
            CoreEvidence::Fd(_) => "FD",
            CoreEvidence::Lpd(ac) => {
                let first = ac.blocks.first().ok_or(AudioIssue::InvalidUnit)?.kind();
                if ac.blocks.iter().any(|b| b.kind() != first) {
                    usage.acelp += 1;
                    usage.tcx += 1;
                    "ACELP + TCX"
                } else {
                    match first {
                        LpdKind::Acelp => usage.acelp += 1,
                        LpdKind::Tcx => usage.tcx += 1,
                    }
                    lp_name(first)
                }
            }
        };
        let mut region = AudioRegion {
            sample_codes: None,
            channels: target,
            label: format!("USAC {core_name} · {speaker}"),
            samples: 0..n,
            sources: access.origins(ch.bits)?,
            fields: Vec::new(),
            series: Vec::new(),
        };
        match ch.core {
            CoreEvidence::Fd(mut fd) => {
                if fd.spectrum.len() != core_samples {
                    return Err(AudioIssue::InvalidUnit);
                }
                match &mut fd.input {
                    FdInput::Overlap {
                        prior,
                        windows: spans,
                    } if !extended => {
                        let Route::Direct(channel) = route else {
                            return Err(AudioIssue::InvalidUnit);
                        };
                        if let Some(prefix) = fades.get_mut(channel) {
                            after_fade_in(spans, prefix, access)?;
                        }
                        append_windows(
                            &mut windows,
                            access,
                            channel,
                            &fd.windowed,
                            prior.as_ref().map_or(&[], |p| p.samples.as_slice()),
                            std::mem::take(spans),
                        )?;
                    }
                    FdInput::Lpd {
                        last,
                        prior,
                        core_pcm,
                    } => {
                        if lfe || core_pcm.len() != core_samples {
                            return Err(AudioIssue::InvalidUnit);
                        }
                        match last {
                            LpdKind::Tcx => usage.from_tcx += 1,
                            LpdKind::Acelp => usage.from_acelp += 1,
                        }
                        region.sources.extend(input_origins(access, prior.clone())?);
                    }
                    FdInput::Overlap { .. } => {}
                }
                fd_measurements(&mut region, fd);
            }
            CoreEvidence::Lpd(ac) => {
                if lfe || ac.core_pcm.len() != core_samples {
                    return Err(AudioIssue::InvalidUnit);
                }
                if let Some(input) = ac.input.previous() {
                    region.sources.extend(input_origins(access, input.clone())?);
                }
                lpd_measurements(&mut region, ac)?;
            }
        }
        if let Some((input, core)) = timing {
            region.fields.push(("QMF input", input.into()));
            region.fields.push(("Current core", core.into()));
        } else if extended && lfe {
            region.fields.push(("QMF input", "LFE core only".into()));
        }
        regions.push(region);
    }
    if packets.next().is_some() {
        return Err(AudioIssue::InvalidUnit);
    }
    let mut fields = vec![("Core channels", core_count.to_string())];
    let (synthesis, outputs) = if extended {
        let has_packets = !sbr.is_empty();
        let origins = |input| input_origins(access, input);
        rendered.append_sbr(&mut regions, sbr, origins, |i| {
            if spatial.iter().any(|p| p.first_output == i) {
                spatial::shared(i)
            } else {
                AudioChannels::Output(i)
            }
        })?;
        let output_start = regions.len();
        rendered.append_pcm(&mut regions, &inputs, origins)?;
        fields.push(("Core samples", core_samples.to_string()));
        fields.push(("Output samples", n.to_string()));
        fields.push(("Sampling rate", format!("{rate} Hz")));
        let synthesis = if spatial.is_empty() {
            usage.extended(core_count, has_packets)
        } else {
            fields.push(("MPEG Surround pairs", spatial.len().to_string()));
            spatial::SYNTHESIS
        };
        (synthesis, &regions[output_start..])
    } else {
        (usage.native(layout.len()), regions.as_slice())
    };
    if !fades.is_empty() {
        // eSBR fades the rendered PCM, not the lower-rate core.
        if outputs.len() != fades.len() {
            return Err(AudioIssue::InvalidUnit);
        }
        for (prefix, output) in fades.iter_mut().zip(outputs) {
            prefix.sources.extend_from_slice(&output.sources);
        }
        regions.extend(fades);
        fields.push((
            "Output fade-in",
            format!("{} samples per channel", FadeIn::SAMPLES),
        ));
    }
    Ok((
        pcm,
        AudioProbe {
            integer_pcm: None,
            title: "USAC",
            fields,
            sources,
            synthesis: Some(synthesis),
            truncated: false,
            regions,
            windows,
        },
    ))
}
