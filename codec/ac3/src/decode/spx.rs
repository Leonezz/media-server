//! E-AC-3 spectral extension, ETSI TS 102 366 V1.4.1, E.1.2.4 and E.2.6.
//! Strategy, sub-band boundaries and per-channel coordinates each have
//! their own reuse rules. None of them survives a syncframe boundary.

mod synthesis;

use std::ops::Range;
use wire_codec::{BitCursor, WireSchema};

use super::{
    Span,
    block::{invalid, update},
    remaining,
};
use crate::Ac3Error;

const FULL_BAND_CHANNELS: usize = 5;
const SUBBANDS: usize = 17;
const FIRST_SUBBAND: usize = 25;
const WIDTH: usize = 12;

// Table E.2.11. The last entry is the exclusive upper edge.
fn bin(subband: usize) -> usize {
    FIRST_SUBBAND + WIDTH * subband
}

fn begin(code: u8) -> usize {
    usize::from(if code < 6 { code + 2 } else { 2 * code - 3 })
}

fn end(code: u8) -> usize {
    usize::from(if code < 3 { code + 5 } else { 2 * code + 3 })
}

/// A region synthesized from translated coefficients and scaled noise.
#[derive(Debug, Clone, PartialEq)]
pub struct SpxBand {
    pub bins: Range<u16>,
    pub gain: f32,
    pub noise_fraction: f32,
}

/// Effective high-frequency reconstruction of one full-bandwidth channel.
/// Sources are disjoint physical bit intervals relative to the frame or
/// packet, including updates inherited from earlier blocks.
#[derive(Debug, Clone, PartialEq)]
pub struct SpectralExtensionInfo {
    pub copy_start: u16,
    pub blend_code: u8,
    pub master_code: u8,
    pub attenuation_code: Option<u8>,
    pub bands: Vec<SpxBand>,
    pub sources: Vec<Range<usize>>,
}

#[derive(Clone, Copy, WireSchema)]
#[wire(id = "spx_attenuation", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.3", semantics = "Annex E.1.3.2.25")]
#[wire_transient(
    chinspxatten,
    semantics = "Annex E.1.3.2.24",
    doc = "Presence of an attenuation code for the channel."
)]
pub(super) struct Attenuation {
    /// Index of the symmetric notch filter applied at translation boundaries.
    #[wire(name = "spxattencod", table = "Table E.2.12")]
    code: u8,
    #[wire(skip)]
    origin: Span,
}

impl Attenuation {
    pub(super) fn read(b: &mut impl BitCursor) -> Result<Option<Self>, Ac3Error> {
        let before = remaining(b);
        if !b.bit(Self::F.chinspxatten)? {
            return Ok(None);
        }
        let code = b.u8_bits(Self::F.code, 5)?;
        Ok(Some(Self {
            code,
            origin: Span {
                before,
                after: remaining(b),
            },
        }))
    }
}

#[derive(WireSchema)]
#[wire(id = "spx_strategy", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.6.2")]
#[wire_transient(
    spxstre,
    semantics = "Annex E.1.3.3.1",
    doc = "New strategy instead of retaining the preceding strategy."
)]
#[wire_transient(
    spxinu,
    semantics = "Annex E.1.3.3.2",
    doc = "Presence of a spectral extension strategy."
)]
#[wire_scope(spx_channel, doc = "Full-bandwidth channel in bitstream order.")]
#[wire_scope(spx_subband, doc = "Boundary indexed by the absolute sub-band number.")]
#[wire_scope(
    spx_coordinates,
    doc = "Coordinates for a participating full-bandwidth channel."
)]
#[wire_transient(
    spxbndstrce,
    semantics = "Annex E.1.3.3.7",
    doc = "Explicit sub-band joins instead of inherited or default joins."
)]
struct Strategy {
    /// Selects the channels whose high frequencies are synthesized.
    #[wire(semantics = "Annex E.1.3.3.3")]
    chinspx: [bool; FULL_BAND_CHANNELS],
    /// Lowest sub-band of the copied low-frequency region.
    #[wire(semantics = "Annex E.1.3.3.4")]
    spxstrtf: u8,
    /// Code for the first synthesized sub-band.
    #[wire(semantics = "Annex E.1.3.3.5")]
    spxbegf: u8,
    #[wire(skip)]
    begin_origin: Span,
    /// Code for the exclusive end of the synthesized sub-bands.
    #[wire(semantics = "Annex E.1.3.3.6")]
    spxendf: u8,
    #[wire(skip)]
    origin: Span,
}

// Table E.1.10. A transmitted join stays in force even when the next
// strategy temporarily excludes that sub-band.
#[derive(WireSchema)]
#[wire(id = "spx_boundary", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.1.3.3.8")]
struct Boundary {
    /// Join this sub-band to the preceding band.
    spxbndstrc: bool,
    #[wire(skip)]
    origin: Option<Span>,
}

#[derive(WireSchema)]
#[wire(id = "spx_coordinate", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.6.3")]
struct Coordinate {
    /// Binary exponent of a spectral extension coordinate.
    #[wire(semantics = "Annex E.1.3.3.12")]
    spxcoexp: u8,
    /// Fractional bits, with a separate representation at exponent 15.
    #[wire(semantics = "Annex E.1.3.3.13")]
    spxcomant: u8,
}

#[derive(WireSchema)]
#[wire(id = "spx_coordinates", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.6.3")]
#[wire_transient(
    spxcoe,
    semantics = "Annex E.1.3.3.9",
    doc = "New coordinates instead of reusing this channel's earlier values."
)]
#[wire_scope(band, doc = "Coordinate for a merged spectral extension band.")]
struct Coordinates {
    /// Noise blend offset in units of 1/32.
    #[wire(semantics = "Annex E.1.3.3.10")]
    spxblnd: u8,
    /// Common scale in three-bit exponent steps.
    #[wire(semantics = "Annex E.1.3.3.11")]
    mstrspxco: u8,
    #[wire(skip)]
    bands: Vec<Coordinate>,
    #[wire(skip)]
    origin: Span,
}

impl Coordinates {
    fn read(b: &mut impl BitCursor, count: usize) -> Result<Self, Ac3Error> {
        let before = remaining(b);
        let spxblnd = b.u8_bits(Self::F.spxblnd, 5)?;
        let mstrspxco = b.u8_bits(Self::F.mstrspxco, 2)?;
        let mut bands = Vec::with_capacity(count);
        for i in 0..count {
            bands.push(b.scope_indexed(Self::F.band, i as u32, |b| {
                Ok::<_, Ac3Error>(Coordinate {
                    spxcoexp: b.u8_bits(Coordinate::F.spxcoexp, 4)?,
                    spxcomant: b.u8_bits(Coordinate::F.spxcomant, 2)?,
                })
            })?);
        }
        Ok(Self {
            spxblnd,
            mstrspxco,
            bands,
            origin: Span {
                before,
                after: remaining(b),
            },
        })
    }
}

/// The coupling upper edge and the exact spxbegf word defining it.
#[derive(Clone, Copy)]
pub(super) struct Start {
    pub bin: usize,
    pub origin: Span,
}

pub(super) struct Extension {
    strategy: Option<Strategy>,
    joins: [Boundary; SUBBANDS],
    coordinates: [Option<Coordinates>; FULL_BAND_CHANNELS],
    bands: Vec<Range<usize>>,
}

impl Default for Extension {
    fn default() -> Self {
        Self {
            strategy: None,
            joins: std::array::from_fn(|i| Boundary {
                spxbndstrc: matches!(i, 8 | 10 | 12 | 14 | 16),
                origin: None,
            }),
            coordinates: std::array::from_fn(|_| None),
            bands: Vec::new(),
        }
    }
}

impl Extension {
    pub(super) fn start(&self) -> Option<Start> {
        self.strategy.as_ref().map(|s| Start {
            bin: bin(begin(s.spxbegf)),
            origin: s.begin_origin,
        })
    }

    pub(super) fn channel_start(&self, channel: usize) -> Option<usize> {
        self.start()
            .filter(|_| self.coordinates[channel].is_some())
            .map(|s| s.bin)
    }

    pub(super) fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full: usize,
        retained_coupling_end: Option<usize>,
    ) -> Result<(), Ac3Error> {
        let f = Strategy::F;
        if block == 0 || b.bit(f.spxstre)? {
            self.strategy = if b.bit(f.spxinu)? {
                Some(self.read_strategy(b, block, full, retained_coupling_end)?)
            } else {
                None
            };
        }
        let count = self.bands.len();
        for (ch, previous) in self.coordinates[..full].iter_mut().enumerate() {
            if !self.strategy.as_ref().is_some_and(|s| s.chinspx[ch]) {
                *previous = None;
                continue;
            }
            b.scope_indexed(f.spx_coordinates, ch as u32, |b| {
                if previous.is_none()
                    || update(
                        b,
                        block,
                        Coordinates::F.spxcoe,
                        previous.as_ref().is_some_and(|c| c.bands.len() < count),
                    )?
                {
                    *previous = Some(Coordinates::read(b, count)?);
                }
                Ok::<_, Ac3Error>(())
            })?;
        }
        Ok(())
    }

    fn read_strategy(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full: usize,
        retained_coupling_end: Option<usize>,
    ) -> Result<Strategy, Ac3Error> {
        let before = remaining(b);
        let f = Strategy::F;
        let mut chinspx = [false; FULL_BAND_CHANNELS];
        if full == 1 {
            chinspx[0] = true;
        } else {
            for (ch, active) in chinspx[..full].iter_mut().enumerate() {
                *active = b.scope_indexed(f.spx_channel, ch as u32, |b| b.bit(f.chinspx))?;
            }
        }
        let spxstrtf = b.u8_bits(f.spxstrtf, 2)?;
        let begin_before = remaining(b);
        let spxbegf = b.try_map_bits(f.spxbegf, 3, |v| {
            let first = begin(v as u8);
            if first <= usize::from(spxstrtf)
                || retained_coupling_end.is_some_and(|end| bin(first) != end)
            {
                return Err(invalid(block, f.spxbegf, v as i32));
            }
            Ok(v as u8)
        })?;
        let begin_origin = Span {
            before: begin_before,
            after: remaining(b),
        };
        let first = begin(spxbegf);
        let spxendf = b.try_map_bits(f.spxendf, 3, |v| {
            if end(v as u8) <= first {
                return Err(invalid(block, f.spxendf, v as i32));
            }
            Ok(v as u8)
        })?;
        let stop = end(spxendf);
        let explicit = b.bit(f.spxbndstrce)?;
        let origin = Span {
            before,
            after: remaining(b),
        };
        self.bands.clear();
        let mut start = bin(first);
        for i in first + 1..stop {
            let boundary = &mut self.joins[i];
            if explicit {
                let joined =
                    b.scope_indexed(f.spx_subband, i as u32, |b| b.bit(Boundary::F.spxbndstrc))?;
                let after = remaining(b);
                *boundary = Boundary {
                    spxbndstrc: joined,
                    origin: Some(Span {
                        before: after + 1,
                        after,
                    }),
                };
            }
            if !boundary.spxbndstrc {
                self.bands.push(start..bin(i));
                start = bin(i);
            }
        }
        self.bands.push(start..bin(stop));
        Ok(Strategy {
            chinspx,
            spxstrtf,
            spxbegf,
            begin_origin,
            spxendf,
            origin,
        })
    }
}
