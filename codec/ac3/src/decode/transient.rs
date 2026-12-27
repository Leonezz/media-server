//! Transient pre-noise processing, ETSI TS 102 366 V1.4.1, E.2.7.
//!
//! Parameters belong to the announcing syncframe. The replacement interval
//! can extend into later frames. Only the last three *unmodified* PCM blocks
//! are needed, and only while an announcement is outstanding.
use std::{
    collections::VecDeque,
    fmt,
    ops::Range,
    sync::{Arc, LazyLock},
};

use wire_codec::{BitCursor, WireSchema};

use super::{BlockInfo, BlockOrigin, Span, remaining};
use crate::{Ac3Error, Eac3Feature};

const BLOCK: usize = 256;
const FADE_IN: usize = 256;
const FADE_OUT: usize = 128;
const LOCATION_BITS: u32 = 10;
const LOCATION_UNIT: usize = 4;
const MAX_PN: usize = 2 * BLOCK - LOCATION_UNIT;
const DELAY_BLOCKS: usize = (MAX_PN + FADE_IN).div_ceil(BLOCK);
// The first output block of a cold IMDCT is the overlap lead-in. The
// signalled time axis begins with the first complete decoded PCM block.
const LEAD_IN: usize = BLOCK;
const MAX_LOCATION: usize = ((1 << LOCATION_BITS) - 1) * LOCATION_UNIT;

/// The last corrected sample is one before the exclusive arrival.
/// Its block index counts predecessors, excluding the target block.
pub const EAC3_PREROLL_BLOCKS: usize = (MAX_LOCATION + LEAD_IN - 1) / BLOCK;
// Delayed PCM is unmodified. Even its earliest source still has the
// preceding block required for IMDCT overlap within this history.
const _: () = assert!(EAC3_PREROLL_BLOCKS > DELAY_BLOCKS);

/// A physical range within the current decoder input or a preceding one.
/// A whole multi-syncframe access unit counts as one input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransientSource {
    pub inputs_back: usize,
    pub bits: Range<usize>,
}

/// A span with one fade phase and a single source PCM block. The weighted
/// original and delayed samples are the actual inputs of the final sum.
#[derive(Clone, PartialEq)]
pub struct TransientSegment {
    /// Half-open offsets in this output block.
    pub samples: Range<usize>,
    /// Location in samples on the announcing frame's programme clock.
    pub location: usize,
    pub length: u8,
    pub delay: usize,
    pub parameters: TransientSource,
    pub sources: Vec<TransientSource>,
    pub phase: TransientPhase,
    pub original: Vec<f32>,
    pub delayed: Vec<f32>,
}

impl fmt::Debug for TransientSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransientSegment")
            .field("samples", &self.samples)
            .field("phase", &self.phase)
            .field("parameters", &self.parameters)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientPhase {
    FadeIn,
    Replace,
    FadeOut,
}

#[derive(Clone, Copy, WireSchema)]
#[wire(
    id = "eac3_transient",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex E.1.2.3",
    semantics = "Annex E.2.7.2"
)]
pub(super) struct Parameters {
    /// Location of the transient in units of four samples.
    #[wire(semantics = "Annex E.1.3.2.22")]
    transprocloc: u16,
    /// Time scaling length in samples.
    #[wire(semantics = "Annex E.1.3.2.23")]
    transproclen: u8,
    #[wire(skip)]
    origin: Span,
}

impl Parameters {
    pub(super) fn read(
        b: &mut impl BitCursor,
        before: usize,
        ch: usize,
        history: Option<&History>,
    ) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let transprocloc = b.try_map_bits(f.transprocloc, LOCATION_BITS, |code| {
            let arrival = code as usize * LOCATION_UNIT + LEAD_IN;
            // E.2.7.2 starts the synthesis buffer at arrival - 2*(TC1+PN).
            // Never manufacture samples preceding the announcing frame.
            if arrival < 2 * (FADE_IN + pre_noise(arrival)) {
                return Err(Ac3Error::UnsupportedEac3(Eac3Feature::TransientLookbehind));
            }
            Ok(code as u16)
        })?;
        let transproclen = b.try_map_bits(f.transproclen, u8::BITS, |length| {
            let length = length as u8;
            let interval = correction(usize::from(transprocloc) * LOCATION_UNIT, length);
            if history.is_some_and(|state| state.overlaps(ch, interval)) {
                return Err(Ac3Error::UnsupportedEac3(
                    Eac3Feature::OverlappingTransients,
                ));
            }
            Ok(length)
        })?;
        Ok(Self {
            transprocloc,
            transproclen,
            origin: Span {
                before,
                after: remaining(b),
            },
        })
    }

    fn location(&self) -> usize {
        usize::from(self.transprocloc) * LOCATION_UNIT
    }

    fn interval(&self) -> Range<usize> {
        correction(self.location(), self.transproclen)
    }

    fn delay(&self) -> usize {
        pre_noise(self.location()) + FADE_IN - usize::from(self.transproclen)
    }
}

fn correction(location: usize, length: u8) -> Range<usize> {
    let end = location + LEAD_IN;
    end - pre_noise(end) - FADE_IN - usize::from(length)..end
}

fn pre_noise(arrival: usize) -> usize {
    // From the start of the preceding coding block to the transient.
    BLOCK + arrival % BLOCK
}

// E.2.7.2 permits a constant-amplitude pair. Use the interior of a
// raised cosine and its exact complement at each output sample.
fn hann<const N: usize>() -> [f32; N] {
    std::array::from_fn(|i| {
        let angle = std::f64::consts::FRAC_PI_2 * (i + 1) as f64 / (N + 1) as f64;
        angle.sin().powi(2) as f32
    })
}

static INCOMING: LazyLock<[f32; FADE_IN]> = LazyLock::new(hann);
static OUTGOING: LazyLock<[f32; FADE_OUT]> = LazyLock::new(hann);

#[derive(Clone)]
struct Event {
    channel: usize,
    slot: usize,
    parameters: Parameters,
    signal: TransientSource,
    elapsed: usize,
}

#[derive(Clone)]
struct RawBlock {
    pcm: Arc<[f32]>,
    current: BlockOrigin,
    previous: Option<BlockOrigin>,
}

impl RawBlock {
    fn sources(&self, slot: usize) -> Vec<TransientSource> {
        let mut sources = Vec::new();
        for block in self.previous.iter().chain([&self.current]) {
            for bits in block
                .for_slot(slot)
                .into_iter()
                .chain([block.coded.clone()])
            {
                sources.push(TransientSource {
                    inputs_back: block.inputs_back,
                    bits,
                });
            }
        }
        sources
    }
}

/// Owned by one substream and cloned with the decoder's existing transaction.
#[derive(Clone, Default)]
pub(super) struct History {
    events: Vec<Event>,
    recent: VecDeque<RawBlock>,
}

impl fmt::Debug for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransientHistory")
            .field("events", &self.events.len())
            .field("blocks", &self.recent.len())
            .finish()
    }
}

impl History {
    pub(super) fn next_input(&mut self) {
        for event in &mut self.events {
            event.signal.inputs_back += 1;
        }
        for block in &mut self.recent {
            block.current.inputs_back += 1;
            if let Some(prev) = &mut block.previous {
                prev.inputs_back += 1;
            }
        }
    }

    fn overlaps(&self, channel: usize, interval: Range<usize>) -> bool {
        self.events.iter().any(|e| {
            let old = e.parameters.interval();
            e.channel == channel
                && interval.start + e.elapsed < old.end
                && interval.end + e.elapsed > old.start
        })
    }

    pub(super) fn active(&self) -> bool {
        !self.events.is_empty()
    }

    pub(super) fn announce(
        &mut self,
        channel: usize,
        slot: usize,
        parameters: Parameters,
        frame_end: usize,
    ) {
        let begin = parameters.interval().start;
        let at = self
            .events
            .partition_point(|e| e.parameters.interval().start <= e.elapsed + begin);
        self.events.insert(
            at,
            Event {
                channel,
                slot,
                parameters,
                signal: TransientSource {
                    inputs_back: 0,
                    bits: parameters.origin.bits(frame_end),
                },
                elapsed: 0,
            },
        );
    }

    pub(super) fn apply(
        &mut self,
        pcm: &mut [f32],
        current: &BlockOrigin,
        previous: Option<&BlockOrigin>,
        mut info: Option<&mut BlockInfo>,
    ) {
        if !self.active() {
            return;
        }
        // Keep unmodified PCM starting with the first delayed source
        // block. Far-future announcements need no samples yet.
        let raw = self
            .events
            .iter()
            .any(Event::needs_history)
            .then(|| Arc::from(&*pcm));
        self.events.retain_mut(|event| {
            let channel = info
                .as_deref_mut()
                .map(|b| &mut b.channels[event.slot].transient);
            event.apply(pcm, &self.recent, channel);
            event.elapsed += BLOCK;
            event.elapsed < event.parameters.interval().end
        });
        if let Some(pcm) = raw {
            if self.recent.len() == DELAY_BLOCKS {
                self.recent.pop_back();
            }
            self.recent.push_front(RawBlock {
                pcm,
                current: current.clone(),
                previous: previous.cloned(),
            });
        } else {
            self.recent.clear();
        }
    }
}

impl Event {
    fn needs_history(&self) -> bool {
        let end = self.elapsed + BLOCK;
        let interval = self.parameters.interval();
        end < interval.end && end + self.parameters.delay() > interval.start
    }

    fn apply(
        &self,
        pcm: &mut [f32],
        recent: &VecDeque<RawBlock>,
        mut evidence: Option<&mut Vec<TransientSegment>>,
    ) {
        let interval = self.parameters.interval();
        let delay = self.parameters.delay();
        let stride = pcm.len() / BLOCK;
        let mut i = interval.start.saturating_sub(self.elapsed);
        let stop = (interval.end - self.elapsed).min(BLOCK);
        while i < stop {
            // The delay is 257..=764 samples, so an entire source slice
            // is available before synthesizing the current block.
            let back = (delay - i).div_ceil(BLOCK);
            let source = &recent[back - 1];
            let offset = back * BLOCK + i - delay;
            let pos = self.elapsed + i;
            let (phase, boundary) = if pos < interval.start + FADE_IN {
                (TransientPhase::FadeIn, interval.start + FADE_IN)
            } else if pos < interval.end - FADE_OUT {
                (TransientPhase::Replace, interval.end - FADE_OUT)
            } else {
                (TransientPhase::FadeOut, interval.end)
            };
            let end = stop.min(i + BLOCK - offset).min(boundary - self.elapsed);
            let mut segment = evidence.as_ref().map(|_| TransientSegment {
                samples: i..end,
                location: self.parameters.location(),
                length: self.parameters.transproclen,
                delay,
                phase,
                parameters: self.signal.clone(),
                sources: source.sources(self.slot),
                original: Vec::with_capacity(end - i),
                delayed: Vec::with_capacity(end - i),
            });
            for j in i..end {
                let out = &mut pcm[j * stride + self.slot];
                let input = source.pcm[(offset + j - i) * stride + self.slot];
                let mix = |gain: f32| (*out * (1. - gain), input * gain);
                let (original, delayed) = match phase {
                    TransientPhase::FadeIn => mix(INCOMING[self.elapsed + j - interval.start]),
                    TransientPhase::Replace => (0., input),
                    TransientPhase::FadeOut => mix(OUTGOING[interval.end - self.elapsed - j - 1]),
                };
                *out = original + delayed;
                if let Some(part) = &mut segment {
                    part.original.push(original);
                    part.delayed.push(delayed);
                }
            }
            if let (Some(segments), Some(part)) = (evidence.as_deref_mut(), segment) {
                segments.push(part);
            }
            i = end;
        }
    }
}
