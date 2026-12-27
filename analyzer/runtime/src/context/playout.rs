//! Optional device samples for a completed analysis window. A timestamp
//! hole never authorizes concealment. Only the codec knows whether it read
//! a timed empty frame, a short payload or a damaged packet.

use super::{
    AudioContextError, FULL_RESOLUTION_PLANES, MAX_TRACK_ENTRIES, Stamp, check_cancelled,
    measured_window,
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

// Keep the timeline's own placement decisions. A hole in the final PCM
// mask does not identify the packet that owns the hole.
pub(super) enum Slot {
    Priming,
    Placed { offset: i64, samples: Range<usize> },
    Skipped { cut: Option<Cut> },
}

// A selected but unreadable packet can exclude earlier substitutions.
// Retain both its original offset and its first audible position. Snapping
// again after the previous owner is cut would apply a short trim twice.
pub(super) struct Cut {
    offset: i64,
    start: usize,
}

impl Slot {
    pub(super) fn skipped(
        stamp: Stamp,
        selected: FrameId,
        session: &AnalysisSession,
        origin: i64,
        pcm: &analyzer_playback::DecodedAudioChunk,
        prior_length: usize,
    ) -> Self {
        if stamp.id > selected || pcm.samples.is_empty() {
            return Self::Skipped { cut: None };
        }
        let rate = pcm.sample_rate;
        let written = pcm.samples.len() / pcm.layout.len();
        let offset = stamp.offset(origin, rate, written, prior_length);
        let audible = session
            .queries()
            .container()
            .and_then(|c| c.audible_samples(stamp.id, rate));
        if audible.as_ref().is_some_and(Range::is_empty) {
            return Self::Priming;
        }
        let trim = audible.map_or(0, |range| range.start);
        let start = offset.saturating_add_unsigned(trim as u64).max(0) as usize;
        Self::Skipped {
            cut: Some(Cut { offset, start }),
        }
    }
}

#[derive(Default)]
pub(super) struct Replay {
    steps: Vec<(Stamp, Slot)>,
}

impl Replay {
    pub(super) fn record(&mut self, stamp: Stamp, slot: Slot) {
        self.steps.push((stamp, slot));
    }

    pub(super) fn clear(&mut self) {
        self.steps.clear();
    }

    // A later selection can truncate multiple preceding packets, even
    // removing their last measured span. Resolve every cut in one pass.
    fn finish(mut self, mut end: usize) -> Vec<(Stamp, Slot)> {
        for (_, slot) in self.steps.iter_mut().rev() {
            match slot {
                Slot::Placed { samples, .. } => {
                    samples.end = samples.end.min(end);
                    samples.start = samples.start.min(end);
                    end = samples.start;
                }
                Slot::Skipped { cut: Some(cut) } if cut.start >= end => *slot = Slot::Priming,
                Slot::Skipped { cut: Some(cut) } => end = cut.start,
                Slot::Skipped { cut: None } | Slot::Priming => {}
            }
        }
        self.steps
    }
}

// A fully skipped packet has no measured length. Only its nearest
// audible successor may follow the provisional end within clock tolerance.
// The next fixed placement or later selection remains a hard bound.
struct Boundary {
    fixed: usize,
    next: Option<(Stamp, usize)>,
}

impl Boundary {
    fn limit(&self, origin: i64, rate: u32, stop: usize, length: usize) -> usize {
        let Some((stamp, trim)) = self.next else {
            return self.fixed;
        };
        let offset = stamp.offset(origin, rate, stop, length);
        self.fixed
            .min(offset.saturating_add_unsigned(trim as u64).max(0) as usize)
    }
}

fn bounded_steps(
    steps: &[(Stamp, Slot)],
    window_end: usize,
    audible: impl Fn(FrameId) -> Option<Range<usize>>,
) -> impl Iterator<Item = (Stamp, &Slot, Boundary)> {
    // Each cursor advances once through the same bounded list. Priming
    // and clipped records still seed prediction, but never own samples.
    let mut fixed = steps
        .iter()
        .filter_map(|(stamp, slot)| match slot {
            Slot::Placed { samples, .. } if !samples.is_empty() => Some((stamp.id, samples.start)),
            Slot::Skipped { cut: Some(cut) } => Some((stamp.id, cut.start)),
            _ => None,
        })
        .peekable();
    let mut skipped = steps
        .iter()
        .filter_map(move |(stamp, slot)| {
            if !matches!(slot, Slot::Skipped { .. }) {
                return None;
            }
            match audible(stamp.id) {
                Some(range) if range.is_empty() => None,
                range => Some((*stamp, range.map_or(0, |r| r.start))),
            }
        })
        .peekable();
    steps.iter().map(move |(stamp, slot)| {
        while skipped.next_if(|(s, _)| s.id <= stamp.id).is_some() {}
        while fixed.next_if(|(id, _)| *id <= stamp.id).is_some() {}
        let next = skipped
            .peek()
            .copied()
            .filter(|(s, _)| fixed.peek().is_none_or(|(id, _)| s.id <= *id));
        if let Some((s, _)) = next {
            // This successor will use its snapped offset. Keep the
            // fixed cursor on the first bound beyond it.
            fixed.next_if(|(id, _)| *id == s.id);
        }
        (
            *stamp,
            slot,
            Boundary {
                fixed: fixed.peek().map_or(window_end, |&(_, start)| start),
                next,
            },
        )
    })
}

/// A lazy recipe for the exact window the user measured. No signal
/// history is prepared until the user explicitly requests listening.
pub struct PlayoutPlan {
    source: SourceId,
    revision: u64,
    steps: Vec<(Stamp, Slot)>,
    create: fn() -> Box<dyn AudioPlayout>,
    data: Arc<AudioContext>,
}

impl std::fmt::Debug for PlayoutPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlayoutPlan")
            .field("records", &self.steps.len())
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
    let mut replay = Replay::default();
    let data = Arc::new(measured_window(
        cursor,
        session,
        selected,
        seconds,
        cancelled,
        factory.map(|_| &mut replay),
    )?);
    let plan = factory
        .filter(|_| !data.pcm.gaps.is_empty())
        .map(|create| PlayoutPlan {
            source: session.source_id,
            revision: session.revision,
            steps: replay.finish(data.samples()),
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

    /// A partial loss may still have genuine sound on independent
    /// outputs, even when no input is eligible for synthesis.
    pub fn has_replacement(&self, selection: Range<usize>) -> bool {
        let index = self
            .patches
            .partition_point(|p| p.samples.end <= selection.start);
        !selection.is_empty()
            && self
                .patches
                .get(index)
                .is_some_and(|p| p.samples.start < selection.end)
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
        let mut end = 0;
        let mut prior_length = 0;
        let rate = self.data.pcm.sample_rate;
        let container = session.queries().container();
        let audible = |id| container.and_then(|c| c.audible_samples(id, rate));
        for (stamp, slot, boundary) in bounded_steps(&self.steps, self.data.samples(), audible) {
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
                    prior_length = 0;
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
            if packet.sample_rate != self.data.pcm.sample_rate
                || packet.layout != self.data.pcm.layout
            {
                prior_length = 0;
                continue;
            }
            let length = packet.samples.len() / packet.layout.len();
            let (offset, samples) = match slot {
                Slot::Priming => continue,
                Slot::Placed { offset, samples } => (*offset, samples.clone()),
                Slot::Skipped { cut } => {
                    // An entire timed empty packet yields no measured chunk.
                    // Place it only now, using its own validated length, the
                    // same clock tolerance, and the next packet's boundary.
                    let origin = self.data.start_us;
                    let audible = audible(stamp.id).unwrap_or(0..length);
                    let raw = super::sample_offset(stamp.us, origin, rate);
                    let offset = match cut {
                        Some(cut) if cut.start == end => cut.offset,
                        // The previous packet may already have been cut
                        // at this audible edge. Snapping the timestamp to
                        // that edge would apply a short leading trim twice.
                        _ if raw.saturating_add_unsigned(audible.start as u64) == end as i64 => raw,
                        _ => stamp.offset(origin, rate, end, prior_length),
                    };
                    let position = |n: usize| (offset + n.min(length) as i64).max(0) as usize;
                    let stop = position(audible.end);
                    let limit = boundary.limit(origin, rate, stop, length);
                    (offset, position(audible.start).max(end)..stop.min(limit))
                }
            };
            if samples.is_empty() {
                continue;
            }
            debug_assert!(samples.start >= end);
            end = samples.end;
            prior_length = length;
            if !packet.gaps.is_empty() {
                output.append(stamp.id, offset, samples, packet, cancelled)?;
            }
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
        frame: FrameId,
        offset: i64,
        owned: Range<usize>,
        packet: PlayoutChunk,
        cancelled: &AtomicBool,
    ) -> Result<(), AudioContextError> {
        let data = &self.data;
        let stride = packet.layout.len();
        let position = |local: usize| (offset + local as i64).max(0) as usize;
        let mut holes = Vec::new();
        let mut filled = Vec::new();
        for gap in packet.gaps {
            check_cancelled(cancelled)?;
            let start = owned.start.max(position(gap.samples.start));
            let end = owned.end.min(position(gap.samples.end));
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
                    return Err(AudioContextError::PlayoutLimit(frame));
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
                    frame,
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
            let values = &packet.samples[begin..end];
            // The measured window already contains silence at gaps. Keep
            // provenance for exhausted or unprotected signals without an
            // identical second PCM copy.
            if values.iter().any(|&value| value != 0.) {
                self.patches.push(Patch {
                    samples,
                    values: values.to_vec(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_cannot_cross_a_snapped_placement_after_priming_or_clipping() {
        let mut replay = Replay::default();
        let stamp = |n| Stamp {
            id: FrameId(n),
            us: 20_000 + i64::from(n) * 200,
            resolution_us: 1_000,
        };
        replay.record(stamp(0), Slot::Skipped { cut: None });
        replay.record(stamp(1), Slot::Priming);
        replay.record(
            stamp(2),
            Slot::Placed {
                offset: 989,
                samples: 989..1949,
            },
        );
        replay.record(
            stamp(3),
            Slot::Placed {
                offset: 960,
                samples: 960..2880,
            },
        );
        let steps = replay.finish(2880);
        assert!(matches!(&steps[2].1, Slot::Placed {samples,..} if samples.is_empty()));
        let limits = bounded_steps(&steps, 2880, |_| None)
            .map(|(_, _, boundary)| boundary.fixed)
            .collect::<Vec<_>>();
        assert_eq!(limits, [960, 960, 960, 2880]);
    }
}
