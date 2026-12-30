//! Selected-sample evidence. Clock edits and speaker order stay with the
//! playback layer. Each region covers one output of its coded element.
use analyzer_playback::{AudioChannels, AudioProbe, AudioRegion, AudioSynthesis, ChannelLayout};
use codec_aac::decode::usac::{ChannelEvidence, Windowing};

use crate::{
    aac_evidence::{append_windows, plot},
    audio::Access,
    errors::AudioIssue,
};

pub(super) fn build(
    access: &Access<'_>,
    layout: &ChannelLayout,
    channels: Vec<ChannelEvidence>,
) -> Result<AudioProbe, AudioIssue> {
    if channels.len() != layout.len() {
        return Err(AudioIssue::InvalidUnit);
    }
    let mut regions = Vec::with_capacity(channels.len());
    let mut windows = Vec::with_capacity(channels.len());
    for (channel, ch) in channels.into_iter().enumerate() {
        append_windows(
            &mut windows,
            access,
            channel,
            &ch.windowed,
            &ch.overlap,
            ch.windows,
        )?;
        let n = ch.spectrum.len();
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
    Ok(AudioProbe {
        integer_pcm: None,
        title: "USAC",
        fields: vec![("Core channels", layout.len().to_string())],
        // The leading independence flag belongs to the outer AU.
        sources: access.origins(0..1)?,
        synthesis: Some(AudioSynthesis {
            transform: "Inverse MDCT, window and overlap-add",
            history: "The prior tail comes from the preceding transform or embedded pre-roll. Element ranges identify the measured blocks. Noise, prediction and window state can depend on earlier inputs.",
        }),
        truncated: false,
        regions,
        windows,
    })
}
