//! The channel stream carries coefficients in window-group order. Keep the
//! band index separate from the deinterleaved bin and the PCM sample index.
use analyzer_playback::{
    AudioChannels, AudioOrigin, AudioProbe, AudioRegion, AudioSeries, AudioSharing, AudioSynthesis,
    AudioTerm, AudioWindow, AudioWindowKind, AudioWindowValues, ChannelLayout, Speaker,
};
use codec_aac::{
    decode::{
        AdtsBlock, BandEvidence, ChannelEvidence, CouplingPoint, DecodedFrame, OutputProfile,
        SbrHeaderSource, SpatialReconstruction, StereoBand, WindowInput, WindowSequence,
        spatial::{SmoothMode, SpatialFrame},
    },
    raw_data_block::{AacCoreConfig, MsMask, RawDataBlockPrefix},
};

use crate::{audio::Access, errors::AudioIssue};

pub(super) fn layout(config: AacCoreConfig, output: usize) -> Result<ChannelLayout, AudioIssue> {
    use codec_aac::raw_data_block::Speaker as Position;

    if config.channels() == 1 && output == 2 {
        // Mono SBR can warm both output filters before PS is signalled.
        return Ok(ChannelLayout::stereo());
    }
    if config.channels() != output {
        return Err(AudioIssue::Configuration);
    }
    if config.speakers() == [Position::FrontCenter] {
        return Ok(ChannelLayout::mono());
    }
    let speakers: Vec<_> = config
        .speakers()
        .iter()
        .map(|speaker| match speaker {
            Position::FrontLeft => Speaker::FrontLeft,
            Position::FrontRight => Speaker::FrontRight,
            Position::FrontCenter => Speaker::FrontCenter,
            Position::Lfe => Speaker::Lfe,
            Position::BackLeft => Speaker::BackLeft,
            Position::BackRight => Speaker::BackRight,
            Position::FrontLeftOfCenter => Speaker::FrontLeftOfCenter,
            Position::FrontRightOfCenter => Speaker::FrontRightOfCenter,
            Position::BackCenter => Speaker::BackCenter,
            Position::SideLeft => Speaker::SideLeft,
            Position::SideRight => Speaker::SideRight,
            Position::TopCenter => Speaker::TopCenter,
            Position::TopFrontLeft => Speaker::TopFrontLeft,
            Position::TopFrontCenter => Speaker::TopFrontCenter,
            Position::TopFrontRight => Speaker::TopFrontRight,
            Position::TopBackLeft => Speaker::TopBackLeft,
            Position::TopBackCenter => Speaker::TopBackCenter,
            Position::TopBackRight => Speaker::TopBackRight,
            Position::Lfe2 => Speaker::Lfe2,
            Position::TopSideLeft => Speaker::TopSideLeft,
            Position::TopSideRight => Speaker::TopSideRight,
            Position::BottomFrontCenter => Speaker::BottomFrontCenter,
            Position::BottomFrontLeft => Speaker::BottomFrontLeft,
            Position::BottomFrontRight => Speaker::BottomFrontRight,
        })
        .collect();
    Ok(ChannelLayout::new(speakers))
}

fn plot(label: &str, axis: &'static str, unit: &'static str, values: Vec<f32>) -> AudioSeries {
    AudioSeries {
        label: label.into(),
        axis,
        first_index: 0,
        unit,
        values,
    }
}

fn channel_tool_fields(ch: &ChannelEvidence, fields: &mut Vec<(&'static str, String)>) {
    if let Some(p) = ch.prediction.main() {
        fields.push((
            "Prediction mask length",
            p.prediction_used.len().to_string(),
        ));
        if let Some(group) = p.predictor_reset_group_number {
            fields.push(("Predictor reset group", group.number().to_string()));
        }
    } else if let Some(p) = ch.prediction.long_term() {
        fields.push(("LTP lag (samples)", p.ltp_lag.samples().to_string()));
        fields.push(("LTP gain index", p.ltp_coef.index().to_string()));
        fields.push(("LTP gain", p.ltp_coef.gain().to_string()));
        fields.push(("Prediction mask length", p.ltp_long_used.len().to_string()));
    }
    if let Some(control) = &ch.gain_control {
        let changes = control
            .bands
            .iter()
            .flat_map(|band| &band.windows)
            .map(|window| window.adjustments.len())
            .sum::<usize>();
        fields.push(("SSR controlled bands", control.bands.len().to_string()));
        fields.push(("SSR gain changes", changes.to_string()));
    }
}

fn spectra(ch: &ChannelEvidence) -> Vec<AudioSeries> {
    let bands = &ch.bands;
    let band = |label: &str, unit, f: fn(&BandEvidence) -> f32| {
        plot(label, "Window / band", unit, bands.iter().map(f).collect())
    };
    let mut series = vec![
        band("Spectral energy", "Σx²", |b| b.energy),
        band("Scalefactor / noise / intensity index", "index", |b| {
            b.scalefactor.into()
        }),
        band("Gain", "×", |b| b.gain),
        band("Codebook", "index", |b| b.codebook.into()),
        band("Scale bits", "bits", |b| b.scale_bits.len() as f32),
        band("Spectral bits", "bits", |b| b.bits.len() as f32),
        band("Scalefactor band", "band", |b| b.band.into()),
        band("First spectral line", "line", |b| b.lines.start as f32),
        band("Spectral lines", "lines", |b| b.lines.len() as f32),
    ];
    // Display transmitted flags. Noise and intensity stereo can change
    // which lines actually use the estimate during reconstruction.
    let mask = ch
        .prediction
        .main()
        .map(|p| &p.prediction_used)
        .or_else(|| ch.prediction.long_term().map(|p| &p.ltp_long_used));
    if let Some(mask) = mask.filter(|flags| !flags.is_empty()) {
        series.push(plot(
            "Signalled prediction mask",
            "Scalefactor band",
            "flag",
            mask.iter().map(|&v| f32::from(v)).collect(),
        ));
    }
    if ch.window_sequence == WindowSequence::EightShort {
        series.push(band("Short window", "index", |b| b.window.into()));
    }
    if ch.ms_mask_present != MsMask::None {
        series.push(band("Mid/side stereo", "flag", |b| {
            u8::from(b.stereo == StereoBand::MidSide).into()
        }));
    }
    if bands.iter().any(|b| b.stereo == StereoBand::Intensity) {
        series.push(band("Intensity stereo", "flag", |b| {
            u8::from(b.stereo == StereoBand::Intensity).into()
        }));
    }
    if bands
        .iter()
        .any(|b| b.stereo == StereoBand::CorrelatedNoise)
    {
        series.push(band("Correlated noise substitution", "flag", |b| {
            u8::from(b.stereo == StereoBand::CorrelatedNoise).into()
        }));
    }
    if bands.iter().any(|b| b.noise) {
        series.push(band("Perceptual noise substitution", "flag", |b| {
            u8::from(b.noise).into()
        }));
    }
    series
}

pub(super) fn adts(
    access: &Access<'_>,
    blocks: Vec<AdtsBlock>,
    layout: &ChannelLayout,
    rate: u32,
    config: AacCoreConfig,
) -> Result<(Vec<f32>, AudioProbe), AudioIssue> {
    let offset = access
        .frame
        .payload_range
        .start
        .checked_sub(access.frame.byte_range.start)
        .ok_or(AudioIssue::InvalidUnit)?;
    let count = blocks.len();
    let total = blocks.last().ok_or(AudioIssue::InvalidUnit)?.samples.end;
    let mut samples = if count > 1 {
        Vec::with_capacity(total * layout.len())
    } else {
        Vec::new()
    };
    let mut probe: Option<AudioProbe> = None;
    for (index, block) in blocks.into_iter().enumerate() {
        let first = block
            .bytes
            .start
            .checked_sub(offset)
            .ok_or(AudioIssue::InvalidUnit)?;
        let bytes = first..first + block.bytes.len();
        let (pcm, mut part) = build(access, block.frame, layout, rate, config, bytes)?;
        if count == 1 {
            return Ok((pcm, part));
        }
        for region in &mut part.regions {
            region.label = format!("Block {index} · {}", region.label);
            region.samples.start += block.samples.start;
            region.samples.end += block.samples.start;
        }
        for window in &mut part.windows {
            window.first_sample += block.samples.start;
        }
        if let Some(probe) = &mut probe {
            probe.windows.extend(part.windows);
            probe.regions.extend(part.regions);
            probe.sources.extend(part.sources);
        } else {
            part.fields.push(("Raw data blocks", count.to_string()));
            probe = Some(part);
        }
        samples.extend(pcm);
    }
    Ok((samples, probe.ok_or(AudioIssue::InvalidUnit)?))
}

fn element_name(kind: &str, tag: Option<u8>) -> String {
    match tag {
        Some(tag) => format!("{kind} {tag}"),
        None => kind.to_owned(),
    }
}

// Current-block coded inputs to each post-QMF output in speaker order.
// The codec records the peer stream only when a stereo tool read it.
// Only the contributing extension is included. Exclude ER fill and any
// SBR belonging to an unrelated element.
fn pcm_inputs(frame: &DecodedFrame) -> Vec<Vec<std::ops::Range<usize>>> {
    let mut inputs: Vec<_> = frame
        .channels
        .iter()
        .map(|ch| {
            let mut core = ch.core_inputs(&frame.coupling);
            core.transform.extend(core.independent);
            core.transform
        })
        .collect();
    for packet in &frame.sbr {
        inputs[usize::from(packet.channel)].push(packet.bits.clone());
    }
    for packet in &frame.pending_sbr {
        for channel in packet.channels.clone() {
            inputs[usize::from(channel)].push(packet.bits.clone());
        }
    }
    for extension in &frame.extensions {
        if extension.ld_spatial.is_some() {
            // Both reconstructed outputs share a single coded downmix.
            inputs[0].push(extension.bits.clone());
        }
    }
    inputs
}

fn spatial_regions(
    regions: &mut Vec<AudioRegion>,
    frame: &SpatialFrame,
    decision: SpatialReconstruction,
    sources: Vec<AudioOrigin>,
    slots: usize,
    samples: usize,
) {
    let width = samples / slots;
    let mut start = 0;
    for (set, &position) in frame.bs_param_slot.iter().enumerate() {
        let target = usize::from(position) + 1;
        // After the last transmitted position the decoder holds its
        // target matrix through the end of this spatial frame.
        let end = if set + 1 == frame.bs_param_slot.len() {
            slots
        } else {
            target
        };
        let mut series = Vec::new();
        let mut fields = vec![
            ("Target slot", position.to_string()),
            ("QMF slots", format!("{start}..{end}")),
        ];
        for (label, data) in [("CLD", &frame.ott_cld), ("ICC", &frame.ott_icc)] {
            if let Some(values) = data.indices[set].values() {
                series.push(plot(
                    label,
                    "Parameter band",
                    "index",
                    values.iter().copied().map(f32::from).collect(),
                ));
            }
        }
        match decision {
            SpatialReconstruction::InitialBalance => {
                fields.push((
                    "CLD",
                    "Missing reference, equal levels used for playback".into(),
                ));
                fields.push(("Smoothing", "Missing, disabled for playback".into()));
            }
            SpatialReconstruction::Unsmoothed { set: missing } if missing == set => {
                fields.push(("Smoothing", "Missing, disabled for playback".into()));
            }
            _ => {
                let modes = match &frame.tail {
                    Ok(tail) => &tail.smoothing,
                    Err(tail) => &tail.completed,
                };
                let mode = match modes[set].bs_smooth_mode {
                    SmoothMode::Off => "Off",
                    SmoothMode::Previous => "Previous",
                    SmoothMode::All => "All bands",
                    SmoothMode::Selected => "Selected bands",
                };
                fields.push(("Smoothing", mode.into()));
            }
        }
        regions.push(AudioRegion {
            sample_codes: None,
            channels: AudioChannels::routed([0, 1], AudioSharing::LowDelaySurround),
            label: format!("LD-MPS · Set {}", set + 1),
            samples: start * width..end * width,
            fields,
            sources: sources.clone(),
            series,
        });
        start = end;
    }
}

// The codec has already located each block within its payload, including
// earlier blocks of the same ADTS frame. Map each slice exactly once, in
// the original record's byte domain, preserving fragment boundaries.
fn window_term(
    access: &Access<'_>,
    values: &[f32],
    inputs: Vec<WindowInput>,
) -> Result<AudioTerm<AudioWindowValues>, AudioIssue> {
    let mut sources = Vec::new();
    for input in inputs {
        let owner = access
            .prior(input.inputs_back)?
            .ok_or(AudioIssue::InvalidUnit)?;
        sources.extend(owner.origins(input.bits)?);
    }
    Ok(AudioTerm {
        value: AudioWindowValues::F32(values.into()),
        sources: sources.into(),
    })
}

pub(super) fn build(
    access: &Access<'_>,
    decoded: DecodedFrame,
    layout: &ChannelLayout,
    rate: u32,
    config: AacCoreConfig,
    bytes: std::ops::Range<usize>,
) -> Result<(Vec<f32>, AudioProbe), AudioIssue> {
    let origins = |bits: std::ops::Range<usize>| {
        if bits.end > bytes.len() * 8 {
            return Err(AudioIssue::InvalidUnit);
        }
        let base = bytes.start * 8;
        access.origins(base + bits.start..base + bits.end)
    };
    let n = decoded.pcm.len() / layout.len();
    let core = self::layout(config, config.channels())?;
    let post_qmf = matches!(
        decoded.profile,
        OutputProfile::He | OutputProfile::HeV2 | OutputProfile::EldSbr | OutputProfile::EldMps(_)
    );
    let (inverse, contribution) = if decoded.profile == OutputProfile::Ssr {
        (
            ("SSR inverse MDCT", "Subband / transform output"),
            ("SSR IPQF contribution", "Core sample"),
        )
    } else {
        (
            ("Inverse MDCT", "Transform output"),
            ("Windowed block", "Window position"),
        )
    };
    let inverse_mdct = |values| plot(inverse.0, inverse.1, "amplitude", values);
    let windowed = |values| plot(contribution.0, contribution.1, "FS", values);
    let leading = if config.low_delay().is_some() {
        // The channel layout supplies the kind. The ELD single-channel
        // element has no header. Its first real field is global_gain.
        let first = decoded
            .channels
            .iter()
            .min_by_key(|ch| ch.bits.start)
            .ok_or(AudioIssue::InvalidUnit)?;
        if first.header_bits.is_empty() {
            first.bits.start..first.bits.start + 8
        } else {
            first.header_bits.clone()
        }
    } else {
        0..RawDataBlockPrefix::ID_BITS as usize
    };
    // A pending SBR header also warms two output filters on a mono core.
    // Attribute stereo expansion to the tool that actually produced it.
    let expanded = core.len() == 1 && layout.len() == 2;
    let output = |channel| {
        if expanded {
            let reason = match decoded.profile {
                OutputProfile::HeV2 => AudioSharing::ParametricStereo,
                OutputProfile::EldMps(_) => AudioSharing::LowDelaySurround,
                _ => AudioSharing::ChannelMapping,
            };
            AudioChannels::routed(0..layout.len(), reason)
        } else {
            AudioChannels::Output(channel)
        }
    };
    let mut regions = Vec::new();
    // Both channels of a CPE share the same element header span. The
    // interleaved speaker order need not leave this pair adjacent.
    let pcm = post_qmf.then(|| pcm_inputs(&decoded));
    let mut windows = Vec::new();
    let mut stereo = Vec::new();
    for (i, left) in decoded.channels.iter().enumerate() {
        let Some(right) = decoded.channels[i + 1..]
            .iter()
            .find(|ch| ch.header_bits == left.header_bits)
        else {
            continue;
        };
        // Speaker order can differ from the order of the transmitted streams.
        let (left, right) = if left.bits.start < right.bits.start {
            (left, right)
        } else {
            (right, left)
        };
        let uses = |tool| right.bands.iter().any(|b| b.stereo == tool);
        let ms = uses(StereoBand::MidSide);
        let joint = AudioSharing::stereo(ms, uses(StereoBand::Intensity));
        let pns = uses(StereoBand::CorrelatedNoise).then_some(AudioSharing::CorrelatedNoise);
        for reason in [joint, pns].into_iter().flatten() {
            // Only M/S mixes both spectra into both outputs. Intensity and
            // correlated PNS reconstruct the right from the left.
            let mut sources = origins(left.header_bits.clone())?;
            sources.extend(origins(left.bits.clone())?);
            let contribution = if ms && reason != AudioSharing::CorrelatedNoise {
                sources.extend(origins(right.bits.clone())?);
                "Pair header and both coded channel streams"
            } else {
                "Pair header and left coded channel stream"
            };
            stereo.push(AudioRegion {
                sample_codes: None,
                channels: AudioChannels::routed(
                    [usize::from(left.channel), usize::from(right.channel)],
                    reason,
                ),
                label: format!(
                    "{} · {}",
                    element_name(left.element, left.tag),
                    reason.label()
                ),
                samples: 0..n,
                sources,
                fields: vec![("Contribution", contribution.into())],
                series: Vec::new(),
            });
        }
    }
    for ch in decoded.channels {
        let channel = usize::from(ch.channel);
        let mut sources = origins(ch.header_bits.clone())?;
        sources.extend(origins(ch.bits.clone())?);
        let mut fields = vec![
            ("Window sequence", format!("{:?}", ch.window_sequence)),
            ("Window shape", format!("{:?}", ch.window_shape)),
            ("Window groups", format!("{:?}", ch.window_groups)),
            ("global_gain", ch.global_gain.to_string()),
            ("max_sfb", ch.max_sfb.to_string()),
            ("common_window", ch.common_window.to_string()),
            ("ms_mask_present", (ch.ms_mask_present as u8).to_string()),
            (
                "PNS bands",
                ch.bands.iter().filter(|b| b.noise).count().to_string(),
            ),
            (
                "Intensity bands",
                ch.bands
                    .iter()
                    .filter(|b| b.stereo == StereoBand::Intensity)
                    .count()
                    .to_string(),
            ),
            ("TNS filters", ch.tns_filters.len().to_string()),
            ("Pulses", ch.pulses.to_string()),
            ("Channel stream", format!("{} bits", ch.bits.len())),
        ];
        channel_tool_fields(&ch, &mut fields);
        let mut series = spectra(&ch);
        for span in ch.windows {
            let term = |values: &[f32], inputs: Vec<WindowInput>| {
                window_term(access, &values[span.samples.clone()], inputs)
            };
            windows.push(AudioWindow {
                kind: AudioWindowKind::OverlapAdd,
                channel,
                first_sample: span.samples.start,
                current: term(&ch.windowed, span.current)?,
                previous: (!span.previous.is_empty())
                    .then(|| term(&ch.overlap, span.previous))
                    .transpose()?,
            });
        }

        series.extend([
            plot(
                "Quantized coefficients",
                "Spectral line",
                "index",
                ch.quantized.into_iter().map(f32::from).collect(),
            ),
            plot(
                "Reconstructed spectrum",
                "Spectral line",
                "amplitude",
                ch.spectrum,
            ),
            inverse_mdct(ch.imdct),
            windowed(ch.windowed),
            plot("Prior overlap", "Core sample", "FS", ch.overlap),
        ]);
        if !post_qmf {
            series.push(plot(
                "PCM",
                "Core sample",
                "FS",
                decoded
                    .pcm
                    .iter()
                    .skip(channel)
                    .step_by(layout.len())
                    .copied()
                    .collect(),
            ));
        }
        let speaker = core.label(channel);
        regions.push(AudioRegion {
            sample_codes: None,
            channels: output(channel),
            label: format!("{} · {speaker}", element_name(ch.element, ch.tag)),
            samples: 0..n,
            sources,
            fields,
            series,
        });
        // TNS operates across spectral lines. It has no independent PCM
        // sub-interval, even when the frame contains eight short windows.
        for (i, filter) in ch.tns_filters.into_iter().enumerate() {
            regions.push(AudioRegion {
                sample_codes: None,
                channels: output(channel),
                label: format!("TNS {i} · {speaker}"),
                samples: 0..n,
                fields: vec![
                    ("Window", filter.window.to_string()),
                    (
                        "Lines",
                        format!("{}..{}", filter.lines.start, filter.lines.end),
                    ),
                    ("Order", filter.coefficients.len().to_string()),
                    (
                        "Direction",
                        if filter.reverse { "Reverse" } else { "Forward" }.into(),
                    ),
                ],
                sources: origins(filter.bits)?,
                series: vec![AudioSeries {
                    first_index: 1,
                    ..plot("LPC coefficients", "Delay", "×", filter.coefficients)
                }],
            });
        }
    }
    regions.extend(stereo);
    // A coupling channel contributes to one or more program channels.
    // It has no speaker of its own. Keep the source spectrum, selection
    // flags and gain lists separate from the post-coupling output.
    for coupling in decoded.coupling {
        let mut shared = Vec::new();
        for bits in coupling.shared_inputs() {
            shared.extend(origins(bits)?);
        }
        let source = coupling.source;
        let tag = source.tag.ok_or(AudioIssue::InvalidUnit)?;
        let point = match coupling.point {
            CouplingPoint::BeforeTns => "Before TNS",
            CouplingPoint::AfterTns => "After TNS",
            CouplingPoint::TimeDomain => "After overlap-add",
        };
        let mut fields = vec![
            ("Coupling point", point.into()),
            ("Gain lists", coupling.targets.len().to_string()),
            ("global_gain", source.global_gain.to_string()),
        ];
        channel_tool_fields(&source, &mut fields);
        let mut series = spectra(&source);
        series.extend([
            plot(
                "Quantized coefficients",
                "Spectral line",
                "index",
                source.quantized.into_iter().map(f32::from).collect(),
            ),
            plot(
                "Coupling spectrum",
                "Spectral line",
                "amplitude",
                source.spectrum,
            ),
        ]);
        if coupling.point == CouplingPoint::TimeDomain {
            if decoded.profile == OutputProfile::Ssr {
                series.push(inverse_mdct(source.imdct));
            }
            series.push(windowed(source.windowed));
            series.push(plot("Prior overlap", "Core sample", "FS", source.overlap));
        }
        regions.push(AudioRegion {
            sample_codes: None,
            channels: if expanded {
                output(0)
            } else {
                AudioChannels::routed(
                    coupling
                        .targets
                        .iter()
                        .flat_map(|t| t.channels.iter().copied().map(usize::from)),
                    AudioSharing::Coupling,
                )
            },
            label: format!("CCE {tag} · Source"),
            samples: 0..n,
            sources: shared,
            fields,
            series,
        });
        for (index, target) in coupling.targets.into_iter().enumerate() {
            let outputs = target
                .channels
                .iter()
                .map(|&i| core.label(usize::from(i)))
                .collect::<Vec<_>>()
                .join(" + ");
            let mut sources = origins(target.selection_bits)?;
            let implicit = target.bits.is_empty();
            sources.extend(origins(target.bits)?);
            let per_band = target.gains.len() > 1;
            regions.push(AudioRegion {
                sample_codes: None,
                channels: if expanded {
                    output(0)
                } else {
                    AudioChannels::routed(
                        target.channels.iter().copied().map(usize::from),
                        AudioSharing::Coupling,
                    )
                },
                label: format!("CCE {tag} → {outputs}"),
                samples: 0..n,
                sources,
                fields: vec![
                    (
                        "Target element",
                        format!("{} {}", target.element, target.tag),
                    ),
                    ("Coupling point", point.into()),
                    ("Gain list", index.to_string()),
                    (
                        "Gain coding",
                        if implicit {
                            "Implicit unity"
                        } else if per_band {
                            "Per band"
                        } else {
                            "Common"
                        }
                        .into(),
                    ),
                ],
                series: vec![plot(
                    "Coupling gain",
                    if per_band { "Window / band" } else { "Target" },
                    "×",
                    target.gains,
                )],
            });
        }
    }
    for pending in decoded.pending_sbr {
        let channels = if expanded {
            output(0)
        } else {
            AudioChannels::routed(
                pending.channels.clone().map(usize::from),
                AudioSharing::BandReplication,
            )
        };
        let speakers = pending
            .channels
            .map(|ch| core.label(usize::from(ch)))
            .collect::<Vec<_>>()
            .join(" + ");
        regions.push(AudioRegion {
            sample_codes: None,
            channels,
            label: format!("SBR · {speakers}"),
            samples: 0..n,
            sources: origins(pending.bits)?,
            fields: vec![
                ("Header", "Awaiting first header".into()),
                ("Output", "Core bands only".into()),
            ],
            series: Vec::new(),
        });
    }
    // Each QMF time slot spans 32 core samples. A variable-resolution
    // grid can extend beyond the end of the current output block.
    let slot = 32 * n / config.samples_per_frame();
    let interval =
        |slots: &std::ops::Range<usize>| (slots.start * slot).min(n)..(slots.end * slot).min(n);
    // A coupled element shares the grid and inverse filtering. Harmonics
    // and the reconstructed envelope energy still belong to each output.
    let qmf_hz = config.sample_rate() as f32 / 64.;
    let edges = |name, axis, bands: &[u8]| {
        plot(
            name,
            axis,
            "Hz",
            bands.iter().map(|&b| f32::from(b) * qmf_hz).collect(),
        )
    };
    for ext in &decoded.sbr {
        let channel = usize::from(ext.channel);
        let (channels, speaker) = if ext.coupled {
            let other = decoded
                .sbr
                .iter()
                .find(|other| {
                    other.coupled && other.bits == ext.bits && other.channel != ext.channel
                })
                .ok_or(AudioIssue::Configuration)?;
            if other.channel < ext.channel {
                continue;
            }
            let peer = usize::from(other.channel);
            (
                AudioChannels::routed([channel, peer], AudioSharing::BandReplication),
                format!("{} + {}", core.label(channel), core.label(peer)),
            )
        } else {
            (output(channel), core.label(channel))
        };
        let mut fields = vec![
            (
                "Header",
                match ext.header {
                    SbrHeaderSource::InBand => "In this frame",
                    SbrHeaderSource::PreviousFrame => "Inherited",
                    SbrHeaderSource::Configuration => "AudioSpecificConfig",
                }
                .into(),
            ),
            ("Coupling", ext.coupled.to_string()),
            (
                "Crossover",
                format!("{} Hz · QMF {}", qmf_hz * f32::from(ext.kx), ext.kx),
            ),
            ("Envelopes", ext.envelopes.len().to_string()),
        ];
        if let Some(grid) = ext.low_delay_grid {
            fields.push((
                "Low-delay grid",
                match grid.transient_position() {
                    Some(slot) => format!("Transient at slot {slot}"),
                    None => "Fixed".into(),
                },
            ));
            if let Some(coarse) = grid.amplitude_override() {
                fields.push((
                    "Amplitude override",
                    if coarse { "3 dB" } else { "1.5 dB" }.into(),
                ));
            }
        }
        regions.push(AudioRegion {
            sample_codes: None,
            channels,
            label: format!("SBR · {speaker}"),
            samples: 0..n,
            sources: origins(ext.bits.clone())?,
            fields,
            series: vec![
                edges("High-resolution grid", "High band edge", &ext.high_bands),
                edges("Low-resolution grid", "Low band edge", &ext.low_bands),
                edges("Noise grid", "Noise band edge", &ext.noise_bands),
                plot(
                    "Inverse filtering",
                    "Noise band",
                    "mode",
                    ext.inverse_filter
                        .iter()
                        .map(|&mode| f32::from(u8::from(mode)))
                        .collect(),
                ),
            ],
        });
    }
    for ext in decoded.sbr {
        let channel = usize::from(ext.channel);
        let speaker = core.label(channel);
        let extension_sources = origins(ext.bits)?;
        regions.push(AudioRegion {
            sample_codes: None,
            channels: output(channel),
            label: format!("SBR harmonics · {speaker}"),
            samples: 0..n,
            sources: extension_sources.clone(),
            fields: Vec::new(),
            series: vec![plot(
                "Harmonic addition",
                "High band",
                "flag",
                ext.harmonic
                    .into_iter()
                    .map(|x| f32::from(u8::from(x)))
                    .collect(),
            )],
        });
        for (i, e) in ext.envelopes.into_iter().enumerate() {
            let samples = interval(&e.slots);
            if samples.is_empty() {
                continue;
            }
            let bands = if e.high_resolution {
                &ext.high_bands
            } else {
                &ext.low_bands
            };
            let count = e.energy.len();
            if bands.len() != count + 1 {
                return Err(AudioIssue::Configuration);
            }
            regions.push(AudioRegion {
                sample_codes: None,
                channels: output(usize::from(ext.channel)),
                label: format!("SBR {i} · {speaker}"),
                samples,
                sources: extension_sources.clone(),
                fields: vec![
                    ("QMF slots", format!("{}..{}", e.slots.start, e.slots.end)),
                    (
                        "Resolution",
                        if e.high_resolution { "High" } else { "Low" }.into(),
                    ),
                ],
                series: vec![
                    plot("Envelope energy", "SBR band", "energy", e.energy),
                    edges("Lower edge", "SBR band", &bands[..count]),
                    edges("Upper edge", "SBR band", &bands[1..]),
                    plot("Noise-to-signal ratio", "Noise band", "×", e.noise),
                ],
            });
        }
        if let Some(ps) = ext.ps {
            let sources = origins(ps.bits)?;
            for (i, e) in ps.envelopes.into_iter().enumerate() {
                let samples = interval(&e.slots);
                if samples.is_empty() {
                    continue;
                }
                let mut series = vec![
                    plot("Intensity difference", "IID band", "dB", e.iid_db),
                    plot("Inter-channel coherence", "ICC band", "ρ", e.icc),
                    plot("Inter-channel phase", "Phase band", "rad", e.ipd),
                    plot("Overall phase", "Phase band", "rad", e.opd),
                ];
                series.retain(|plot| !plot.values.is_empty());
                let mode = |m: Option<u8>| m.map_or_else(|| "Off".into(), |v| v.to_string());
                regions.push(AudioRegion {
                    sample_codes: None,
                    channels: AudioChannels::routed(
                        0..layout.len(),
                        AudioSharing::ParametricStereo,
                    ),
                    label: format!("Parametric stereo · {i}"),
                    samples,
                    sources: sources.clone(),
                    fields: vec![
                        (
                            "Header",
                            if ps.header {
                                "In this frame"
                            } else {
                                "Inherited"
                            }
                            .into(),
                        ),
                        ("QMF slots", format!("{}..{}", e.slots.start, e.slots.end)),
                        ("IID mode", mode(ps.iid_mode)),
                        ("ICC mode", mode(ps.icc_mode)),
                    ],
                    series,
                });
            }
        }
    }
    if let OutputProfile::EldMps(decision) = decoded.profile {
        let (bits, frame) = decoded
            .extensions
            .iter()
            .find_map(|ext| {
                Some((
                    ext.bits.clone(),
                    ext.ld_spatial.as_ref()?.spatial_frame.as_ref()?,
                ))
            })
            .ok_or(AudioIssue::InvalidUnit)?;
        let slots = config.ld_mps_slots().ok_or(AudioIssue::Configuration)?;
        spatial_regions(&mut regions, frame, decision, origins(bits)?, slots, n);
    }
    if let Some(inputs) = pcm {
        for i in 0..layout.len() {
            let channel = if expanded { 0 } else { i };
            let mut sources = Vec::new();
            for bits in inputs.get(channel).ok_or(AudioIssue::Configuration)? {
                sources.extend(origins(bits.clone())?);
            }
            regions.push(AudioRegion {
                sample_codes: None,
                channels: AudioChannels::Output(i),
                label: format!("Output PCM · {}", layout.label(i)),
                samples: 0..n,
                sources,
                fields: vec![("Output rate", format!("{rate} Hz"))],
                series: vec![plot(
                    &format!("PCM · {}", layout.label(i)),
                    "Output sample",
                    "FS",
                    decoded
                        .pcm
                        .iter()
                        .skip(i)
                        .step_by(layout.len())
                        .copied()
                        .collect(),
                )],
            });
        }
    }
    let profile = match decoded.profile {
        OutputProfile::Main => "AAC Main",
        OutputProfile::Ssr => "AAC SSR",
        OutputProfile::Ltp => "AAC LTP",
        OutputProfile::Lc => "AAC-LC",
        OutputProfile::Ld => "AAC-LD",
        OutputProfile::Eld => "AAC-ELD",
        OutputProfile::EldSbr => "AAC-ELD + LD-SBR",
        OutputProfile::EldMps(_) if config.has_ld_sbr() => "AAC-ELD + LD-SBR + LD-MPS",
        OutputProfile::EldMps(_) => "AAC-ELD + LD-MPS",
        OutputProfile::He => "HE-AAC",
        OutputProfile::HeV2 => "HE-AACv2",
    };
    let probe = AudioProbe {
        integer_pcm: None,
        title: "AAC",
        truncated: false,
        windows,
        synthesis: Some(AudioSynthesis {
            transform: if decoded.profile == OutputProfile::Main {
                "Frequency-domain prediction, inverse MDCT, window and overlap-add"
            } else if decoded.profile == OutputProfile::Ssr {
                "Four subband inverse MDCTs, gain compensation, overlap-add and IPQF synthesis"
            } else if decoded.profile == OutputProfile::Ltp {
                "Long-term prediction, inverse MDCT, window and overlap-add"
            } else if matches!(decoded.profile, OutputProfile::EldMps(_)) {
                "Inverse low-delay MDCT, asymmetric overlap-add, spatial mixing and stereo QMF synthesis"
            } else if decoded.profile == OutputProfile::EldSbr {
                "Inverse low-delay MDCT, asymmetric window, overlap-add and low-delay QMF synthesis"
            } else if decoded.profile == OutputProfile::Eld {
                "Inverse low-delay MDCT, asymmetric window and overlap-add"
            } else if post_qmf {
                "Inverse MDCT, window, overlap-add and QMF synthesis"
            } else {
                "Inverse MDCT, window and overlap-add"
            },
            history: if decoded.profile == OutputProfile::Main {
                "Earlier blocks supply the overlap and per-line predictor state. The mask describes this block only."
            } else if decoded.profile == OutputProfile::Ssr {
                "Previous gain fragments affect the current transform contribution. Prior overlap includes the synthesis filter tails of up to two earlier blocks."
            } else if decoded.profile == OutputProfile::Ltp {
                "Each channel predicts from earlier time samples and the previous window tail. The mask describes this block only."
            } else if matches!(decoded.profile, OutputProfile::EldMps(_)) {
                "Earlier blocks contribute overlap, spatial predictors, matrix smoothing and decorrelation filter state."
            } else if decoded.profile == OutputProfile::EldSbr {
                "The preceding three core blocks contribute overlap. Earlier SBR envelopes and filter state also affect the output."
            } else if decoded.profile == OutputProfile::Eld {
                "The prior overlap curve sums contributions from the preceding three blocks."
            } else if post_qmf {
                "Prior core overlap and extension filter state can span earlier blocks."
            } else {
                "The prior overlap curve is the preceding block tail added to the windowed core."
            },
        }),
        fields: vec![
            ("Object type", profile.into()),
            ("Core sampling rate", format!("{} Hz", config.sample_rate())),
            ("Core channels", core.len().to_string()),
            ("First element", decoded.first_element.into()),
            ("Channel configuration", config.layout().to_string()),
            ("Sampling rate", format!("{rate} Hz")),
        ],
        sources: origins(leading)?,
        regions,
    };
    Ok((decoded.pcm, probe))
}
