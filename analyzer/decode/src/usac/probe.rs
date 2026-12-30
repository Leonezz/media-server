//! Selected-sample evidence. Clock edits and speaker order stay with the
//! playback layer. Each region covers one output of its coded element.
use analyzer_playback::{
    AudioChannels, AudioProbe, AudioRegion, AudioSynthesis, ChannelLayout, Speaker,
};
use codec_aac::{
    decode::{
        LowBandInput, SbrEvidence, WindowInput,
        usac::{ChannelEvidence, DecodedFrame, Windowing},
    },
    mpeg4_configuration::{sbr_header::SbrPatches, usac_specific_config::UsacConfig},
};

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
    if let Some(overlap) = &packet.pvc_overlap {
        sources.push(overlap.input.clone());
    }
    sources.push(current(packet.bits.clone()));
    (sources, timing)
}

pub(super) fn build(
    access: &Access<'_>,
    layout: &ChannelLayout,
    config: &UsacConfig,
    decoded: DecodedFrame,
) -> Result<(Vec<f32>, AudioProbe), AudioIssue> {
    let DecodedFrame { channels, sbr, pcm } = decoded;
    let clock = config.frame_length();
    let rate = config.frequency().hz();
    let extended = clock.has_sbr();
    let rendered = RenderedPcm::try_new(layout, layout, rate, &pcm)?;
    let n = rendered.samples_per_channel();
    let core_samples = clock.core_samples() as usize;
    if channels.len() != layout.len()
        || n != clock.output_samples() as usize
        || channels.iter().any(|ch| ch.spectrum.len() != core_samples)
    {
        return Err(AudioIssue::InvalidUnit);
    }
    let mut packets = sbr.iter();
    let mut inputs = Vec::new();
    let mut regions = Vec::with_capacity(channels.len());
    let mut windows = Vec::with_capacity(channels.len());
    for (channel, ch) in channels.into_iter().enumerate() {
        // ChannelOrder validates the LFE positions and the decoder
        // requires a fully mapped layout in the same order as the PCM.
        let lfe = matches!(layout.speakers()[channel], Speaker::Lfe | Speaker::Lfe2);
        let mut timing = None;
        if extended && !lfe {
            let packet = packets
                .next()
                .filter(|p| usize::from(p.channel) == channel)
                .ok_or(AudioIssue::InvalidUnit)?;
            let (sources, input) = qmf_sources(&ch, packet);
            timing = input;
            inputs.push(sources);
        } else {
            if extended {
                inputs.push(vec![current(ch.bits.clone())]);
            } else {
                append_windows(
                    &mut windows,
                    access,
                    channel,
                    &ch.windowed,
                    &ch.overlap,
                    ch.windows,
                )?;
            }
        }
        let mut series = vec![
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
        if !ch.overlap.is_empty() {
            series.push(plot("Prior overlap", "Core sample", "FS", ch.overlap));
        }
        let mut fields = vec![
            ("Window sequence", format!("{:?}", ch.info.window_sequence)),
            ("Window shape", format!("{:?}", ch.info.window_shape)),
            ("Window groups", ch.info.groups().to_string()),
            ("Maximum SFB", ch.info.max_sfb.to_string()),
            ("Global gain", ch.global_gain.to_string()),
        ];
        if let Some((input, core)) = timing {
            fields.push(("QMF input", input.into()));
            fields.push(("Current core", core.into()));
        } else if extended && lfe {
            fields.push(("QMF input", "LFE core only".into()));
        }
        if ch.windowing == Windowing::StopStart {
            fields.push(("Effective window", "StopStart".into()));
        }
        regions.push(AudioRegion {
            sample_codes: None,
            channels: AudioChannels::Output(channel),
            label: format!("USAC FD · {}", layout.label(channel)),
            samples: 0..n,
            sources: access.origins(ch.bits)?,
            fields,
            series,
        });
    }
    if packets.next().is_some() {
        return Err(AudioIssue::InvalidUnit);
    }
    let mut fields = vec![("Core channels", layout.len().to_string())];
    let synthesis = if extended {
        let has_packets = !sbr.is_empty();
        let origins = |input| input_origins(access, input);
        rendered.append_sbr(&mut regions, sbr, origins, AudioChannels::Output)?;
        rendered.append_pcm(&mut regions, &inputs, origins)?;
        fields.push(("Core samples", core_samples.to_string()));
        fields.push(("Output samples", n.to_string()));
        fields.push(("Sampling rate", format!("{rate} Hz")));
        if has_packets {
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
    } else {
        AudioSynthesis {
            transform: "Inverse MDCT, window and overlap-add",
            history: "The prior tail comes from the preceding transform or embedded pre-roll. Element ranges identify the measured blocks. Noise, prediction and window state can depend on earlier inputs.",
        }
    };
    Ok((
        pcm,
        AudioProbe {
            integer_pcm: None,
            title: "USAC",
            fields,
            // The leading independence flag belongs to the outer AU.
            sources: access.origins(0..1)?,
            synthesis: Some(synthesis),
            truncated: false,
            regions,
            windows,
        },
    ))
}
