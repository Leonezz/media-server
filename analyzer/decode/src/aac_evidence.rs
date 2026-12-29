//! Project AAC-family filterbank measurements onto the original recording.
//! The codec supplies transform ownership and support intervals. This layer
//! only resolves physical samples and preserves fragment boundaries.
use analyzer_playback::{AudioSeries, AudioTerm, AudioWindow, AudioWindowKind, AudioWindowValues};
use codec_aac::decode::{WindowInput, WindowSpan};

use crate::{audio::Access, errors::AudioIssue};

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
