//! USAC algebraic fixed codebook, ISO/IEC 23003-3:2020 Table 40 and
//! §7.14.5.2. A subframe interleaves four tracks of sixteen positions.
//! The 64-bit mode sends the four section codes before any track rank.
use super::{AACCodecError, AACCodecResult, AcelpCoreMode};
use wire_codec::{BitCursor, InspectLabel, SyntaxValue, WireSchema};

const TRACKS: usize = 4;
const POSITIONS: u16 = 16;
pub(super) const SAMPLES: usize = TRACKS * POSITIONS as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pulses {
    One,
    Two,
    Three,
}

// The division plan specifies whether section codes follow. Only a
// complete subframe has their actual values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout<S> {
    Direct([Pulses; TRACKS]),
    Four(S),
}

impl AcelpCoreMode {
    pub(super) const fn layout(self) -> AACCodecResult<Layout<()>> {
        use Pulses::*;
        Ok(match self {
            Self::Bits20 => Layout::Direct([One; TRACKS]),
            Self::Bits28 => Layout::Direct([Two, Two, One, One]),
            Self::Bits36 => Layout::Direct([Two; TRACKS]),
            Self::Bits44 => Layout::Direct([Three, Three, Two, Two]),
            Self::Bits52 => Layout::Direct([Three; TRACKS]),
            Self::Bits64 => Layout::Four(()),
            // Table 40 assigns widths, but Part 7 §4.3.5.2.1 excludes them.
            Self::Bits12 | Self::Bits16 => {
                return Err(AACCodecError::InvalidSyntax(
                    "nonconforming USAC ACELP mode",
                ));
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="aac.usac.acelp_section", spec=media_standards::ISO_23003_3_2020, clause="7.14.5.2")]
#[repr(u8)]
enum Split {
    #[inspect(label = "All four pulses in one half")]
    Together = 0,
    #[inspect(label = "One lower and three upper pulses")]
    OneThree = 1,
    #[inspect(label = "Two pulses in each half")]
    TwoTwo = 2,
    #[inspect(label = "Three lower and one upper pulse")]
    ThreeOne = 3,
}

impl Split {
    const ALL: [Self; 4] = [Self::Together, Self::OneThree, Self::TwoTwo, Self::ThreeOne];
    const BITS: u32 = 2;
}

impl<S> Layout<S> {
    fn rank_bits(&self, track: usize) -> u32 {
        match self {
            Self::Direct(counts) => match counts[track] {
                Pulses::One => 5,
                Pulses::Two => 9,
                Pulses::Three => 13,
            },
            Self::Four(_) => 14,
        }
    }
}

/// The signed pulse at a single position in the 64-sample subframe.
/// Several pulses can occupy the same sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcelpPulse {
    position: u8,
    amplitude: i8,
}

impl AcelpPulse {
    pub const fn position(self) -> u8 {
        self.position
    }
    pub const fn amplitude(self) -> i8 {
        self.amplitude
    }
}

/// The fixed codebook before pitch sharpening and gain. The track layout
/// is fixed by the validated core mode and cannot be changed separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020,syntax="Table 40",semantics="7.14.5.2")]
#[wire_scope(prefix, doc = "Section assignment for a four-pulse track.")]
#[wire_scope(track, doc = "Rank of the signed pulses on this track.")]
#[wire_scope(pulse, doc = "Individual pulse before summing coincident positions.")]
#[wire_computed(
    index_value,
    doc = "Complete fixed codebook word in transmission order."
)]
#[wire_computed(position, doc = "Zero-based position in the ACELP subframe.")]
#[wire_computed(amplitude, doc = "Signed unit contribution to the fixed codebook.")]
pub struct AcelpIndex {
    /// Two-bit section assignments in 64-bit mode. Other layouts follow from the core mode.
    #[wire(rename="section", values=Split)]
    layout: Layout<[Split; TRACKS]>,
    /// Per-track index in the indicated section allocation.
    #[wire(rename = "rank")]
    ranks: [u16; TRACKS],
}

impl AcelpIndex {
    pub(super) fn read<C: BitCursor>(b: &mut C, plan: Layout<()>) -> AACCodecResult<Self> {
        let f = &Self::F;
        let layout = match plan {
            Layout::Direct(counts) => Layout::Direct(counts),
            Layout::Four(()) => {
                let mut splits = [Split::Together; TRACKS];
                for (i, split) in splits.iter_mut().enumerate() {
                    *split = b.scope_indexed(f.prefix, i as u32, |b| {
                        b.try_map_bits(f.layout, Split::BITS, |code| {
                            Ok::<_, AACCodecError>(Split::ALL[code as usize])
                        })
                    })?;
                }
                Layout::Four(splits)
            }
        };
        let mut ranks = [0; TRACKS];
        for (i, rank) in ranks.iter_mut().enumerate() {
            *rank = b.scope_indexed(f.track, i as u32, |b| {
                b.u16_bits(f.ranks, layout.rank_bits(i))
            })?;
        }
        let index = Self { layout, ranks };
        if C::TRACING {
            b.computed(f.index_value, || (SyntaxValue::UInt(index.raw()), None));
            for (i, p) in index.pulses().enumerate() {
                b.scope_indexed(f.pulse, i as u32, |b| {
                    b.computed(f.position, || {
                        (SyntaxValue::UInt(u64::from(p.position)), None)
                    });
                    b.computed(f.amplitude, || {
                        (SyntaxValue::Int(i64::from(p.amplitude)), None)
                    });
                    Ok::<_, AACCodecError>(())
                })?;
            }
        }
        Ok(index)
    }

    /// The unsigned index in transmission order, including all 64 bits
    /// when the section assignments are explicit.
    pub fn raw(&self) -> u64 {
        let mut value = 0;
        if let Layout::Four(splits) = self.layout {
            for s in splits {
                value = (value << Split::BITS) | u64::from(s as u8);
            }
        }
        for (i, &rank) in self.ranks.iter().enumerate() {
            value = (value << self.layout.rank_bits(i)) | u64::from(rank);
        }
        value
    }

    /// Contributions in track order. Do not discard repeated positions:
    /// equal signs add and opposite signs cancel in the excitation.
    pub fn pulses(&self) -> impl Iterator<Item = AcelpPulse> + '_ {
        self.ranks.iter().enumerate().flat_map(|(i, &rank)| {
            let track = Section {
                start: i as u8,
                len: POSITIONS,
            };
            let pulses = match self.layout {
                Layout::Direct(counts) => match counts[i] {
                    Pulses::One => [Some(track.single(rank)), None, None, None],
                    Pulses::Two => {
                        let [a, b] = track.pair(rank);
                        [Some(a), Some(b), None, None]
                    }
                    Pulses::Three => {
                        let [a, b, c] = track.triple(rank);
                        [Some(a), Some(b), Some(c), None]
                    }
                },
                Layout::Four(splits) => track.four(splits[i], rank).map(Some),
            };
            pulses.into_iter().flatten()
        })
    }

    /// Unit excitation before pre-emphasis, pitch sharpening and gains.
    pub fn excitation(&self) -> [i8; SAMPLES] {
        let mut samples = [0; SAMPLES];
        for pulse in self.pulses() {
            samples[usize::from(pulse.position)] += pulse.amplitude;
        }
        samples
    }
}

// A section contains consecutive positions on one interleaved track.
// All ranks below are local to the section, with the sign of the
// leading pulse occupying the upper half of a one- or two-pulse book.
#[derive(Clone, Copy)]
struct Section {
    start: u8,
    len: u16,
}

impl Section {
    fn half(self, upper: bool) -> Self {
        let len = self.len / 2;
        let offset = if upper { len as u8 * TRACKS as u8 } else { 0 };
        Self {
            start: self.start + offset,
            len,
        }
    }

    fn single(self, rank: u16) -> AcelpPulse {
        AcelpPulse {
            position: self.start + (rank % self.len) as u8 * TRACKS as u8,
            amplitude: if rank < self.len { 1 } else { -1 },
        }
    }

    // Position ordering carries the second sign. Equal positions
    // necessarily agree, so a pair can contribute two units.
    fn pair(self, rank: u16) -> [AcelpPulse; 2] {
        let first = self.single(rank / self.len);
        let mut second = self.single(rank % self.len);
        second.amplitude = if second.position < first.position {
            -first.amplitude
        } else {
            first.amplitude
        };
        [first, second]
    }

    // In a triple, at least two pulses share one half. The third is
    // free to use the full section. Each half has 2*(len/2)^2 pairs.
    fn triple(self, rank: u16) -> [AcelpPulse; 3] {
        let per_half = 2 * (self.len / 2).pow(2);
        let group = rank / per_half;
        let [a, b] = self.half(group % 2 != 0).pair(rank % per_half);
        [a, b, self.single(group / 2)]
    }

    fn four(self, split: Split, rank: u16) -> [AcelpPulse; 4] {
        let (low, high) = (self.half(false), self.half(true));
        match split {
            Split::Together => {
                // A half of eight positions contains an unrestricted
                // pair and another pair confined to one quarter.
                let per_quarter = 2 * (low.len / 2).pow(2);
                let per_half = 2 * low.len.pow(2) * 2 * per_quarter;
                let half = self.half(rank >= per_half);
                let group = (rank % per_half) / per_quarter;
                let [a, b] = half.half(group % 2 != 0).pair(rank % per_quarter);
                let [c, d] = half.pair(group / 2);
                [a, b, c, d]
            }
            Split::OneThree => {
                let triples = 2 * high.len.pow(3);
                let [a, b, c] = high.triple(rank % triples);
                [low.single(rank / triples), a, b, c]
            }
            Split::TwoTwo => {
                let pairs = 2 * high.len.pow(2);
                let [a, b] = low.pair(rank / pairs);
                let [c, d] = high.pair(rank % pairs);
                [a, b, c, d]
            }
            Split::ThreeOne => {
                let singles = 2 * high.len;
                let [a, b, c] = low.triple(rank / singles);
                [a, b, c, high.single(rank % singles)]
            }
        }
    }
}
