//! ETSI TS 102 366 V1.4.1, E.1.2.4 and E.2.5. Enhanced coupling
//! has its own sub-band grid and five-bit amplitudes. Exponent decoding,
//! allocation, ungrouping, dither and the expansion loop remain shared.
use std::ops::Range;
use wire_codec::{BitCursor, WireSchema};

use super::{CHANNELS, Participation};
use crate::{
    Ac3Error,
    decode::{
        Span,
        block::{invalid, update},
        remaining,
    },
};

// Tables E.2.8–9. The last boundary is exclusive. Only the first four
// intervals are six bins wide. None of the first nine can be joined.
const EDGES: [u16; 23] = [
    13, 19, 25, 31, 37, 49, 61, 73, 85, 97, 109, 121, 133, 145, 157, 169, 181, 193, 205, 217, 229,
    241, 253,
];
const START: [usize; 16] = [0, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 18, 20];
const FIRST_END: usize = 7;
const FIRST_JOIN: usize = 9;
const RESERVED_BITS: u32 = 9;
const AMPLITUDE_BITS: u32 = 5;

/// Effective coordinates for one participating output in this block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnhancedCouplingInfo {
    pub amplitudes: Vec<Amplitude>,
    /// Strategy, applicable band joins and amplitude words, in physical order.
    pub sources: Vec<Range<usize>>,
}

/// One enhanced coupling coordinate in order of increasing frequency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    id = "enhanced_coupling_amplitude",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.21"
)]
pub struct Amplitude {
    /// Five-bit index of the linear gain for this band.
    #[wire(table = "Table E.2.10")]
    ecplamp: u8,
}

impl Amplitude {
    pub fn code(self) -> u8 {
        self.ecplamp
    }

    pub fn gain(self) -> f32 {
        // E.2.5.5.1. Codes 1–30 repeat the same four mantissas,
        // halving the gain after every fourth entry.
        match self.ecplamp {
            0 => 1.,
            31 => 0.,
            v => [27., 23., 19., 16.][usize::from((v - 1) % 4)] / (32 << ((v - 1) / 4)) as f32,
        }
    }
}

#[derive(WireSchema)]
#[wire(
    id = "enhanced_coupling_boundary",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.19"
)]
struct Boundary {
    /// Join this sub-band to its lower neighbour.
    ecplbndstrc: bool,
    #[wire(skip)]
    origin: Option<Span>,
}

pub(super) struct Joins([Boundary; EDGES.len() - 1]);
impl Default for Joins {
    fn default() -> Self {
        // Table E.1.13. State belongs to the frame, also while ordinary
        // coupling is in use or a sub-band is outside the current range.
        Self(std::array::from_fn(|i| Boundary {
            ecplbndstrc: matches!(i, 9 | 11 | 13 | 15..=17 | 19..=21),
            origin: None,
        }))
    }
}

#[derive(WireSchema)]
#[wire(
    id = "enhanced_coupling_strategy",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.2.5.2"
)]
#[wire_transient(
    ecplbndstrce,
    semantics = "Annex E.1.3.3.18",
    doc = "Presence of an explicit enhanced coupling band structure."
)]
#[wire_scope(
    ecpl_subband,
    doc = "Join decision indexed by absolute sub-band number."
)]
pub(super) struct Strategy {
    /// Code for the first coupled sub-band.
    #[wire(semantics = "Annex E.1.3.3.16")]
    ecplbegf: u8,
    /// Exclusive upper edge code, omitted at a spectral extension boundary.
    #[wire(semantics = "Annex E.1.3.3.17")]
    ecplendf: UpperEdge,
    #[wire(skip)]
    origin: Span,
    #[wire(skip)]
    inherited: Vec<Span>,
}

enum UpperEdge {
    Signalled(u8),
    SpectralExtension { last: usize, origin: Span },
}

impl UpperEdge {
    fn subband(&self) -> usize {
        match self {
            Self::Signalled(code) => FIRST_END + usize::from(*code),
            Self::SpectralExtension { last, .. } => *last,
        }
    }
}

impl Strategy {
    pub(super) fn read(
        b: &mut impl BitCursor,
        block: u8,
        before: usize,
        extension: Option<crate::decode::spx::Start>,
        joins: &mut Joins,
        ends: &mut Vec<u16>,
    ) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let ecplbegf = b.try_map_bits(f.ecplbegf, 4, |v| {
            if extension.is_some_and(|end| usize::from(EDGES[START[v as usize]]) >= end.bin) {
                return Err(invalid(block, f.ecplbegf, v as i32));
            }
            Ok(v as u8)
        })?;
        let first = START[usize::from(ecplbegf)];
        let ecplendf = match extension {
            Some(end) => {
                // SPX supplies an already validated transform bin. Use
                // its actual boundary, including the lowest SPX seam.
                let last = EDGES
                    .iter()
                    .position(|&v| usize::from(v) == end.bin)
                    .ok_or_else(|| {
                        b.field_error(f.ecplbegf, invalid(block, f.ecplbegf, ecplbegf.into()))
                    })?;
                UpperEdge::SpectralExtension {
                    last,
                    origin: end.origin,
                }
            }
            None => {
                let code = b.try_map_bits(f.ecplendf, 4, |v| {
                    if first >= FIRST_END + v as usize {
                        return Err(invalid(block, f.ecplendf, v as i32));
                    }
                    Ok(v as u8)
                })?;
                UpperEdge::Signalled(code)
            }
        };
        let last = ecplendf.subband();
        let explicit = b.bit(f.ecplbndstrce)?;
        ends.clear();
        let mut inherited = Vec::new();
        for (i, join) in joins.0.iter_mut().enumerate().take(last).skip(first + 1) {
            if explicit && i >= FIRST_JOIN {
                join.ecplbndstrc =
                    b.scope_indexed(f.ecpl_subband, i as u32, |b| b.bit(Boundary::F.ecplbndstrc))?;
                let after = remaining(b);
                join.origin = Some(Span {
                    before: after + 1,
                    after,
                });
            } else if let Some(span) = join.origin {
                inherited.push(span);
            }
            if !join.ecplbndstrc {
                ends.push(EDGES[i]);
            }
        }
        ends.push(EDGES[last]);
        Ok(Self {
            ecplbegf,
            ecplendf,
            origin: Span {
                before,
                after: remaining(b),
            },
            inherited,
        })
    }

    pub(super) fn end(&self) -> usize {
        usize::from(EDGES[self.ecplendf.subband()])
    }

    pub(super) fn start(&self) -> usize {
        usize::from(EDGES[START[usize::from(self.ecplbegf)]])
    }
}

#[derive(WireSchema)]
#[wire(
    id = "enhanced_coupling_coordinates",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.2.5.4"
)]
#[wire_transient(
    ecplparam1e,
    semantics = "Annex E.1.3.3.20",
    doc = "Amplitude words for this channel follow."
)]
#[wire_transient(
    rsvdfieldse,
    semantics = "Annex E.1.3.3.22",
    doc = "Presence of reserved fields for this participant."
)]
#[wire_scope(band, doc = "Amplitude of one enhanced coupling band.")]
#[wire_scope(reserved_band, doc = "Reserved word for each band after the first.")]
struct Coordinates {
    #[wire(skip)]
    amplitudes: Vec<Amplitude>,
    #[wire(skip)]
    origin: Span,
    /// Nine reserved bits for each band after the first in this edition.
    #[wire(semantics = "Annex E.1.3.3.22")]
    extra: Option<[u16; EDGES.len() - 2]>,
    /// Reserved bit following each participant except the first.
    reserved: Option<bool>,
}

#[derive(WireSchema)]
#[wire(
    id = "enhanced_coupling",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.2.5"
)]
#[wire_scope(
    ecpl_coordinates,
    doc = "Enhanced coupling parameters by full-bandwidth channel slot."
)]
pub(super) struct Enhanced {
    #[wire(skip)]
    pub(super) strategy: Strategy,
    /// Reserved bit preceding the first participant.
    reserved: bool,
    #[wire(skip)]
    channels: [Option<Coordinates>; CHANNELS],
}

impl Enhanced {
    pub(super) fn new(strategy: Strategy) -> Self {
        Self {
            strategy,
            reserved: false,
            channels: Default::default(),
        }
    }

    pub(super) fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        participants: Participation<'_>,
    ) -> Result<(), Ac3Error> {
        self.reserved = b.bit(Self::F.reserved)?;
        let mut first = true;
        for (ch, entry) in self.channels.iter_mut().enumerate() {
            if !participants.current[ch] {
                *entry = None;
                continue;
            }
            b.scope_indexed(Self::F.ecpl_coordinates, ch as u32, |b| {
                let f = Coordinates::F;
                let implicit = !participants.previous[ch];
                let refresh =
                    implicit || update(b, block, f.ecplparam1e, participants.needs_update())?;
                let extra = !first && (implicit || b.bit(f.rsvdfieldse)?);
                if refresh {
                    let before = remaining(b);
                    let mut amplitudes = Vec::with_capacity(participants.count);
                    for i in 0..participants.count {
                        amplitudes.push(b.scope_indexed(f.band, i as u32, |b| {
                            Ok::<_, Ac3Error>(Amplitude {
                                ecplamp: b.u8_bits(Amplitude::F.ecplamp, AMPLITUDE_BITS)?,
                            })
                        })?);
                    }
                    *entry = Some(Coordinates {
                        amplitudes,
                        origin: Span {
                            before,
                            after: remaining(b),
                        },
                        extra: None,
                        reserved: None,
                    });
                }
                let coords = entry.as_mut().ok_or_else(|| {
                    b.field_error(f.ecplparam1e, invalid(block, f.ecplparam1e, 0))
                })?;
                // E.1.3.3.22 defines exactly 9 × (band count − 1).
                // Reserved words neither scale nor invert coefficients.
                coords.extra = if extra {
                    // Non-constant reserved words remain typed. Their
                    // used length follows the active band count.
                    let mut words = [0; EDGES.len() - 2];
                    for (i, word) in words[..participants.count - 1].iter_mut().enumerate() {
                        *word = b.scope_indexed(f.reserved_band, (i + 1) as u32, |b| {
                            b.u16_bits(f.extra, RESERVED_BITS)
                        })?;
                    }
                    Some(words)
                } else {
                    None
                };
                coords.reserved = if first {
                    None
                } else {
                    Some(b.bit(f.reserved)?)
                };
                Ok::<_, Ac3Error>(())
            })?;
            first = false;
        }
        Ok(())
    }

    pub(super) fn amplitudes(&self, ch: usize) -> Option<&[Amplitude]> {
        self.channels
            .get(ch)?
            .as_ref()
            .map(|c| c.amplitudes.as_slice())
    }

    pub(super) fn sources(&self, ch: usize, count: usize, frame_end: usize) -> Vec<Range<usize>> {
        let Some(Some(coords)) = self.channels.get(ch) else {
            return Vec::new();
        };
        let mut sources = self
            .strategy
            .inherited
            .iter()
            .map(|s| s.bits(frame_end))
            .collect::<Vec<_>>();
        // A retained SPX strategy can supply this boundary even for an
        // output with no SPX coordinates of its own.
        if let UpperEdge::SpectralExtension { origin, .. } = self.strategy.ecplendf {
            sources.push(origin.bits(frame_end));
        }
        sources.push(self.strategy.origin.bits(frame_end));
        let mut words = coords.origin.bits(frame_end);
        // A strategy can shrink while retaining the coordinate prefix.
        words.end = words.start + AMPLITUDE_BITS as usize * count;
        sources.push(words);
        sources.sort_unstable_by_key(|v| v.start);
        sources
    }
}
