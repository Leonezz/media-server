//! Project the final time-scaling mix without attributing a corrected
//! sample to the original IMDCT window, even if both happen to be silent.
use std::collections::HashSet;

use codec_ac3::decode::{TransientPhase, TransientSegment, TransientSource};

use super::*;

type Samples = AudioWindow<Box<[f32]>>;

fn push(evidence: &mut BlockEvidence, window: Samples) {
    let wrap = |term: AudioTerm<Box<[f32]>>| AudioTerm {
        value: AudioWindowValues::F32(term.value),
        sources: term.sources,
    };
    evidence.windows.push(AudioWindow {
        kind: window.kind,
        channel: window.channel,
        first_sample: window.first_sample,
        current: wrap(window.current),
        previous: window.previous.map(wrap),
    });
}

fn origins(access: &Access<'_>, source: TransientSource) -> Result<Vec<AudioOrigin>, AudioIssue> {
    if source.inputs_back == 0 {
        return access.origins(source.bits);
    }
    access
        .prior(source.inputs_back)?
        .ok_or(AudioIssue::History(access.frame.id.0))?
        .origins(source.bits)
}

// Overlap partners often share AHT or coupling fields. Preserve first
// occurrence order, including the physical order of fragmented fields.
fn unique(origins: &mut Vec<AudioOrigin>) {
    let mut seen = HashSet::with_capacity(origins.len());
    origins.retain(|s| seen.insert((s.frame_id, s.bits.clone())));
}

fn unmodified(window: &Samples, range: Range<usize>) -> Samples {
    let term = |part: &AudioTerm<Box<[f32]>>| AudioTerm {
        value: Box::from(&part.value[range.clone()]),
        sources: part.sources.clone(),
    };
    AudioWindow {
        kind: window.kind,
        channel: window.channel,
        first_sample: window.first_sample + range.start,
        current: term(&window.current),
        previous: window.previous.as_ref().map(term),
    }
}

pub(super) fn append(
    evidence: &mut BlockEvidence,
    access: &Access<'_>,
    layout: &ChannelLayout,
    window: Samples,
    segments: Vec<TransientSegment>,
) -> Result<(), AudioIssue> {
    if segments.is_empty() {
        push(evidence, window);
        return Ok(());
    }
    let mut next = 0;
    for part in segments {
        if next < part.samples.start {
            push(evidence, unmodified(&window, next..part.samples.start));
        }
        next = part.samples.end;
        let channel = window.channel;
        let first_sample = window.first_sample + part.samples.start;
        let mut current = origins(access, part.parameters)?;
        // During full replacement the original PCM contributes precisely
        // zero. The control fields alone determine that zero term.
        if part.phase != TransientPhase::Replace {
            current.extend_from_slice(&window.current.sources);
            if let Some(previous) = &window.previous {
                current.extend_from_slice(&previous.sources);
            }
        }
        let mut delayed = Vec::new();
        for block in part.sources {
            delayed.extend(origins(access, block)?);
        }
        unique(&mut current);
        unique(&mut delayed);
        let mut sources = current.clone();
        sources.extend_from_slice(&delayed);
        unique(&mut sources);
        let phase = match part.phase {
            TransientPhase::FadeIn => "Fade into earlier PCM",
            TransientPhase::Replace => "Earlier PCM only",
            TransientPhase::FadeOut => "Fade back to original PCM",
        };
        evidence.regions.push(AudioRegion {
            sample_codes: None,
            channels: AudioChannels::Output(channel),
            label: format!(
                "Block {} · {} · Transient pre-noise",
                window.first_sample / 256,
                layout.label(channel)
            ),
            samples: first_sample..window.first_sample + next,
            fields: vec![
                ("Transient location", format!("{} samples", part.location)),
                ("Time scaling length", format!("{} samples", part.length)),
                ("PCM delay", format!("{} samples", part.delay)),
                ("Final mix", phase.into()),
            ],
            sources,
            series: Vec::new(),
        });
        push(
            evidence,
            AudioWindow {
                kind: AudioWindowKind::TimeScaling,
                channel,
                first_sample,
                current: AudioTerm {
                    value: part.original.into_boxed_slice(),
                    sources: current.into(),
                },
                previous: Some(AudioTerm {
                    value: part.delayed.into_boxed_slice(),
                    sources: delayed.into(),
                }),
            },
        );
    }
    let end = window.current.value.len();
    if next < end {
        push(evidence, unmodified(&window, next..end));
    }
    Ok(())
}
