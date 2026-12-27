//! SILK's predictor evolves in 5 ms subframes. CELT's transform spans a
//! complete coded frame. Their entropy costs share a coder in Hybrid mode.
use std::ops::Range;

use analyzer_playback::{
    AudioChannels, AudioOrigin, AudioProbe, AudioRegion, AudioSeries, AudioSharing, AudioSynthesis,
};
use codec_opus::{
    decode::{
        CeltBand, CeltTrace, DecodedPacket, Decoder, Entropy, SilkFrameTrace, SilkSignal,
        TransitionPosition,
    },
    head::{ChannelMapEntry, OpusChannelMapping},
};

use crate::{audio::Access, errors::AudioIssue};

fn series(
    label: impl Into<String>,
    axis: &'static str,
    unit: &'static str,
    values: impl Iterator<Item = f32>,
) -> AudioSeries {
    AudioSeries {
        label: label.into(),
        axis,
        unit,
        first_index: 0,
        values: values.collect(),
    }
}

fn flag(b: bool) -> f32 {
    u8::from(b).into()
}

fn entropy(e: Entropy) -> Vec<(&'static str, String)> {
    vec![
        ("Coded bytes", e.bytes.to_string()),
        ("Range symbols", e.symbols.to_string()),
        ("Raw bits", e.raw_bits.to_string()),
        ("Entropy cost", format!("{} bits", e.bits_q3 as f32 / 8.)),
        ("Range", format!("0x{:08x}", e.range)),
    ]
}

fn silk(
    frame: &SilkFrameTrace,
    rate: u32,
    component: &str,
    channels: &AudioChannels,
    interval: Range<usize>,
    sources: &[AudioOrigin],
    regions: &mut Vec<AudioRegion>,
) {
    let signal = match frame.signal {
        SilkSignal::Inactive => "Inactive",
        SilkSignal::Voiced => "Voiced",
        SilkSignal::Unvoiced => "Unvoiced",
    };
    let mut fields = vec![
        ("LP sampling rate", format!("{rate} Hz")),
        ("Voice activity", frame.vad.to_string()),
        ("Signal", signal.into()),
        ("NLSF stage 1", frame.nlsf_stage1.to_string()),
        (
            "NLSF interpolation",
            format!("{}/4", frame.interpolation_q2),
        ),
        (
            "Quantization offset",
            if frame.high_offset { "High" } else { "Low" }.into(),
        ),
        ("Excitation seed", frame.seed.to_string()),
        ("Shell rate level", frame.rate_level.to_string()),
        (
            "Entropy cost",
            format!("{} bits", frame.bits_q3.len() as f32 / 8.),
        ),
    ];
    if let Some(weights) = frame.stereo_weights_q13 {
        fields.extend([
            (
                "Stereo predictors",
                format!(
                    "{:.4}, {:.4}",
                    f32::from(weights[0]) / 8192.,
                    f32::from(weights[1]) / 8192.
                ),
            ),
            ("Mid only", frame.mid_only.to_string()),
        ]);
    }
    if let Some(p) = frame.periodicity {
        fields.push(("Periodicity", p.to_string()));
    }
    if let Some(scale) = frame.ltp_scale_q14 {
        fields.push(("LTP scale", (f32::from(scale) / 16384.).to_string()));
    }
    let mut plots = vec![
        series(
            "Line spectral frequencies",
            "NLSF",
            "Hz",
            frame
                .nlsf_q15
                .iter()
                .map(|&x| f32::from(x) * rate as f32 / 65536.),
        ),
        series(
            "NLSF residual",
            "NLSF",
            "index",
            frame.nlsf_residual.iter().map(|&x| x.into()),
        ),
        series(
            "Shell pulses",
            "16-sample shell",
            "pulses",
            frame.shell_pulses.iter().map(|&x| x.into()),
        ),
        series(
            "Shell extra bits",
            "16-sample shell",
            "bits",
            frame.shell_extra_bits.iter().map(|&x| x.into()),
        ),
        series(
            "Gain",
            "Subframe",
            "×",
            frame.subframes.iter().map(|s| s.gain_q16 as f32 / 65536.),
        ),
    ];
    if frame.signal == SilkSignal::Voiced {
        plots.push(series(
            "Pitch",
            "Subframe",
            "Hz",
            frame
                .subframes
                .iter()
                .filter_map(|s| s.pitch_lag.map(|lag| rate as f32 / f32::from(lag))),
        ));
    }
    let label = format!("SILK {component} · {}", frame.index);
    if frame.lbrr {
        // This payload describes a previous interval. Its carrier is the
        // current frame, never treat its pulses as current PCM subframes.
        fields.push(("Redundancy", "Previous audio carried by this frame".into()));
        plots.push(series(
            "Redundant pulses",
            "LP sample",
            "pulses",
            frame
                .subframes
                .iter()
                .flat_map(|s| s.pulses.iter().copied().map(f32::from)),
        ));
        regions.push(AudioRegion {
            channels: channels.clone(),
            label: format!("{label} · LBRR"),
            samples: interval,
            sources: sources.to_vec(),
            fields,
            series: plots,
        });
        return;
    }
    let first = interval.start + usize::from(frame.index) * frame.subframes.len() * 240;
    regions.push(AudioRegion {
        channels: channels.clone(),
        label: label.clone(),
        samples: first..first + frame.subframes.len() * 240,
        sources: sources.to_vec(),
        fields,
        series: plots,
    });
    for (i, s) in frame.subframes.iter().enumerate() {
        let at = first + i * 240;
        let mut fields = vec![
            ("Gain index", s.log_gain.to_string()),
            ("Linear gain", (s.gain_q16 as f32 / 65536.).to_string()),
            ("LPC order", s.lpc_q12.len().to_string()),
        ];
        let mut plots = vec![
            series(
                "Shell output",
                "LP sample",
                "pulses",
                s.pulses.iter().copied().map(f32::from),
            ),
            series(
                "Excitation",
                "LP sample",
                "×",
                s.excitation_q23.iter().map(|&x| x as f32 / 8_388_608.),
            ),
            AudioSeries {
                first_index: 1,
                ..series(
                    "LPC coefficients",
                    "Prediction lag",
                    "×",
                    s.lpc_q12.iter().map(|&x| f32::from(x) / 4096.),
                )
            },
        ];
        if let Some(lag) = s.pitch_lag {
            fields.push((
                "Pitch lag",
                format!("{lag} samples · {:.1} Hz", rate as f32 / f32::from(lag)),
            ));
            if let Some(taps) = s.ltp_q7 {
                plots.push(AudioSeries {
                    first_index: usize::from(lag.saturating_sub(2)),
                    ..series(
                        "LTP coefficients",
                        "Pitch lag",
                        "×",
                        taps.into_iter().map(|x| f32::from(x) / 128.),
                    )
                });
            }
        }
        regions.push(AudioRegion {
            channels: channels.clone(),
            label: format!("{label} · Subframe {i}"),
            samples: at..at + 240,
            fields,
            sources: sources.to_vec(),
            series: plots,
        });
    }
}

/// The entropy stream and SILK mid/side data feed the whole stream.
/// CELT can additionally expose independent energy curves for its left
/// and right components before the header's output mapping.
struct Routing {
    common: AudioChannels,
    components: Option<[AudioChannels; 2]>,
}

impl Routing {
    fn new(decoder: &Decoder, stream: usize) -> Self {
        let coupled = decoder.is_coupled(stream);
        let projection = matches!(
            decoder.head().channel_mapping,
            OpusChannelMapping::Family3ProjectionAmbisonics { .. }
        );
        let route = |component: Option<usize>| {
            let reason = if projection {
                AudioSharing::Projection
            } else if component.is_none() && coupled {
                AudioSharing::CoupledStream
            } else {
                AudioSharing::ChannelMapping
            };
            AudioChannels::routed(decoder.stream_outputs(stream, component), reason)
        };
        Self {
            common: route(None),
            components: coupled.then(|| [route(Some(0)), route(Some(1))]),
        }
    }
}

fn celt(
    label: String,
    routing: &Routing,
    trace: &CeltTrace,
    samples: Range<usize>,
    sources: Vec<AudioOrigin>,
) -> Vec<AudioRegion> {
    let mut components = Vec::new();
    let mut fields = vec![
        ("Silence", trace.silence.to_string()),
        ("Transient", trace.transient.to_string()),
        ("Intra energy", trace.intra.to_string()),
        ("Coded bands", trace.coded_bands.to_string()),
        ("Spread", trace.spread.to_string()),
        ("Allocation trim", trace.trim.to_string()),
        ("Anti-collapse", trace.anti_collapse.to_string()),
    ];
    if let Some(start) = trace.intensity_start {
        fields.push(("Intensity start band", start.to_string()));
        fields.push(("Dual stereo", trace.dual_stereo.to_string()));
    }
    if let Some(filter) = trace.post_filter {
        fields.push((
            "Comb filter",
            format!(
                "{} samples · gain {} · tapset {}",
                filter.period, filter.gain, filter.tapset
            ),
        ));
    }
    let mut plots = Vec::new();
    if let Some(first) = trace.bands.first() {
        let band = |name: &str, unit, f: fn(&CeltBand) -> f32| AudioSeries {
            first_index: usize::from(first.index),
            ..series(name, "Energy band", unit, trace.bands.iter().map(f))
        };
        for channel in 0..first.energy_log2.len() {
            let channel_plot = |name: &str, unit, f: fn(&CeltBand, usize) -> f32| AudioSeries {
                first_index: usize::from(first.index),
                ..series(
                    format!("{name} · Ch {}", channel + 1),
                    "Energy band",
                    unit,
                    trace.bands.iter().map(|b| f(b, channel)),
                )
            };
            let energy = [
                channel_plot("Reconstructed energy", "log₂", |b, i| b.energy_log2[i]),
                channel_plot("Coarse energy", "log₂", |b, i| b.coarse_log2[i]),
                channel_plot("Energy residual", "index", |b, i| b.residuals[i].into()),
                channel_plot("Block occupancy", "mask", |b, i| b.collapse_masks[i].into()),
            ];
            if let Some(pair) = &routing.components
                && first.energy_log2.len() == pair.len()
            {
                components.push(AudioRegion {
                    channels: pair[channel].clone(),
                    label: format!("{label} · Ch {}", channel + 1),
                    samples: samples.clone(),
                    sources: sources.clone(),
                    fields: Vec::new(),
                    series: energy.into(),
                });
            } else {
                // Mono upmix and stereo downmix have no one-to-one assignment.
                plots.extend(energy);
            }
        }
        plots.extend([
            band("Lower edge", "Hz", |b| b.start_hz.into()),
            band("Upper edge", "Hz", |b| b.end_hz.into()),
            band("Time-frequency change", "steps", |b| b.tf_change.into()),
            band("Dynamic allocation", "bits", |b| {
                f32::from(b.boost_eighths) / 8.
            }),
            band("Shape allocation", "bits", |b| {
                f32::from(b.shape_eighths) / 8.
            }),
            band("Shape cost", "bits", |b| b.shape_bits_q3.len() as f32 / 8.),
            band("Fine energy", "bits", |b| b.fine_bits.into()),
            band("Final refinement", "flag", |b| flag(b.finalized)),
            band("PVQ pulses", "pulses", |b| b.pulses.into()),
            band("PVQ partitions", "count", |b| b.partitions.len() as f32),
        ]);
        if trace.bands.iter().any(|b| b.theta_q14.is_some()) {
            plots.push(band("Stereo inversion", "flag", |b| flag(b.inverted)));
            plots.push(series(
                "Stereo band",
                "Stereo split",
                "index",
                trace
                    .bands
                    .iter()
                    .filter_map(|b| b.theta_q14.map(|_| b.index.into())),
            ));
            plots.push(series(
                "Stereo angle",
                "Stereo split",
                "°",
                trace
                    .bands
                    .iter()
                    .filter_map(|b| b.theta_q14.map(|theta| f32::from(theta) * 90. / 16384.)),
            ));
        }
        let leaves = || {
            trace
                .bands
                .iter()
                .flat_map(|b| b.partitions.iter().map(move |p| (b.index, p)))
        };
        if leaves().next().is_some() {
            plots.extend([
                series(
                    "Band",
                    "PVQ partition",
                    "index",
                    leaves().map(|(i, _)| i.into()),
                ),
                series(
                    "Component",
                    "PVQ partition",
                    "index",
                    leaves().map(|(_, p)| p.component.into()),
                ),
                series(
                    "Dimensions",
                    "PVQ partition",
                    "lines",
                    leaves().map(|(_, p)| p.dimensions.into()),
                ),
                series(
                    "Pulse count",
                    "PVQ partition",
                    "pulses",
                    leaves().map(|(_, p)| p.pulses.into()),
                ),
                series(
                    "Signed pulse vector",
                    "PVQ dimension",
                    "pulses",
                    leaves().flat_map(|(_, p)| p.vector.iter().copied().map(f32::from)),
                ),
            ]);
        }
    }
    components.insert(
        0,
        AudioRegion {
            channels: routing.common.clone(),
            label,
            samples,
            sources,
            fields,
            series: plots,
        },
    );
    components
}

pub(super) fn build(
    access: &Access<'_>,
    decoder: &Decoder,
    packet: &DecodedPacket,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<AudioProbe, AudioIssue> {
    let head = decoder.head();
    let mut fields = vec![
        ("Mapping family", head.channel_mapping.family().to_string()),
        (
            "Coded streams",
            head.channel_mapping.stream_count().to_string(),
        ),
        ("Output channels", head.output_channel_count.to_string()),
        ("Pre-skip", format!("{} samples", head.pre_skip)),
        (
            "Output gain",
            format!("{:.2} dB", f32::from(head.output_gain.raw()) / 256.),
        ),
        ("Final range", format!("0x{:08x}", packet.final_range)),
    ];
    match &head.channel_mapping {
        OpusChannelMapping::Family1Vorbis { mapping, .. }
        | OpusChannelMapping::Family2Ambisonics { mapping, .. }
        | OpusChannelMapping::Family255Discrete { mapping, .. } => {
            fields.push((
                "Output routing",
                mapping
                    .iter()
                    .map(|ch| match ch {
                        ChannelMapEntry::Silence => "Silence".into(),
                        ChannelMapEntry::DecodedChannel(i) => i.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }
        OpusChannelMapping::Family3ProjectionAmbisonics {
            layout,
            stream_count,
            coupled_count,
            ..
        } => {
            fields.push(("Ambisonic order", layout.order.to_string()));
            fields.push((
                "Projection",
                format!(
                    "{} × {}",
                    head.output_channel_count,
                    usize::from(stream_count.get()) + usize::from(*coupled_count)
                ),
            ));
        }
        OpusChannelMapping::Family0 => {}
        OpusChannelMapping::Unknown { .. } => {
            return Err(AudioIssue::Unsupported("Unassigned Opus channel mapping"));
        }
    }
    let mut regions = Vec::new();
    let mut sources = Vec::new();
    if packet.omitted_frames > 0 {
        fields.push((
            "Additional frames in syntax tree",
            packet.omitted_frames.to_string(),
        ));
    }
    for f in &packet.frames {
        crate::audio::check(cancelled)?;
        if f.index == 0 {
            sources.extend(access.origins(f.toc_offset * 8..(f.toc_offset + 1) * 8)?);
        }
        let routing = Routing::new(decoder, f.stream);
        let label = format!("Stream {} · Frame {}", f.stream, f.index);
        let mut details = vec![
            ("Mode", f.toc.mode().to_string()),
            ("Bandwidth", f.toc.bandwidth().short_name().into()),
            ("TOC configuration", f.toc.config.index().to_string()),
            (
                "Frame duration",
                format!("{} µs", f.toc.frame_duration().as_micros()),
            ),
            ("Coded channels", f.toc.channels().to_string()),
            ("Stream output", f.output_channels.to_string()),
        ];
        details.extend(entropy(f.entropy));
        let end = f.bytes.start + f.entropy.bytes;
        let main = access.origins(f.bytes.start * 8..end * 8)?;
        regions.push(AudioRegion {
            channels: routing.common.clone(),
            label: label.clone(),
            samples: f.samples.clone(),
            sources: main.clone(),
            fields: details,
            series: vec![],
        });
        if let Some(low) = &f.silk {
            for frame in &low.frames {
                let component = match (f.toc.channels().get(), frame.channel) {
                    (1, _) => "Mono",
                    (_, 0) => "Mid",
                    _ => "Side",
                };
                silk(
                    frame,
                    low.rate_hz,
                    &format!("{} · {component}", f.stream),
                    &routing.common,
                    f.samples.clone(),
                    &main,
                    &mut regions,
                );
            }
        }
        if let Some(high) = &f.celt {
            regions.extend(celt(
                format!("CELT · {label}"),
                &routing,
                high,
                f.samples.clone(),
                main,
            ));
        }
        if let Some(t) = &f.transition {
            let (interval, position) = match t.position {
                TransitionPosition::Beginning => {
                    (f.samples.start..f.samples.start + 240, "Beginning")
                }
                TransitionPosition::End => (f.samples.end - 120..f.samples.end, "End"),
            };
            let mut transition = celt(
                format!("CELT · Transition · {label}"),
                &routing,
                &t.celt,
                interval,
                access.origins(end * 8..f.bytes.end * 8)?,
            );
            let common = &mut transition[0];
            common.fields.push(("Redundancy", position.into()));
            common.fields.extend(entropy(t.entropy));
            regions.extend(transition);
        }
    }
    if packet.missing.len() > super::MAX_FRAME_DETAILS {
        fields.push((
            "Additional missing frames",
            (packet.missing.len() - super::MAX_FRAME_DETAILS).to_string(),
        ));
    }
    for gap in packet.missing.iter().take(super::MAX_FRAME_DETAILS) {
        crate::audio::check(cancelled)?;
        if gap.index == 0 {
            sources.extend(access.origins(gap.toc_offset * 8..(gap.toc_offset + 1) * 8)?);
        }
        regions.push(AudioRegion {
            channels: Routing::new(decoder, gap.stream).common,
            label: format!(
                "Stream {} · Frame {} · No coded audio",
                gap.stream, gap.index
            ),
            samples: gap.samples.clone(),
            sources: if gap.bytes.is_empty() {
                access.origins(gap.toc_offset * 8..(gap.toc_offset + 1) * 8)?
            } else {
                access.origins(gap.bytes.start * 8..gap.bytes.end * 8)?
            },
            fields: vec![
                ("Coverage", "DTX or loss · no measured samples".into()),
                ("Affects output", gap.affects_output.to_string()),
            ],
            series: Vec::new(),
        });
    }
    Ok(AudioProbe {
        title: "Opus",
        truncated: packet.omitted_frames > 0 || packet.missing.len() > super::MAX_FRAME_DETAILS,
        windows: Vec::new(),
        synthesis: Some(AudioSynthesis {
            transform: "SILK prediction and/or CELT inverse MDCT according to the frame mode",
            history: "Predictor, overlap and transition state can depend on earlier frames of this stream. Lost frames reset its history.",
        }),
        fields,
        regions,
        sources,
    })
}
