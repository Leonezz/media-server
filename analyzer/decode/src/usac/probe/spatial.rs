//! Decode-order core positions, SBR packets and output speakers use
//! different indices for a spatial pair. Follow the renderer's mapping.
use super::{
    Access, AudioChannels, AudioIssue, AudioRegion, ChannelLayout, WindowInput, current,
    input_origins,
};
use analyzer_playback::{AudioSharing, AudioSynthesis};
use codec_aac::decode::usac::SpatialEvidence;

pub(super) enum Route<'a> {
    Direct(usize),
    Downmix(&'a SpatialEvidence),
    UnusedResidual,
}

pub(super) fn routes(
    spatial: &[SpatialEvidence],
    cores: usize,
    outputs: usize,
) -> Result<Vec<Route<'_>>, AudioIssue> {
    let mut routes = Vec::with_capacity(cores);
    let mut output = 0;
    for pair in spatial {
        if pair.first_core < routes.len()
            || pair.first_core >= cores
            || pair.first_output >= outputs
        {
            return Err(AudioIssue::InvalidUnit);
        }
        while routes.len() < pair.first_core {
            routes.push(Route::Direct(output));
            output += 1;
        }
        if pair.first_output != output {
            return Err(AudioIssue::InvalidUnit);
        }
        routes.push(Route::Downmix(pair));
        if pair.config.residual.is_some() {
            routes.push(Route::UnusedResidual);
        }
        output += 2;
    }
    while routes.len() < cores {
        routes.push(Route::Direct(output));
        output += 1;
    }
    if routes.len() != cores || output != outputs {
        return Err(AudioIssue::InvalidUnit);
    }
    Ok(routes)
}

pub(super) fn shared(first: usize) -> AudioChannels {
    AudioChannels::routed([first, first + 1], AudioSharing::MpegSurround)
}

pub(super) fn region(
    access: &Access<'_>,
    layout: &ChannelLayout,
    pair: &SpatialEvidence,
    n: usize,
    inputs: &mut Vec<WindowInput>,
) -> Result<AudioRegion, AudioIssue> {
    let first = pair.first_output;
    let mut sources = access.origins(pair.bits.clone())?;
    inputs.push(current(pair.bits.clone()));
    let history = if let Some(previous) = &pair.previous {
        sources.extend(input_origins(access, previous.clone())?);
        inputs.push(previous.clone());
        if previous.inputs_back == 0 {
            "Embedded pre-roll"
        } else {
            "Previous access unit"
        }
    } else {
        "Startup silence"
    };
    Ok(AudioRegion {
        channels: shared(first),
        label: format!(
            "MPEG Surround 2-1-2 · {} + {}",
            layout.label(first),
            layout.label(first + 1)
        ),
        samples: 0..n,
        sources,
        fields: vec![
            ("Parameter sets", pair.sets.to_string()),
            (
                "Parameter bands",
                pair.config.bs_freq_res.bands().to_string(),
            ),
            (
                "Downmix gain index",
                pair.config.bs_fixed_gain_dmx.to_string(),
            ),
            (
                "Decorrelation mode",
                u8::from(pair.config.bs_decorr_config).to_string(),
            ),
            ("Spatial history", history.into()),
        ],
        series: Vec::new(),
        sample_codes: None,
    })
}

pub(super) const SYNTHESIS: AudioSynthesis = AudioSynthesis {
    transform: "USAC core synthesis, spectral band replication, MPEG Surround 2-1-2 and QMF synthesis",
    history: "Spatial pairs share a downmix and replicated bands. Each pair keeps its own hybrid filter, decorrelation and mixing history.",
};
