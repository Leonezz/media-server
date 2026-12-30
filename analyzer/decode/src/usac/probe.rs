//! Selected-sample evidence. Clock edits and speaker order stay with the
//! playback layer. Each region covers one output of its coded element.
use analyzer_playback::{AudioChannels, AudioProbe, AudioRegion, AudioSynthesis, ChannelLayout};
use codec_aac::decode::{
    WindowInput,
    usac::{CoreInput, DecodedFrame, Windowing},
};

use crate::{
    aac_evidence::{RenderedPcm, append_windows, input_origins, plot},
    audio::Access,
    errors::AudioIssue,
};

pub(super) fn build(
    access: &Access<'_>,
    layout: &ChannelLayout,
    rate: u32,
    decoded: DecodedFrame,
) -> Result<(Vec<f32>, AudioProbe), AudioIssue> {
    let DecodedFrame { channels, sbr, pcm } = decoded;
    let extended = !sbr.is_empty();
    if channels.len() != layout.len() || (extended && sbr.len() != channels.len()) {
        return Err(AudioIssue::InvalidUnit);
    }
    let rendered = RenderedPcm::try_new(layout, layout, rate, &pcm)?;
    let n = rendered.samples_per_channel();
    let core_samples = channels
        .first()
        .ok_or(AudioIssue::InvalidUnit)?
        .spectrum
        .len();
    let mut inputs = Vec::new();
    let mut regions = Vec::with_capacity(channels.len());
    let mut windows = Vec::with_capacity(channels.len());
    for (channel, ch) in channels.into_iter().enumerate() {
        let mut timing = None;
        if extended {
            // The post-QMF output is not a pointwise sum of core windows.
            // Keep core plots and attribute the PCM to both coded elements.
            let packet = &sbr[channel];
            if usize::from(packet.channel) != channel {
                return Err(AudioIssue::InvalidUnit);
            }
            let current = |bits| WindowInput {
                inputs_back: 0,
                bits,
            };
            let mut sources = Vec::with_capacity(2 + usize::from(packet.pvc_overlap.is_some()));
            match ch.core_input {
                CoreInput::Current => sources.push(current(ch.bits.clone())),
                CoreInput::StartupSilence => timing = Some("Startup silence"),
                CoreInput::Delayed(input) => {
                    timing = Some(if input.inputs_back == 0 {
                        "Embedded pre-roll"
                    } else {
                        "Previous access unit"
                    });
                    sources.push(input);
                }
            }
            if let Some(overlap) = &packet.pvc_overlap {
                sources.push(overlap.input.clone());
            }
            sources.push(current(packet.bits.clone()));
            inputs.push(sources);
        } else {
            if ch.core_input != CoreInput::Current {
                return Err(AudioIssue::InvalidUnit);
            }
            append_windows(
                &mut windows,
                access,
                channel,
                &ch.windowed,
                &ch.overlap,
                ch.windows,
            )?;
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
        if let Some(input) = timing {
            fields.push(("QMF input", input.into()));
            fields.push(("Current core", "Held for the next frame".into()));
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
    let mut fields = vec![("Core channels", layout.len().to_string())];
    let synthesis = if extended {
        let origins = |input| input_origins(access, input);
        rendered.append_sbr(&mut regions, sbr, origins, AudioChannels::Output)?;
        rendered.append_pcm(&mut regions, &inputs, origins)?;
        fields.push(("Core samples", core_samples.to_string()));
        fields.push(("Output samples", n.to_string()));
        fields.push(("Sampling rate", format!("{rate} Hz")));
        AudioSynthesis {
            transform: "Inverse MDCT, overlap-add, spectral band replication and QMF synthesis",
            history: "The core overlap, SBR predictors and QMF filter state can span earlier inputs or embedded pre-roll. Output ranges identify the current extension and the core block supplied to the filterbank, if present.",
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
