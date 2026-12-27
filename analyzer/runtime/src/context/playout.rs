//! Optional device samples for a completed analysis window. A timestamp
//! hole never authorizes concealment. Only the codec knows whether it read
//! a timed empty frame, a short payload or a damaged packet.

use super::{
    AudioContextError, FULL_RESOLUTION_PLANES, MAX_TRACK_ENTRIES, Stamp, check_cancelled,
    measured_window,
};
use analyzer_core::{AnalysisSession, FrameId, SourceId};
use analyzer_playback::{
    AudioContext, AudioCursor, AudioPlayout, DecodeError, GapSource, PlayoutChunk, PlayoutGap,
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

// Measurement owns the placement of every decoded packet. A skipped
// record only acquires a duration when the listening decoder reads it.
pub(super) enum Slot {
    Priming,
    Placed { offset: i64, samples: Range<usize> },
    Skipped,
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

    // Resolve only measurements here. Never preempt a skipped record
    // using a rounded timestamp: it might contain just a few audible
    // samples and still advance the clock by an entire packet.
    fn finish(mut self, mut end: usize) -> Vec<(Stamp, Slot)> {
        for (_, slot) in self.steps.iter_mut().rev() {
            if let Slot::Placed { samples, .. } = slot {
                samples.end = samples.end.min(end);
                if Range::is_empty(samples) {
                    *slot = Slot::Priming;
                } else {
                    end = samples.start;
                }
            }
        }
        self.steps
    }
}

fn audible_start(offset: i64, trim: usize) -> usize {
    offset.saturating_add_unsigned(trim as u64).max(0) as usize
}

// Each packet is placed once in decode order, before the next timestamp
// is quantized. An overlap can revoke provisional device output, but
// never rewrites the analysis timeline or rewinds the codec.
#[derive(Default)]
struct Clock {
    end: usize,
    prior_length: usize,
    // Later unmeasured packets cannot usurp the selection, a measured
    // placement, or a known short/damaged interval.
    protected: usize,
    regions: Vec<Owner>,
}

// Multiple input signals can contribute overlapping rows in arbitrary
// order. Keep one clip point per owner and apply it once at the end.
struct Owner {
    first: usize,
    samples: Range<usize>,
}

impl Clock {
    fn place(
        &mut self,
        output: &mut PreparedPlayout,
        samples: Range<usize>,
        length: usize,
        protect_until: usize,
    ) {
        let start = samples.start;
        if start < self.end {
            let at = self
                .regions
                .partition_point(|owner| owner.samples.start < start);
            if let Some(owner) = self.regions.get(at) {
                output.regions.truncate(owner.first);
                self.regions.truncate(at);
            }
            if let Some(owner) = self.regions.last_mut() {
                owner.samples.end = owner.samples.end.min(start);
            }
            output.truncate(start);
        }
        self.end = samples.end;
        self.prior_length = length;
        self.protected = self
            .protected
            .min(start)
            .max(protect_until.min(samples.end));
    }

    fn finish(self, output: &mut PreparedPlayout) {
        let mut limit = output.regions.len();
        for owner in self.regions.into_iter().rev() {
            let end = owner.samples.end;
            for r in &mut output.regions[owner.first..limit] {
                r.gap.samples.end = r.gap.samples.end.min(end);
                if let Some(synth) = &mut r.gap.synthesized {
                    synth.end = synth.end.min(end);
                    if Range::is_empty(synth) {
                        r.gap.synthesized = None;
                    }
                }
            }
            limit = owner.first;
        }
        output.regions.retain(|r| !r.gap.samples.is_empty());
    }
}

struct Placement {
    offset: i64,
    samples: Range<usize>,
    protect_until: usize,
}

/// A lazy recipe for the exact window the user measured. No signal
/// history is prepared until the user explicitly requests listening.
pub struct PlayoutPlan {
    source: SourceId,
    revision: u64,
    selected: FrameId,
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
            selected,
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
        let mut clock = Clock::default();
        let rate = self.data.pcm.sample_rate;
        for (stamp, slot) in &self.steps {
            check_cancelled(cancelled)?;
            let packet = match decoder
                .play_packet(session, stamp.id, &mut || cancelled.load(Ordering::Relaxed))
            {
                Ok(packet) => Some(packet),
                Err(DecodeError::Cancelled) => return Err(AudioContextError::Cancelled),
                // Failure to reproduce a measured frame invalidates this
                // pass. Keep its typed cause without touching the analysis.
                Err(error) if !self.data.frame_spans(stamp.id).is_empty() => {
                    return Err(error).ctx(AudioContextError::PlayoutDecode, |e| {
                        frame!("audio.playout.decode", frame_id = stamp.id.0)
                            .with_reason(e.diagnostic())
                    });
                }
                // An unreadable record can bound another packet's output,
                // never authorize replacement or seed subsequent prediction.
                Err(error) => {
                    output.first_failure.get_or_insert((stamp.id, error));
                    decoder = (self.create)();
                    None
                }
            };
            if let Some(packet) = &packet {
                if !packet.valid() {
                    return Err(AudioContextError::UnsupportedPcm {
                        frame: stamp.id,
                        sample_rate: packet.sample_rate,
                        channels: packet.layout.len(),
                    });
                }
                if packet.sample_rate != rate || packet.layout != self.data.pcm.layout {
                    clock.prior_length = 0;
                    continue;
                }
            }
            let length = packet
                .as_ref()
                .map_or(0, |p| p.samples.len() / p.layout.len());
            let placement = match slot {
                Slot::Priming => None,
                Slot::Placed { offset, samples } => Some(Placement {
                    offset: *offset,
                    samples: samples.clone(),
                    protect_until: samples.end,
                }),
                Slot::Skipped => self.skipped(session, &clock, *stamp, packet.as_ref()),
            };
            let Some(Placement {
                offset,
                samples,
                protect_until,
            }) = placement
            else {
                if packet.is_none() {
                    clock.prior_length = 0;
                }
                continue;
            };
            clock.place(&mut output, samples.clone(), length, protect_until);
            if let Some(packet) = packet
                && !packet.gaps.is_empty()
            {
                let first = output.regions.len();
                output.append(stamp.id, offset, samples.clone(), packet, cancelled)?;
                if first < output.regions.len() {
                    clock.regions.push(Owner { first, samples });
                }
            }
        }
        check_cancelled(cancelled)?;
        clock.finish(&mut output);
        Ok(output)
    }

    fn skipped(
        &self,
        session: &AnalysisSession,
        clock: &Clock,
        stamp: Stamp,
        packet: Option<&PlayoutChunk>,
    ) -> Option<Placement> {
        let rate = self.data.pcm.sample_rate;
        let audible = session
            .queries()
            .container()
            .and_then(|c| c.audible_samples(stamp.id, rate));
        if audible.as_ref().is_some_and(Range::is_empty) {
            return None;
        }
        let offset = stamp.offset(self.data.start_us, rate, clock.end, clock.prior_length);
        let position = |n| audible_start(offset, n).min(self.data.samples());
        let floor = if stamp.id > self.selected {
            clock.protected
        } else {
            0
        };
        let Some(p) = packet else {
            // A declared duration can protect damaged audio, never authorize
            // synthesis. With no duration, end the previous claim at the PTS.
            let range = audible.unwrap_or_else(|| {
                let duration = session.audio_duration_us(stamp.id).unwrap_or(0);
                0..super::sample_offset(duration.min(1_000_000) as i64, 0, rate) as usize
            });
            let start = position(range.start).max(floor);
            let end = position(range.end);
            if end < start || (end == start && !range.is_empty()) {
                return None;
            }
            return Some(Placement {
                offset,
                samples: start..end,
                protect_until: end,
            });
        };
        let length = p.samples.len() / p.layout.len();
        let audible = audible.unwrap_or(0..length);
        let start = position(audible.start.min(length)).max(floor);
        let end = position(audible.end.min(length));
        if start >= end {
            return None;
        }
        let protect_until = if stamp.id == self.selected {
            end
        } else {
            p.gaps
                .iter()
                .filter(|gap| {
                    matches!(gap.source, GapSource::ShortFrame { .. })
                        && gap.samples.start < audible.end
                })
                .map(|gap| position(gap.samples.end))
                .max()
                .unwrap_or(0)
        };
        Some(Placement {
            offset,
            samples: start..end,
            protect_until,
        })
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
    // Patches and synthesized unions are ordered and disjoint. Revoke
    // wholly superseded intervals and shorten at most one at the cut.
    fn truncate(&mut self, end: usize) {
        let keep = self.patches.partition_point(|p| p.samples.start < end);
        self.patches.truncate(keep);
        if let Some(p) = self.patches.last_mut()
            && p.samples.end > end
        {
            p.samples.end = end;
            p.values
                .truncate(p.samples.len() * self.data.pcm.layout.len());
            if p.values.capacity() / 2 > p.values.len() {
                p.values.shrink_to_fit();
            }
        }
        let keep = self.synthesized.partition_point(|r| r.start < end);
        self.synthesized.truncate(keep);
        if let Some(r) = self.synthesized.last_mut() {
            r.end = r.end.min(end);
        }
    }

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
            us: 19_800 + i64::from(n) * 200,
            resolution_us: 1_000,
        };
        replay.record(stamp(0), Slot::Skipped);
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
        assert!(matches!(steps[0].1, Slot::Skipped));
        assert!(matches!(steps[2].1, Slot::Priming));
        assert!(matches!(&steps[3].1, Slot::Placed{samples,..} if samples.start==960));
    }
}
