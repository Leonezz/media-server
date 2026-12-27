//! Optional device samples for a completed analysis window. A timestamp
//! hole never authorizes concealment. Only the codec knows whether it read
//! a timed empty frame, a short payload or a damaged packet.

use super::{
    AudioContextError, FULL_RESOLUTION_PLANES, MAX_TRACK_ENTRIES, Stamp, check_cancelled,
    measured_window, sample_offset,
};
use analyzer_core::{AnalysisSession, FrameId, SourceId};
use analyzer_playback::{
    AudioContext, AudioCursor, AudioPlayout, DecodeError, PlayoutChunk, PlayoutGap,
};
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

// Count retained signal descriptions separately from PCM. A projection
// can have many more input streams than interleaved output channels.
const MAX_REGIONS: usize = MAX_TRACK_ENTRIES * FULL_RESOLUTION_PLANES;

/// A lazy recipe for the exact window the user measured. No signal
/// history is prepared until the user explicitly requests listening.
pub struct PlayoutPlan {
    source: SourceId,
    revision: u64,
    stamps: Vec<Stamp>,
    create: fn() -> Box<dyn AudioPlayout>,
    data: Arc<AudioContext>,
}

impl std::fmt::Debug for PlayoutPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlayoutPlan")
            .field("records", &self.stamps.len())
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

/// Analyze exactly as for export. Retain the bounded packet list only if
/// this provider has a listening path and there is an actual display gap.
pub fn analyze_audio_preview(
    cursor: AudioCursor,
    session: &AnalysisSession,
    selected: FrameId,
    seconds: u32,
    cancelled: &AtomicBool,
) -> Result<(Arc<AudioContext>, Option<PlayoutPlan>), AudioContextError> {
    let factory = session
        .frame(selected)
        .and_then(|f| f.codec.id())
        .and_then(|codec| cursor.playout_factory(codec));
    let (data, stamps) = measured_window(cursor, session, selected, seconds, cancelled)?;
    let data = Arc::new(data);
    let plan = factory
        .filter(|_| !data.pcm.gaps.is_empty())
        .map(|create| PlayoutPlan {
            source: session.source_id,
            revision: session.revision,
            stamps,
            create,
            data: data.clone(),
        });
    Ok((data, plan))
}

/// One input signal, clipped to unmeasured samples in the final window.
/// The local index identifies the first missing sample in the access unit.
/// Both ranges in `gap` use window coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayoutRegion {
    pub frame: FrameId,
    pub first_sample: usize,
    pub gap: PlayoutGap,
}

struct Patch {
    samples: Range<usize>,
    values: Vec<f32>,
}

/// Device-only substitutions, independent of all measured spans and PCM.
pub struct PreparedPlayout {
    data: Arc<AudioContext>,
    patches: Vec<Patch>,
    regions: Vec<PlayoutRegion>,
    synthesized: Vec<Range<usize>>,
    first_failure: Option<(FrameId, DecodeError)>,
}

impl PreparedPlayout {
    pub fn belongs_to(&self, data: &Arc<AudioContext>) -> bool {
        Arc::ptr_eq(&self.data, data)
    }

    /// The first damaged or unreadable record in this pass. It is left
    /// untouched, even when other packets have usable listening samples.
    pub fn first_failure(&self) -> Option<(FrameId, &DecodeError)> {
        self.first_failure.as_ref().map(|(id, e)| (*id, e))
    }

    pub fn regions(&self) -> &[PlayoutRegion] {
        &self.regions
    }

    /// Count sample instants once even when several streams contribute.
    pub fn synthesized_samples(&self, selection: Range<usize>) -> usize {
        let start = self
            .synthesized
            .partition_point(|r| r.end <= selection.start);
        self.synthesized[start..]
            .iter()
            .take_while(|r| r.start < selection.end)
            .map(|r| {
                r.end
                    .min(selection.end)
                    .saturating_sub(r.start.max(selection.start))
            })
            .sum()
    }

    /// Called by the device mixer. No decoding, locks or allocation.
    pub fn replacement(&self, sample: usize) -> Option<&[f32]> {
        let index = self.patches.partition_point(|p| p.samples.end <= sample);
        let patch = self.patches.get(index)?;
        let stride = self.data.pcm.layout.len();
        let start = sample.checked_sub(patch.samples.start)? * stride;
        patch.values.get(start..start + stride)
    }
}

impl PlayoutPlan {
    pub fn prepare(
        &self,
        session: &AnalysisSession,
        cancelled: &AtomicBool,
    ) -> Result<PreparedPlayout, AudioContextError> {
        check_cancelled(cancelled)?;
        if self.source != session.source_id
            || (self.revision != session.revision && !session.extends_revision(self.revision))
        {
            return Err(AudioContextError::Cancelled);
        }
        let mut decoder = (self.create)();
        let mut output = PreparedPlayout {
            data: self.data.clone(),
            patches: Vec::new(),
            regions: Vec::new(),
            synthesized: Vec::new(),
            first_failure: None,
        };
        for (i, &stamp) in self.stamps.iter().enumerate() {
            check_cancelled(cancelled)?;
            let packet = match decoder
                .play_packet(session, stamp.id, &mut || cancelled.load(Ordering::Relaxed))
            {
                Ok(packet) => packet,
                Err(DecodeError::Cancelled) => return Err(AudioContextError::Cancelled),
                // Failure to reproduce a measured frame invalidates this
                // pass. Keep its typed cause without touching the analysis.
                Err(error) if !self.data.frame_spans(stamp.id).is_empty() => {
                    return Err(error).ctx(AudioContextError::PlayoutDecode, |e| {
                        frame!("audio.playout.decode", frame_id = stamp.id.0)
                            .with_reason(e.diagnostic())
                    });
                }
                // An already unreadable record is not confirmation of
                // loss. Keep the first cause and start a new history.
                Err(error) => {
                    output.first_failure.get_or_insert((stamp.id, error));
                    decoder = (self.create)();
                    continue;
                }
            };
            if !packet.valid() {
                return Err(AudioContextError::UnsupportedPcm {
                    frame: stamp.id,
                    sample_rate: packet.sample_rate,
                    channels: packet.layout.len(),
                });
            }
            if packet.gaps.is_empty()
                || packet.sample_rate != self.data.pcm.sample_rate
                || packet.layout != self.data.pcm.layout
            {
                continue;
            }
            output.append(session, stamp, self.stamps.get(i + 1), packet, cancelled)?;
        }
        check_cancelled(cancelled)?;
        Ok(output)
    }
}

fn merge(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if let Some(last) = ranges.last_mut()
        && last.end >= range.start
    {
        last.end = last.end.max(range.end);
    } else {
        ranges.push(range);
    }
}

impl PreparedPlayout {
    fn append(
        &mut self,
        session: &AnalysisSession,
        stamp: Stamp,
        next: Option<&Stamp>,
        packet: PlayoutChunk,
        cancelled: &AtomicBool,
    ) -> Result<(), AudioContextError> {
        let data = &self.data;
        let rate = packet.sample_rate;
        let stride = packet.layout.len();
        let length = packet.samples.len() / stride;
        let audible = session
            .queries()
            .container()
            .and_then(|container| container.audible_samples(stamp.id, rate))
            .unwrap_or(0..length);
        // Use the actual measured placement after tolerance and overlap
        // resolution. A wholly missing packet has no span. In that case
        // use its own indexed start and never cross the next record.
        let first = data.frame_spans(stamp.id).first();
        let offset = first.map_or_else(
            || sample_offset(stamp.us, data.start_us, rate),
            |span| span.samples.start as i64 - span.first_sample as i64,
        );
        let mut limit = data.samples();
        if first.is_none()
            && let Some(next) = next
        {
            limit = limit.min(sample_offset(next.us, data.start_us, rate).max(0) as usize);
        }
        let position = |local: usize| (offset + local as i64).max(0) as usize;
        let prior = self.patches.last().map_or(0, |p| p.samples.end);
        let mut holes = Vec::new();
        let mut filled = Vec::new();
        for gap in packet.gaps {
            check_cancelled(cancelled)?;
            let start = prior.max(position(gap.samples.start.max(audible.start.min(length))));
            let end = limit.min(position(gap.samples.end.min(audible.end)));
            if start >= end {
                continue;
            }
            // Intersect only with the measured mask, never deriving a
            // replacement from a discontinuity or the display's padded tail.
            let at = data.pcm.gaps.partition_point(|hole| hole.end <= start);
            for hole in data.pcm.gaps[at..]
                .iter()
                .take_while(|hole| hole.start < end)
            {
                if self.regions.len() >= MAX_REGIONS {
                    return Err(AudioContextError::PlayoutLimit(stamp.id));
                }
                let samples = hole.start.max(start)..hole.end.min(end);
                let synthesized = gap
                    .synthesized
                    .as_ref()
                    .map(|r| samples.start..samples.end.min(position(r.end)))
                    .filter(|r| !r.is_empty());
                if let Some(prefix) = &synthesized {
                    filled.push(prefix.clone());
                }
                holes.push(samples.clone());
                self.regions.push(PlayoutRegion {
                    frame: stamp.id,
                    first_sample: (samples.start as i64 - offset) as usize,
                    gap: PlayoutGap {
                        samples,
                        synthesized,
                        ..gap.clone()
                    },
                });
            }
        }
        // Signal order may differ from time order. Copy the already mapped
        // rows once, even for simultaneous losses in a dense projection.
        holes.sort_unstable_by_key(|r| r.start);
        filled.sort_unstable_by_key(|r| r.start);
        for range in filled {
            merge(&mut self.synthesized, range);
        }
        let mut merged = Vec::new();
        for range in holes {
            merge(&mut merged, range);
        }
        for samples in merged {
            let begin = (samples.start as i64 - offset) as usize * stride;
            let end = begin + samples.len() * stride;
            self.patches.push(Patch {
                samples,
                values: packet.samples[begin..end].to_vec(),
            });
        }
        Ok(())
    }
}
