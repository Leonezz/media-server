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
pub(super) enum Slot<G = Option<Overlap>> {
    Priming,
    Placed { offset: i64, samples: Range<usize> },
    Skipped(G),
}

// Keep the measurement clock only for an actual overlap candidate.
// Resolve leading trim later, with the final layout and window origin.
pub(super) struct Overlap {
    offset: i64,
    written: usize,
}

impl Slot {
    pub(super) fn skipped(
        stamp: Stamp,
        selected: FrameId,
        origin: i64,
        pcm: &analyzer_playback::DecodedAudioChunk,
        prior_length: usize,
    ) -> Self {
        if stamp.id > selected || pcm.samples.is_empty() {
            return Self::Skipped(None);
        }
        let written = pcm.samples.len() / pcm.layout.len();
        let offset = stamp.offset(origin, pcm.sample_rate, written, prior_length);
        Self::Skipped((offset < written as i64).then_some(Overlap { offset, written }))
    }
}

#[derive(Clone, Copy)]
struct Cut {
    offset: i64,
    start: usize,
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

    // A later selection can cut several measured packets. Leading trims
    // can also put consecutive skipped packets in reverse audible order.
    // Resolve the suffix once, retaining decode order for prediction.
    fn finish(
        self,
        selected: FrameId,
        origin: i64,
        rate: u32,
        window_end: usize,
        audible: impl Fn(FrameId) -> Option<Range<usize>>,
    ) -> Vec<(Stamp, Slot<Pending>)> {
        let mut ceiling = window_end;
        let mut placed = window_end;
        let mut first = window_end;
        let mut boundary = Boundary::fixed(window_end);
        let mut steps = Vec::with_capacity(self.steps.len());
        for (stamp, slot) in self.steps.into_iter().rev() {
            let mut resolved = Slot::Priming;
            match slot {
                Slot::Priming => {}
                Slot::Placed {
                    offset,
                    mut samples,
                } => {
                    samples.end = samples.end.min(ceiling);
                    if !samples.is_empty() {
                        placed = samples.start;
                        ceiling = placed;
                        first = placed;
                        boundary = Boundary::fixed(placed);
                        resolved = Slot::Placed { offset, samples };
                    }
                }
                Slot::Skipped(overlap) => {
                    let range = audible(stamp.id);
                    let trim = range.as_ref().map_or(0, |r| r.start);
                    let offset = overlap.as_ref().map_or_else(
                        || super::sample_offset(stamp.us, origin, rate),
                        |o| o.offset,
                    );
                    let start = audible_start(offset, trim);
                    let cut = overlap
                        .filter(|o| start < o.written)
                        .map(|_| Cut { offset, start });
                    // The selection owns its whole gap up to the next
                    // measured placement. Other skipped packets must yield
                    // to the earliest audible successor, even across a
                    // fully discarded or eclipsed record.
                    let priority = stamp.id == selected;
                    let limit = if priority { placed } else { first };
                    if start < limit && !range.as_ref().is_some_and(Range::is_empty) {
                        if cut.is_some() {
                            ceiling = ceiling.min(start);
                        }
                        resolved = Slot::Skipped(Pending {
                            cut,
                            range,
                            boundary: if priority {
                                Boundary::fixed(placed)
                            } else {
                                boundary
                            },
                        });
                        if start < first {
                            boundary = Boundary {
                                fixed: first,
                                next: Some((stamp, trim)),
                            };
                            first = start;
                        }
                    }
                }
            }
            steps.push((stamp, resolved));
        }
        steps.reverse();
        steps
    }
}

fn audible_start(offset: i64, trim: usize) -> usize {
    offset.saturating_add_unsigned(trim as u64).max(0) as usize
}

struct Pending {
    cut: Option<Cut>,
    range: Option<Range<usize>>,
    boundary: Boundary,
}

// Only the nearest audible successor can snap to a provisional packet
// end. The second edge (or next placement) is a hard limit.
#[derive(Clone, Copy)]
struct Boundary {
    fixed: usize,
    next: Option<(Stamp, usize)>,
}

impl Boundary {
    fn fixed(fixed: usize) -> Self {
        Self { fixed, next: None }
    }

    fn clip(
        self,
        origin: i64,
        rate: u32,
        stop: usize,
        length: usize,
    ) -> (usize, Option<(FrameId, Cut)>) {
        if let Some((stamp, trim)) = self.next {
            let offset = stamp.offset(origin, rate, stop, length);
            let start = audible_start(offset, trim);
            if start < stop && start <= self.fixed {
                return (start, Some((stamp.id, Cut { offset, start })));
            }
        }
        (stop.min(self.fixed), None)
    }
}

/// A lazy recipe for the exact window the user measured. No signal
/// history is prepared until the user explicitly requests listening.
pub struct PlayoutPlan {
    source: SourceId,
    revision: u64,
    steps: Vec<(Stamp, Slot<Pending>)>,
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
            steps: replay.finish(
                selected,
                data.start_us,
                data.pcm.sample_rate,
                data.samples(),
                |id| {
                    session
                        .queries()
                        .container()?
                        .audible_samples(id, data.pcm.sample_rate)
                },
            ),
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
        let mut clipped_by: Option<(FrameId, Cut)> = None;
        for (stamp, slot) in &self.steps {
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
            let (offset, samples, clip) = match slot {
                Slot::Priming => continue,
                Slot::Placed { offset, samples } => (*offset, samples.clone(), None),
                Slot::Skipped(pending) => {
                    // Reuse an offset only when this packet actually cut
                    // the previous owner. A natural packet end may equal
                    // the same edge after timestamp quantization and trim.
                    let origin = self.data.start_us;
                    let offset = clipped_by
                        .filter(|(id, _)| *id == stamp.id)
                        .map(|(_, cut)| cut)
                        .or(pending.cut)
                        .filter(|cut| cut.start == end)
                        .map_or_else(
                            || stamp.offset(origin, rate, end, prior_length),
                            |cut| cut.offset,
                        );
                    let position = |n: usize| audible_start(offset, n.min(length));
                    let range = pending.range.clone().unwrap_or(0..length);
                    let start = position(range.start).max(end);
                    let stop = position(range.end);
                    let (stop, clip) = pending.boundary.clip(origin, rate, stop, length);
                    (offset, start..stop, clip)
                }
            };
            if samples.is_empty() {
                continue;
            }
            debug_assert!(samples.start >= end);
            clipped_by = clip;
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
            us: 19_800 + i64::from(n) * 200,
            resolution_us: 1_000,
        };
        replay.record(stamp(0), Slot::Skipped(None));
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
        let steps = replay.finish(FrameId(3), 0, 48_000, 2880, |_| None);
        assert!(matches!(steps[2].1, Slot::Priming));
        assert!(matches!(&steps[0].1, Slot::Skipped(p) if p.boundary.fixed == 960));
    }
}
