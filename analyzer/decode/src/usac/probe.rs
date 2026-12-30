//! Selected-sample evidence. Clock edits and speaker order stay with the
//! playback layer. Each region covers one output of its coded element.
use analyzer_playback::{AudioChannels, AudioProbe, AudioRegion, AudioSynthesis, ChannelLayout};
use codec_aac::decode::usac::{DecodedFrame, Windowing};

use crate::{
    aac_evidence::{QmfFrame, append_windows, plot},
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
    let n = pcm.len() / layout.len();
    let core_samples = channels
        .first()
        .ok_or(AudioIssue::InvalidUnit)?
        .spectrum
        .len();
    let mut inputs = Vec::new();
    let mut regions = Vec::with_capacity(channels.len());
    let mut windows = Vec::with_capacity(channels.len());
    for (channel, ch) in channels.into_iter().enumerate() {
        if extended {
            // The post-QMF output is not a pointwise sum of core windows.
            // Keep core plots and attribute the PCM to both coded elements.
            let packet = &sbr[channel];
            if usize::from(packet.channel) != channel {
                return Err(AudioIssue::InvalidUnit);
            }
            inputs.push(vec![ch.bits.clone(), packet.bits.clone()]);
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
        let qmf = QmfFrame {
            core: layout,
            layout,
            core_samples,
            rate,
            pcm: &pcm,
        };
        let origins = |bits| access.origins(bits);
        qmf.append_sbr(&mut regions, sbr, origins, AudioChannels::Output)?;
        qmf.append_pcm(&mut regions, &inputs, origins)?;
        fields.push(("Core samples", core_samples.to_string()));
        fields.push(("Output samples", n.to_string()));
        fields.push(("Sampling rate", format!("{rate} Hz")));
        AudioSynthesis {
            transform: "Inverse MDCT, overlap-add, spectral band replication and QMF synthesis",
            history: "The core overlap, SBR predictors and QMF filter state can span earlier inputs or embedded pre-roll. Output ranges identify current coded elements.",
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
