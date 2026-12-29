//! Quantized USAC spectral pairs in transmission order. The arithmetic
//! state is local to one window. Neighbourhoods alone cross window boundaries.
mod models;
mod range;

use super::{AACCodecError, AACCodecResult};
use range::Decoder;
use std::fmt;
use wire_codec::{MsbBitCursor, SyntaxValue, WireCodecError, WireSchema};

const ARITH_ESCAPE: u8 = 16;
const PLANE_MASK: u8 = 3;
// Leave two bits for the initial magnitude and one bit for its sign.
// The escape model saturates at seven, the number of planes does not.
const MAX_REFINEMENTS: u8 = (i32::BITS - 3) as u8;

/// A cold dependent channel can have an unknown probability model.
/// In that case the parent keeps the original, unconsumed bit range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spectrum {
    NeedsPreviousWindow,
    Decoded(Vec<SpectralWindow>),
}

/// A transform contains at most 1024 lines. `coded` ends at the active
/// band boundary. Uncoded lines and lines following ARITH_STOP are zero.
#[derive(Clone, Copy)]
pub(super) struct Geometry {
    pub lines: usize,
    pub coded: usize,
    pub nonzero_limit: usize,
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 42", semantics = "7.4.3")]
#[wire_scope(coefficient, doc = "Sign of a nonzero quantized spectral coefficient.")]
#[wire_computed(
    x_ac_dec,
    doc = "Signed spectral coefficient before inverse quantization."
)]
pub struct SpectralWindow {
    /// Transform size in spectral lines.
    #[wire(skip)]
    lines: usize,
    /// Tuples up to and including an optional stop symbol.
    #[wire(rename = "pair")]
    pairs: Vec<SpectralPair>,
    /// Final two bits of the arithmetic interval. Absent when lg is zero.
    #[wire(binary)]
    pub arith_finish: Option<u8>,
}

impl fmt::Debug for SpectralWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpectralWindow")
            .field("lines", &self.lines)
            .field("pairs", &self.pairs.len())
            .field("arith_finish", &self.arith_finish)
            .finish()
    }
}

impl SpectralWindow {
    pub fn pairs(&self) -> &[SpectralPair] {
        &self.pairs
    }

    pub fn lines(&self) -> usize {
        self.lines
    }

    pub fn coefficients(&self) -> impl Iterator<Item = i32> + '_ {
        self.pairs
            .iter()
            .flat_map(SpectralPair::coefficients)
            .chain(std::iter::repeat(0))
            .take(self.lines)
    }

    fn context(&self, index: usize) -> u32 {
        self.pairs.get(index).map_or(1, SpectralPair::context)
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        geometry: Geometry,
        previous: Option<Model<'_>>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let count = geometry.coded / 2;
        let mut pairs = Vec::with_capacity(count);
        let mut decoder = Decoder::new();
        let mut contexts = Contexts::new(previous, geometry.lines);
        for index in 0..count {
            let context = contexts.at(index);
            let pair = b.scope_indexed(f.pairs, index as u32, |b| {
                SpectralPair::read(
                    b,
                    &mut decoder,
                    context,
                    2 * index >= geometry.nonzero_limit,
                )
            })?;
            contexts.push(pair.context());
            let stop = pair.is_stop();
            pairs.push(pair);
            if stop {
                break;
            }
        }
        let arith_finish = (count > 0)
            .then(|| b.u8_bits(f.arith_finish, range::FINISH_BITS))
            .transpose()?;
        // Signs follow the entire magnitude stream, in ascending line order.
        for (i, pair) in pairs.iter_mut().enumerate() {
            for (slot, &magnitude) in pair.magnitudes.iter().enumerate() {
                if magnitude != 0 {
                    pair.positive[slot] =
                        b.scope_indexed(f.coefficient, (2 * i + slot) as u32, |b| {
                            let positive = b.bit(SpectralPair::F.positive)?;
                            b.computed(f.x_ac_dec, || {
                                let value = i64::from(magnitude);
                                (
                                    SyntaxValue::Int(if positive { value } else { -value }),
                                    None,
                                )
                            });
                            Ok::<_, WireCodecError>(positive)
                        })?;
                }
            }
        }
        Ok(Self {
            lines: geometry.lines,
            pairs,
            arith_finish,
        })
    }
}

/// Arithmetic contexts are resampled between successive transforms (7.4.3).
/// Most calls borrow the preceding spectrum directly. An ACELP-only
/// superframe has no transform, so retain just its predecessor's four-bit
/// contexts without holding the media or the rest of the frame.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct CarriedModel(Box<[u8]>);

impl fmt::Debug for CarriedModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarriedModel")
            .field("pairs", &self.0.len())
            .finish()
    }
}

#[derive(Clone, Copy)]
pub(super) enum Model<'a> {
    Window(&'a SpectralWindow),
    Carried(&'a CarriedModel),
}

impl Model<'_> {
    pub(super) fn carry(self) -> CarriedModel {
        match self {
            Self::Carried(model) => model.clone(),
            Self::Window(w) => CarriedModel((0..w.lines / 2).map(|i| w.context(i) as u8).collect()),
        }
    }

    fn mapped(self, index: usize, lines: usize) -> u32 {
        match self {
            Self::Window(w) => w.context(index * w.lines / lines),
            Self::Carried(model) => u32::from(model.0[index * model.0.len() / (lines / 2)]),
        }
    }
}

/// The high three nibbles come from the previous, resampled window.
/// The low nibble and the quiet-neighbour flag use this window's history.
struct Contexts<'a> {
    previous: Option<Model<'a>>,
    lines: usize,
    recent: [u32; 3],
}

impl<'a> Contexts<'a> {
    fn new(previous: Option<Model<'a>>, lines: usize) -> Self {
        Self {
            previous,
            lines,
            recent: [0; 3],
        }
    }
    fn at(&self, index: usize) -> u32 {
        let mut state = self.recent[2];
        if let Some(prev) = self.previous {
            let mapped = |i: usize| prev.mapped(i, self.lines);
            if index > 0 {
                state |= mapped(index - 1) << 4;
            }
            state |= mapped(index) << 8;
            if index + 1 < self.lines / 2 {
                state |= mapped(index + 1) << 12;
            }
        }
        if index > 3 && self.recent.iter().sum::<u32>() < 5 {
            state |= 1 << 16;
        }
        state
    }
    fn push(&mut self, value: u32) {
        self.recent = [self.recent[1], self.recent[2], value];
    }
}

/// A tuple keeps the number of escapes even when more than one coding
/// can represent the same magnitudes. The bit planes can thus be recovered
/// exactly without a separate allocation for each symbol.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 42", semantics = "7.4.3")]
#[wire_scope(msb, doc = "Magnitude symbol including each leading escape.")]
#[wire_scope(lsb, doc = "Refinement plane in most significant first order.")]
#[wire_computed(m, doc = "Decoded magnitude symbol, 16 indicates an escape.")]
#[wire_computed(r, doc = "Decoded pair of refinement bits.")]
pub struct SpectralPair {
    /// Bits shifted out while decoding the leading escapes and MSB symbol.
    #[wire(rename = "acod_m", binary)]
    escapes: u8,
    /// Bits shifted out by the refinement symbols.
    #[wire(rename = "acod_r", binary)]
    magnitudes: [u32; 2],
    /// One sign bit for each nonzero magnitude.
    #[wire(rename = "s")]
    positive: [bool; 2],
}

impl SpectralPair {
    pub fn escapes(&self) -> u8 {
        self.escapes
    }
    pub fn is_stop(&self) -> bool {
        self.escapes > 0 && self.magnitudes == [0, 0]
    }
    pub fn coefficients(&self) -> [i32; 2] {
        std::array::from_fn(|i| {
            let v = self.magnitudes[i] as i32;
            if self.positive[i] { v } else { -v }
        })
    }
    fn context(&self) -> u32 {
        (self.magnitudes[0] + self.magnitudes[1] + 1).min(0xf)
    }

    fn read(
        b: &mut impl MsbBitCursor,
        decoder: &mut Decoder,
        context: u32,
        zero_only: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let mut escapes = 0;
        let m = loop {
            let m = b.scope_indexed(f.msb, u32::from(escapes), |b| {
                let m = decoder.symbol(b, f.escapes, models::magnitude(context, escapes))?;
                // A zero after an escape is ARITH_STOP. Either kind of
                // zero is legal beyond the last nonzero LFE line.
                if zero_only && m != 0 && m != ARITH_ESCAPE {
                    return Err(b.field_error(
                        f.escapes,
                        AACCodecError::InvalidSyntax("nonzero USAC LFE coefficient above line 23"),
                    ));
                }
                if m == ARITH_ESCAPE && escapes == MAX_REFINEMENTS {
                    return Err(b.field_error(
                        f.escapes,
                        WireCodecError::LengthOverflow {
                            value: usize::from(escapes) + 1,
                            max: usize::from(MAX_REFINEMENTS),
                        }
                        .into(),
                    ));
                }
                b.computed(f.m, || (SyntaxValue::UInt(m.into()), None));
                Ok(m)
            })?;
            if m != ARITH_ESCAPE {
                break m;
            }
            escapes += 1;
        };
        let mut a = u32::from(m & PLANE_MASK);
        let mut second = u32::from(m >> 2);
        if m != 0 {
            for index in 0..escapes {
                let r = b.scope_indexed(f.lsb, index.into(), |b| {
                    let r = decoder.symbol(b, f.magnitudes, models::refinement(a, second))?;
                    b.computed(f.r, || (SyntaxValue::UInt(r.into()), None));
                    Ok::<_, WireCodecError>(u32::from(r))
                })?;
                a = (a << 1) | (r & 1);
                second = (second << 1) | (r >> 1);
            }
        }
        Ok(Self {
            escapes,
            magnitudes: [a, second],
            positive: [false; 2],
        })
    }
}
