//! Project AAC-family filterbank measurements onto the original recording.
//! The codec supplies transform ownership and support intervals. This layer
//! only resolves physical samples and preserves fragment boundaries.
use analyzer_playback::{
    AudioChannels, AudioOrigin, AudioRegion, AudioSeries, AudioSharing, AudioTerm, AudioWindow,
    AudioWindowKind, AudioWindowValues, ChannelLayout,
};
use codec_aac::decode::{
    EnvelopeSource, PvcSignal, SbrEvidence, SbrHeaderSource, WindowInput, WindowSpan,
};

use crate::{audio::Access, errors::AudioIssue};
use codec_aac::mpeg4_configuration::sbr_header::SbrPatches;

pub(super) fn plot(
    label: &str,
    axis: &'static str,
    unit: &'static str,
    values: Vec<f32>,
) -> AudioSeries {
    AudioSeries {
        label: label.into(),
        axis,
        first_index: 0,
        unit,
        values,
    }
}

pub(super) fn append_windows(
    windows: &mut Vec<AudioWindow<AudioWindowValues>>,
    access: &Access<'_>,
    channel: usize,
    windowed: &[f32],
    overlap: &[f32],
    spans: Vec<WindowSpan>,
) -> Result<(), AudioIssue> {
    for span in spans {
        let term = |values: &[f32], inputs: Vec<WindowInput>| {
            let slice = values
                .get(span.samples.clone())
                .ok_or(AudioIssue::InvalidUnit)?;
            window_term(access, slice, inputs)
        };
        windows.push(AudioWindow {
            kind: AudioWindowKind::OverlapAdd,
            channel,
            first_sample: span.samples.start,
            current: term(windowed, span.current)?,
            previous: (!span.previous.is_empty())
                .then(|| term(overlap, span.previous))
                .transpose()?,
        });
    }
    Ok(())
}

// An earlier block may belong to this very same packet (multi-block
// ADTS or USAC pre-roll). Apply the owning sample's offset only once.
pub(super) fn input_origins(
    access: &Access<'_>,
    input: WindowInput,
) -> Result<Vec<AudioOrigin>, AudioIssue> {
    access
        .prior(input.inputs_back)?
        .ok_or(AudioIssue::InvalidUnit)?
        .origins(input.bits)
}

fn window_term(
    access: &Access<'_>,
    values: &[f32],
    inputs: Vec<WindowInput>,
) -> Result<AudioTerm<AudioWindowValues>, AudioIssue> {
    let mut sources = Vec::new();
    for input in inputs {
        sources.extend(input_origins(access, input)?);
    }
    Ok(AudioTerm {
        value: AudioWindowValues::F32(values.into()),
        sources: sources.into(),
    })
}

/// The core and rendered clocks can differ. QMF slot ranges are expressed
/// in output samples, while the core transform stays on its own grid.
pub(super) struct RenderedPcm<'a> {
    core: &'a ChannelLayout,
    layout: &'a ChannelLayout,
    rate: u32,
    pcm: &'a [f32],
}

impl<'a> RenderedPcm<'a> {
    pub(super) fn try_new(
        core: &'a ChannelLayout,
        layout: &'a ChannelLayout,
        rate: u32,
        pcm: &'a [f32],
    ) -> Result<Self, AudioIssue> {
        if core.is_empty() || layout.is_empty() || rate == 0 {
            return Err(AudioIssue::Configuration);
        }
        if pcm.is_empty() || !pcm.len().is_multiple_of(layout.len()) {
            return Err(AudioIssue::InvalidUnit);
        }
        Ok(Self {
            core,
            layout,
            rate,
            pcm,
        })
    }

    pub(super) fn samples_per_channel(&self) -> usize {
        self.pcm.len() / self.layout.len()
    }

    pub(super) fn append_sbr(
        &self,
        regions: &mut Vec<AudioRegion>,
        packets: Vec<SbrEvidence>,
        origins: impl Fn(WindowInput) -> Result<Vec<AudioOrigin>, AudioIssue>,
        output: impl Fn(usize) -> AudioChannels,
    ) -> Result<(), AudioIssue> {
        let n = self.samples_per_channel();
        let core = self.core;
        let label = |channel| {
            if output(channel).sharing() == Some(AudioSharing::MpegSurround) {
                format!(
                    "Downmix · {} + {}",
                    core.label(channel),
                    core.label(channel + 1)
                )
            } else {
                core.label(channel)
            }
        };
        // Use the renderer's nominal grid, not the final variable border
        // or a fixed number of core samples per QMF slot.
        let Some(first) = packets.first() else {
            return Ok(());
        };
        let slots = first.frame_slots;
        if slots == 0 || !n.is_multiple_of(slots) || packets.iter().any(|p| p.frame_slots != slots)
        {
            return Err(AudioIssue::InvalidUnit);
        }
        let slot = n / slots;
        let current = |bits| {
            origins(WindowInput {
                inputs_back: 0,
                bits,
            })
        };
        let harmonic_flags = |harmonic: &[bool]| {
            plot(
                "Harmonic addition",
                "High band",
                "flag",
                harmonic.iter().map(|&x| f32::from(u8::from(x))).collect(),
            )
        };
        let interval =
            |slots: &std::ops::Range<usize>| (slots.start * slot).min(n)..(slots.end * slot).min(n);
        // A coupled element shares the grid and inverse filtering. Harmonics
        // and the reconstructed envelope energy still belong to each output.
        let qmf_hz = self.rate as f32 / (2 * slot) as f32;
        let edges = |name, axis, bands: &[u8]| {
            plot(
                name,
                axis,
                "Hz",
                bands.iter().map(|&b| f32::from(b) * qmf_hz).collect(),
            )
        };
        for ext in &packets {
            let channel = usize::from(ext.channel);
            let (channels, speaker) = if ext.coupled {
                let other = packets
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
                (output(channel), label(channel))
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
            if ext.preprocessing {
                fields.push(("SBR preprocessing", "Enabled".into()));
            }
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
            let mut series = vec![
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
            ];
            if let SbrPatches::Harmonic {
                borders,
                pitch_in_bins,
            } = &ext.patches
            {
                fields.push(("Transposition", "QMF harmonic".into()));
                if let Some(pitch) = pitch_in_bins {
                    fields.push(("Pitch in bins", pitch.to_string()));
                }
                series.push(edges(
                    "Harmonic patch borders",
                    "Patch edge",
                    borders.as_slice(),
                ));
            }
            regions.push(AudioRegion {
                sample_codes: None,
                channels,
                label: format!("SBR · {speaker}"),
                samples: ext.pvc_overlap.as_ref().map_or(0, |o| o.slots * slot)..n,
                sources: current(ext.bits.clone())?,
                fields,
                series,
            });
        }
        for ext in packets {
            let channel = usize::from(ext.channel);
            let speaker = label(channel);
            let extension_sources = current(ext.bits)?;
            let previous = if let Some(o) = &ext.pvc_overlap {
                let sources = origins(o.input.clone())?;
                let (fields, series, grid) = match &o.signal {
                    PvcSignal::Predicted {
                        high_bands,
                        low_bands,
                        noise_bands,
                        harmonic,
                    } => (
                        vec![("Controls", "Previous SBR frame".into())],
                        vec![
                            edges("High-resolution grid", "High band edge", high_bands),
                            edges("Low-resolution grid", "Low band edge", low_bands),
                            edges("Noise grid", "Noise band edge", noise_bands),
                            harmonic_flags(harmonic),
                        ],
                        Some(high_bands),
                    ),
                    PvcSignal::LowOnly { kx } => (
                        vec![
                            ("QMF input", "Low bands only".into()),
                            ("Crossover band", kx.to_string()),
                        ],
                        Vec::new(),
                        None,
                    ),
                };
                regions.push(AudioRegion {
                    sample_codes: None,
                    channels: output(channel),
                    label: format!("SBR PVC overlap · {speaker}"),
                    samples: 0..o.slots * slot,
                    sources: sources.clone(),
                    fields,
                    series,
                });
                grid.map(|high| (o.slots, high, sources))
            } else {
                None
            };
            regions.push(AudioRegion {
                sample_codes: None,
                channels: output(channel),
                label: format!("SBR harmonics · {speaker}"),
                samples: ext.pvc_overlap.as_ref().map_or(0, |o| o.slots * slot)..n,
                sources: extension_sources.clone(),
                fields: Vec::new(),
                series: vec![harmonic_flags(&ext.harmonic)],
            });
            let mut bins = Vec::new();
            for (i, e) in ext.envelopes.into_iter().enumerate() {
                let samples = interval(&e.slots);
                if samples.is_empty() {
                    continue;
                }
                let mut fields = vec![("QMF slots", format!("{}..{}", e.slots.start, e.slots.end))];
                let mut sources = extension_sources.clone();
                let (bands, axis) = match e.source {
                    EnvelopeSource::Bands {
                        high_resolution,
                        inter_tes,
                    } => {
                        let (bands, resolution) = if high_resolution {
                            (&ext.high_bands, "High")
                        } else {
                            (&ext.low_bands, "Low")
                        };
                        fields.push(("Resolution", resolution.into()));
                        if let Some(mode) = inter_tes {
                            fields.push(("inter-TES γ", mode.gamma().to_string()));
                        }
                        (bands, "SBR band")
                    }
                    EnvelopeSource::Pvc {
                        model,
                        id,
                        smoothing_slots,
                    } => {
                        fields.extend([
                            ("Resolution", "QMF".into()),
                            ("PVC mode", u8::from(model.mode()).to_string()),
                            ("pvcID", id.to_string()),
                            ("Smoothing slots", smoothing_slots.to_string()),
                        ]);
                        let grid = match &previous {
                            Some((slots, high, prior)) if e.slots.start < *slots => {
                                fields.push(("Noise and tones", "Previous SBR frame".into()));
                                sources.extend_from_slice(prior);
                                *high
                            }
                            _ => &ext.high_bands,
                        };
                        if bins.first() != grid.first() || bins.last() != grid.last() {
                            let start = *grid.first().ok_or(AudioIssue::Configuration)?;
                            let end = *grid.last().ok_or(AudioIssue::Configuration)?;
                            bins.clear();
                            bins.extend(start..=end);
                        }
                        (&bins, "QMF band")
                    }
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
                    sources,
                    fields,
                    series: vec![
                        plot("Envelope energy", axis, "energy", e.energy),
                        edges("Lower edge", axis, &bands[..count]),
                        edges("Upper edge", axis, &bands[1..]),
                        plot("Noise-to-signal ratio", "Noise band", "×", e.noise),
                    ],
                });
            }
            if let Some(ps) = ext.ps {
                let sources = current(ps.bits)?;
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
                            0..self.layout.len(),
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

        Ok(())
    }

    pub(super) fn append_pcm<Input: Clone>(
        &self,
        regions: &mut Vec<AudioRegion>,
        inputs: &[Vec<Input>],
        origins: impl Fn(Input) -> Result<Vec<AudioOrigin>, AudioIssue>,
    ) -> Result<(), AudioIssue> {
        let layout = self.layout;
        let n = self.samples_per_channel();
        let expanded = self.core.len() == 1 && layout.len() == 2;
        let rate = self.rate;

        for i in 0..layout.len() {
            let channel = if expanded { 0 } else { i };
            let mut sources = Vec::new();
            for input in inputs.get(channel).ok_or(AudioIssue::Configuration)? {
                sources.extend(origins(input.clone())?);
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
                    self.pcm
                        .iter()
                        .skip(i)
                        .step_by(layout.len())
                        .copied()
                        .collect(),
                )],
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_pcm_requires_complete_nonempty_channel_frames() {
        let mono = ChannelLayout::mono();
        let stereo = ChannelLayout::stereo();
        let empty = ChannelLayout::discrete(0);
        for (core, layout, rate) in [
            (&empty, &mono, 48000),
            (&mono, &empty, 48000),
            (&mono, &mono, 0),
        ] {
            assert!(matches!(
                RenderedPcm::try_new(core, layout, rate, &[0.]),
                Err(AudioIssue::Configuration)
            ));
        }
        for pcm in [&[][..], &[0.], &[0., 0., 0.]] {
            assert!(matches!(
                RenderedPcm::try_new(&mono, &stereo, 48000, pcm),
                Err(AudioIssue::InvalidUnit)
            ));
        }
        let frame = RenderedPcm::try_new(&mono, &stereo, 48000, &[0.; 8]).unwrap();
        assert_eq!(frame.samples_per_channel(), 4);
    }
}
