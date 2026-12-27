//! Physical origins of the two granules still feeding the synthesis bank.
//! A reservoir-only frame can supply bytes, but never a window tail.

use std::{collections::VecDeque, sync::Arc};

use analyzer_core::FrameId;
use analyzer_playback::{
    AudioOrigin, AudioSharing, AudioTerm, AudioWindow, AudioWindowKind, AudioWindowValues,
};
use codec_mp3::{
    Mp3Config,
    decode::{ChannelEvidence, DecodedFrame, GranuleWindow, SourceSegment},
};

use super::{Access, AudioIssue, origins};

pub(super) fn warmup(config: Mp3Config) -> usize {
    2 * GranuleWindow::SAMPLES / config.samples_per_frame() as usize
}

struct Frame {
    id: FrameId,
    channels: Vec<ChannelEvidence>,
    sources: Vec<SourceSegment>,
}

#[derive(Default)]
pub(super) struct History {
    // One MPEG-1 frame or two LSF frames, newest first. Move the already
    // decoded metadata here. No PCM, frame payload or arena is retained.
    frames: VecDeque<Frame>,
}

type Outputs = Vec<Arc<[AudioOrigin]>>;

impl History {
    pub(super) fn remember(
        &mut self,
        id: FrameId,
        config: Mp3Config,
        channels: Vec<ChannelEvidence>,
        sources: Vec<SourceSegment>,
    ) {
        self.frames.truncate(warmup(config) - 1);
        self.frames.push_front(Frame {
            id,
            channels,
            sources,
        });
    }

    pub(super) fn windows(
        &self,
        access: &Access<'_>,
        output: &DecodedFrame,
        terms: &[GranuleWindow],
        width: usize,
    ) -> Result<Vec<AudioWindow<AudioWindowValues>>, AudioIssue> {
        let mut prior = VecDeque::new();
        for (back, frame) in self.frames.iter().enumerate().rev() {
            let source = access
                .prior(back + 1)?
                .filter(|earlier| earlier.frame.id == frame.id)
                .ok_or(AudioIssue::InvalidUnit)?;
            for group in frame.channels.chunks_exact(width) {
                prior.push_front(granule(&source, &frame.sources, group)?);
            }
        }

        let mut windows = Vec::new();
        for (gr, group) in output.channels.chunks_exact(width).enumerate() {
            let current = granule(access, &output.sources, group)?;
            for (channel, sources) in current.iter().enumerate() {
                let part = &terms[gr * width + channel];
                let recent = prior.front().map(|g| &g[channel]);
                let older = prior.get(1).map(|g| &g[channel]);
                if let (Some(recent), Some(older)) = (recent, older) {
                    // An older delay slot contains both the last granule's
                    // head and the penultimate granule's overlap. At slot
                    // 15, every delayed slot has been overwritten.
                    let end = GranuleWindow::TWO_GRANULE_SAMPLES;
                    // gr1 can reuse gr0 scalefactors across reservoir
                    // fragments. Keep them separately once gr0 expires.
                    let combined = recent
                        .iter()
                        .filter(|src| !older.iter().any(|part| part.covers(src)))
                        .chain(older.iter())
                        .cloned()
                        .collect::<Arc<[_]>>();
                    windows.push(window(part, gr, channel, sources, Some(&combined), 0..end));
                    windows.push(window(
                        part,
                        gr,
                        channel,
                        sources,
                        Some(recent),
                        end..GranuleWindow::SAMPLES,
                    ));
                    continue;
                }
                windows.push(window(
                    part,
                    gr,
                    channel,
                    sources,
                    recent,
                    0..GranuleWindow::SAMPLES,
                ));
            }
            prior.truncate(1);
            prior.push_front(current);
        }
        Ok(windows)
    }
}

fn window(
    values: &GranuleWindow,
    granule: usize,
    channel: usize,
    current: &Arc<[AudioOrigin]>,
    previous: Option<&Arc<[AudioOrigin]>>,
    range: std::ops::Range<usize>,
) -> AudioWindow<AudioWindowValues> {
    AudioWindow {
        kind: AudioWindowKind::OverlapAdd,
        channel,
        first_sample: granule * GranuleWindow::SAMPLES + range.start,
        current: AudioTerm {
            value: AudioWindowValues::F64(values.current[range.clone()].into()),
            sources: current.clone(),
        },
        previous: previous.map(|sources| AudioTerm {
            value: AudioWindowValues::F64(values.history[range].into()),
            sources: sources.clone(),
        }),
    }
}

pub(super) fn channel_origins(
    access: &Access<'_>,
    segments: &[SourceSegment],
    ch: &ChannelEvidence,
) -> Result<(Vec<AudioOrigin>, usize), AudioIssue> {
    let mut sources = Vec::new();
    let mut reused = 0;
    for bits in ch.reused_scalefactor_bits() {
        reused += bits.len();
        sources.extend(origins(access, segments, bits)?);
    }
    sources.extend(origins(access, segments, ch.main_data_bits.clone())?);
    Ok((sources, reused))
}

pub(super) fn sharing(group: &[ChannelEvidence]) -> Option<AudioSharing> {
    let bands = || group.iter().flat_map(|ch| &ch.bands);
    AudioSharing::stereo(bands().any(|b| b.mid_side), bands().any(|b| b.intensity))
}

fn granule(
    access: &Access<'_>,
    segments: &[SourceSegment],
    group: &[ChannelEvidence],
) -> Result<Outputs, AudioIssue> {
    let mut outputs = Outputs::with_capacity(group.len());
    for ch in group {
        // A channel with part2_3_length == 0 still has side information.
        let mut sources = access.origins(ch.side_info_bits.clone())?;
        sources.extend(channel_origins(access, segments, ch)?.0);
        outputs.push(Arc::from(sources));
    }
    if sharing(group).is_some() {
        let both = outputs
            .iter()
            .flat_map(|o| o.iter().cloned())
            .collect::<Arc<[_]>>();
        outputs.fill(both);
    }
    Ok(outputs)
}
