//! Optional device samples for a completed analysis window. A timestamp
//! hole never authorizes concealment. Only the codec knows whether it read
//! a timed empty frame, a short payload or a damaged packet.

mod coverage;
use coverage::{Claim, Coverage, Kind};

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

// Advance in decode order, independently of the final gap ownership.
// A trim can move the audible start backwards without rewinding the codec.
#[derive(Default)]
struct Clock {
    // Cadence uses the packet's natural audible end. A window limit
    // or a later measured overlap can clip output, never the clock.
    end: usize,
    prior_length: usize,
    // An out-of-order packet advances the cadence but cannot make a
    // second, still earlier loss look ordered.
    latest_start: usize,
}

struct Placement {
    offset: i64,
    samples: Range<usize>,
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
        let mut pending = Pending {
            data: &self.data,
            coverage: Coverage::new(self.selected, self.data.pcm.layout.len()),
            regions: Vec::new(),
        };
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
            let audible = session
                .queries()
                .container()
                .and_then(|c| c.audible_samples(stamp.id, rate));
            let placement = match slot {
                Slot::Priming => None,
                Slot::Placed { offset, samples } => Some(Placement {
                    offset: *offset,
                    samples: samples.clone(),
                }),
                Slot::Skipped => {
                    self.skipped(session, &clock, *stamp, packet.as_ref(), audible.clone())
                }
            };
            let Some(placement) = placement else {
                if packet.is_none() {
                    clock.prior_length = 0;
                }
                continue;
            };
            let reversed = placement.samples.start < clock.latest_start;
            // A contiguous packet can explicitly trim its leading samples.
            // Do not fill that cut with a still longer packet from before
            // the preceding one. A genuine overlap has no such clock edge.
            // The measured start may also be clipped by written PCM.
            // Only the container's actual trim can cancel a prior tail.
            if clock.prior_length != 0
                && placement.offset == clock.end as i64
                && let Some(range) = &audible
                && range.start != 0
            {
                let trim_end =
                    audible_start(placement.offset, range.start).min(placement.samples.start);
                pending.coverage.place(
                    Claim {
                        frame: stamp.id,
                        kind: Kind::Trimmed,
                    },
                    clock.end..trim_end,
                    reversed,
                    &[],
                )?;
            }
            let packet_end = audible.map_or(length, |range| range.end.min(length));
            clock = Clock {
                latest_start: clock.latest_start.max(placement.samples.start),
                end: audible_start(placement.offset, packet_end),
                prior_length: length,
            };
            let kind = match (&packet, slot) {
                (None, _) => Kind::Unavailable,
                (_, Slot::Placed { .. }) => Kind::Placed,
                _ => Kind::Empty,
            };
            pending.record(
                Claim {
                    frame: stamp.id,
                    kind,
                },
                placement,
                packet,
                reversed,
                cancelled,
            )?;
        }
        check_cancelled(cancelled)?;
        pending.finish(&mut output, cancelled)?;
        Ok(output)
    }

    fn skipped(
        &self,
        session: &AnalysisSession,
        clock: &Clock,
        stamp: Stamp,
        packet: Option<&PlayoutChunk>,
        audible: Option<Range<usize>>,
    ) -> Option<Placement> {
        let rate = self.data.pcm.sample_rate;
        let offset = stamp.offset(self.data.start_us, rate, clock.end, clock.prior_length);
        let position = |n| audible_start(offset, n).min(self.data.samples());
        let range = match packet {
            Some(p) => {
                let length = p.samples.len() / p.layout.len();
                let range = audible.unwrap_or(0..length);
                range.start.min(length)..range.end.min(length)
            }
            None => audible.unwrap_or_else(|| {
                // A damaged packet may reserve a declared duration. It
                // never supplies samples or evidence of a timed loss.
                let duration = session.audio_duration_us(stamp.id).unwrap_or(0);
                0..super::sample_offset(duration.min(1_000_000) as i64, 0, rate) as usize
            }),
        };
        let samples = position(range.start)..position(range.end);
        (!samples.is_empty()).then_some(Placement { offset, samples })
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

// Different input streams may cover the same output samples. Record each
// signal once, resolve their shared device rows once, and derive both
// queries from the final disjoint ownership intervals.
struct Pending<'a> {
    data: &'a AudioContext,
    coverage: Coverage,
    regions: Vec<PlayoutRegion>,
}

impl Pending<'_> {
    fn record(
        &mut self,
        claim: Claim,
        placement: Placement,
        packet: Option<PlayoutChunk>,
        reversed: bool,
        cancelled: &AtomicBool,
    ) -> Result<(), AudioContextError> {
        let pcm = &self.data.pcm;
        let stride = pcm.layout.len();
        let Placement {
            offset,
            samples: owned,
        } = placement;
        let position = |n| audible_start(offset, n).clamp(owned.start, owned.end);
        let mut edges = Vec::new();
        let Some(packet) = packet else {
            return self.coverage.place(claim, owned, reversed, &[]);
        };
        for gap in packet.gaps {
            check_cancelled(cancelled)?;
            let samples = position(gap.samples.start)..position(gap.samples.end);
            if samples.is_empty() {
                continue;
            }
            if self.regions.len() >= MAX_REGIONS {
                return Err(AudioContextError::PlayoutLimit(claim.frame));
            }
            let short = i32::from(matches!(gap.source, GapSource::ShortFrame { .. }));
            edges.push((samples.start, 1, short));
            edges.push((samples.end, -1, -short));
            let synthesized = gap
                .synthesized
                .as_ref()
                .map(|s| samples.start..position(s.end))
                .filter(|r| !r.is_empty());
            if let Some(prefix) = &synthesized
                && prefix.end < samples.end
            {
                edges.push((prefix.end, 0, 0));
            }
            self.regions.push(PlayoutRegion {
                frame: claim.frame,
                first_sample: (samples.start as i64 - offset) as usize,
                gap: PlayoutGap {
                    samples,
                    synthesized,
                    ..gap
                },
            });
        }
        // Split only at signal boundaries, including the end of a
        // synthesized prefix. Counts handle simultaneous missing inputs.
        edges.sort_unstable_by_key(|e| e.0);
        let (mut active, mut short) = (0, 0);
        let mut start = owned.start;
        for (end, delta, short_delta) in edges {
            if start < end && active > 0 {
                check_cancelled(cancelled)?;
                let kind = if short > 0 {
                    Kind::Unavailable
                } else {
                    claim.kind
                };
                let at = pcm.gaps.partition_point(|hole| hole.end <= start);
                for hole in pcm.gaps[at..].iter().take_while(|hole| hole.start < end) {
                    let samples = hole.start.max(start)..hole.end.min(end);
                    let begin = (samples.start as i64 - offset) as usize * stride;
                    let values = &packet.samples[begin..begin + samples.len() * stride];
                    self.coverage
                        .place(Claim { kind, ..claim }, samples, reversed, values)?;
                }
            }
            start = end;
            active += delta;
            short += short_delta;
        }
        Ok(())
    }

    fn finish(
        self,
        output: &mut PreparedPlayout,
        cancelled: &AtomicBool,
    ) -> Result<(), AudioContextError> {
        let owners = self.coverage.finish(&mut output.patches);
        for region in self.regions {
            check_cancelled(cancelled)?;
            let samples = &region.gap.samples;
            let Some(ranges) = owners.get(&region.frame) else {
                continue;
            };
            let at = ranges.partition_point(|r| r.end <= samples.start);
            for range in ranges[at..].iter().take_while(|r| r.start < samples.end) {
                if output.regions.len() >= MAX_REGIONS {
                    return Err(AudioContextError::PlayoutLimit(region.frame));
                }
                let start = range.start.max(samples.start);
                let end = range.end.min(samples.end);
                let synthesized = region
                    .gap
                    .synthesized
                    .as_ref()
                    .map(|r| start..end.min(r.end))
                    .filter(|r| !r.is_empty());
                if let Some(prefix) = &synthesized {
                    output.synthesized.push(prefix.clone());
                }
                output.regions.push(PlayoutRegion {
                    frame: region.frame,
                    first_sample: region.first_sample + (start - samples.start),
                    gap: PlayoutGap {
                        samples: start..end,
                        synthesized,
                        ..region.gap.clone()
                    },
                });
            }
        }
        output.regions.sort_by_key(|r| r.gap.samples.start);
        let mut filled = std::mem::take(&mut output.synthesized);
        filled.sort_unstable_by_key(|r| r.start);
        for range in filled {
            merge(&mut output.synthesized, range);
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
            pts_ns: (19_800 + i128::from(n) * 200) * 1000,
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
