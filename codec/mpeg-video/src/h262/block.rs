//! Coded 8×8 blocks (ITU-T H.262 §§6.2.6, 7.2). This layer stops at
//! end_of_block. DC predictors, inverse scan and quantisation belong to
//! reconstruction and are never advanced by inspecting a coefficient.
mod codebooks;

use std::{
    borrow::Cow,
    num::{NonZeroI16, NonZeroU8},
};

use wire_codec::{BitCursor, BitInspectWith, InspectLabel, WireSchema};

use crate::{VideoError, VideoResult, error::invalid};

pub const BLOCK_SIZE: usize = 64;
const RUN_BITS: u32 = 6;
const LEVEL_BITS: u32 = 12;
pub(super) const RESERVED_LEVEL: i16 = -(1 << (LEVEL_BITS - 1));

/// DC codebook selected by the block's colour component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Luma,
    Chroma,
}

/// Colour component of one block, per H.262 Table 7-1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    Luma,
    Cb,
    Cr,
}

impl Plane {
    pub(super) fn for_block(index: u8) -> Self {
        const LUMA_BLOCKS: u8 = 4;
        if index < LUMA_BLOCKS {
            Self::Luma
        } else if index.is_multiple_of(2) {
            Self::Cb
        } else {
            Self::Cr
        }
    }
}

impl From<Plane> for Component {
    fn from(plane: Plane) -> Self {
        match plane {
            Plane::Luma => Self::Luma,
            Plane::Cb | Plane::Cr => Self::Chroma,
        }
    }
}

/// AC codebook selected by intra_vlc_format (Table 7-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntraVlc {
    Zero,
    One,
}

/// Non-intra blocks have neither a DC size nor a selectable AC table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    Intra {
        component: Component,
        table: IntraVlc,
    },
    NonIntra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DcSize(u8);

impl InspectLabel for DcSize {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(format!("{} bits", self.0).into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H262_2012, syntax = "6.2.6", semantics = "7.2.1")]
pub struct IntraDc {
    /// Number of differential bits, decoded with Table B.12 or B.13.
    #[wire(binary)]
    dct_dc_size: DcSize,
    /// Unsigned differential field before the half-range mapping.
    dct_dc_differential: u16,
}

impl IntraDc {
    fn read(b: &mut impl BitCursor, component: Component) -> VideoResult<Self> {
        let f = Self::F;
        let size = match component {
            Component::Luma => b.vlc(f.dct_dc_size, &codebooks::LUMA)?,
            Component::Chroma => b.vlc(f.dct_dc_size, &codebooks::CHROMA)?,
        };
        let raw = if size.0 == 0 {
            0
        } else {
            b.u16_bits(f.dct_dc_differential, size.0.into())?
        };
        Ok(Self {
            dct_dc_size: size,
            dct_dc_differential: raw,
        })
    }

    pub fn size(self) -> u8 {
        self.dct_dc_size.0
    }

    pub fn raw(self) -> u16 {
        self.dct_dc_differential
    }

    /// Signed change to the current component's predictor.
    pub fn delta(self) -> i16 {
        let range = 1_i16 << self.size();
        let raw = self.raw() as i16;
        if raw >= range / 2 {
            raw
        } else {
            raw + 1 - range
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pair {
    run: u8,
    magnitude: NonZeroU8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Code {
    Pair(Pair),
    Escape,
    End,
}

impl Code {
    const fn pair(run: u8, magnitude: u8) -> Self {
        Self::Pair(Pair {
            run,
            magnitude: NonZeroU8::new(magnitude).expect("non-zero table level"),
        })
    }
}

impl InspectLabel for Code {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(match self {
            Self::Pair(p) => format!("run {}, level {}", p.run, p.magnitude).into(),
            Self::Escape => "Escape".into(),
            Self::End => "End of block".into(),
        })
    }
}

/// A coefficient with a separate sign bit (Tables B.14 and B.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H262_2012, syntax = "6.2.6", semantics = "7.2.2")]
pub struct Normal {
    #[wire(skip)]
    pair: Pair,
    /// A set bit makes the table's non-zero level negative.
    sign: bool,
}

/// Table B.16 reserves the most negative 12-bit word. Keep it distinct
/// from a reconstructible value. The all-zero word is forbidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Value(NonZeroI16),
    Reserved,
}

/// Escape payload. The run and signed level have independent bit ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H262_2012, syntax = "6.2.6", semantics = "Table B.16")]
pub struct Escape {
    /// Number of preceding zero coefficients in scan order.
    run: u8,
    /// Twelve-bit two's-complement level or the reserved word.
    signed_level: Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coefficient {
    Normal(Normal),
    Escape(Escape),
}

impl Coefficient {
    pub fn run(self) -> u8 {
        match self {
            Self::Normal(value) => value.pair.run,
            Self::Escape(value) => value.run,
        }
    }

    pub fn level(self) -> Level {
        match self {
            Self::Normal(value) => {
                let magnitude = NonZeroI16::from(value.pair.magnitude);
                Level::Value(if value.sign { -magnitude } else { magnitude })
            }
            Self::Escape(value) => value.signed_level,
        }
    }
}

/// Exactly one coded block. The last symbol must be EOB even when the
/// scan has already reached position 64. Callers skip this grammar when
/// pattern_code is clear.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H262_2012, syntax = "6.2.6", semantics = "7.2.2")]
#[wire_scope(dc, doc = "Intra DC size and optional differential.")]
#[wire_scope(coefficient, doc = "One coefficient or the end of block.")]
pub struct Block {
    #[wire(skip)]
    dc: Option<IntraDc>,
    /// Run and magnitude, escape or end-of-block codeword.
    #[wire(binary)]
    dct_coeff: [Option<Coefficient>; BLOCK_SIZE],
}

impl Block {
    pub fn dc(&self) -> Option<IntraDc> {
        self.dc
    }

    /// Scan-order run/level symbols, excluding the separate intra DC.
    pub fn coefficients(&self) -> impl Iterator<Item = Coefficient> + '_ {
        self.dct_coeff
            .iter()
            .copied()
            .map_while(std::convert::identity)
    }

    fn next(
        b: &mut impl BitCursor,
        code: Code,
        position: usize,
    ) -> VideoResult<Option<Coefficient>> {
        let check = |run: u8| {
            if position + usize::from(run) < BLOCK_SIZE {
                Ok(())
            } else {
                Err(invalid(
                    "coefficient position",
                    (position + usize::from(run)) as u64,
                ))
            }
        };
        match code {
            Code::End => Ok(None),
            Code::Pair(pair) => {
                check(pair.run).map_err(|error| b.field_error(Self::F.dct_coeff, error))?;
                let sign = b.bit(Normal::F.sign)?;
                Ok(Some(Coefficient::Normal(Normal { pair, sign })))
            }
            Code::Escape => {
                // A full scan admits only EOB. The escape prefix is
                // conclusive even if its run is missing.
                check(0).map_err(|error| b.field_error(Self::F.dct_coeff, error))?;
                let f = Escape::F;
                let run = b.u8_bits(f.run, RUN_BITS)?;
                check(run).map_err(|error| b.field_error(f.run, error))?;
                let raw = b.signed_bits(f.signed_level, LEVEL_BITS)? as i16;
                let signed_level = if raw == RESERVED_LEVEL {
                    Level::Reserved
                } else {
                    Level::Value(NonZeroI16::new(raw).ok_or_else(|| {
                        b.field_error(f.signed_level, invalid("signed_level", 0u8))
                    })?)
                };
                Ok(Some(Coefficient::Escape(Escape { run, signed_level })))
            }
        }
    }
}

impl BitInspectWith<Coding> for Block {
    type Error = VideoError;

    fn decode_traced_bits_with<C: BitCursor>(b: &mut C, coding: Coding) -> VideoResult<Self> {
        let f = Self::F;
        let (dc, subsequent) = match coding {
            Coding::Intra { component, table } => {
                let dc = b.scope(f.dc, |b| IntraDc::read(b, component))?;
                let book = match table {
                    IntraVlc::Zero => &codebooks::ZERO,
                    IntraVlc::One => &codebooks::ONE,
                };
                (Some(dc), book)
            }
            Coding::NonIntra => (None, &codebooks::ZERO),
        };
        let mut position = usize::from(dc.is_some());
        let mut dct_coeff = [None; BLOCK_SIZE];
        let mut index = 0;
        loop {
            let book = if position == 0 {
                &codebooks::FIRST
            } else {
                subsequent
            };
            let item = b.scope_indexed(f.coefficient, index as u32, |b| {
                let code = b.vlc(f.dct_coeff, book)?;
                Self::next(b, code, position)
            })?;
            let Some(item) = item else {
                return Ok(Self { dc, dct_coeff });
            };
            // next() checked position + run, and each prior symbol
            // advanced position by at least one.
            position += usize::from(item.run()) + 1;
            dct_coeff[index] = Some(item);
            index += 1;
        }
    }
}
