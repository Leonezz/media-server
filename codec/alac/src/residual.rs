//! Apple adaptive Golomb coding. One signed error can be followed by
//! a separate length code representing many zero errors (including none).
use std::{num::NonZeroU8, ops::Range};

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use crate::{AlacError, SpecificConfig, packet::Boundary};

// aglib.h and ag_dec.c, c38887c5. The history uses nine fractional bits.
const ESCAPE_PREFIX: u32 = 9;
const HISTORY_BITS: u32 = 9;
const HISTORY_LIMIT: u32 = u16::MAX as u32;
const RUN_THRESHOLD: u32 = 1 << (HISTORY_BITS - 2);
const RUN_OFFSET: u32 = 16;
const RUN_SCALE: u32 = 6;
const RUN_LEADING_BIAS: u32 = 24;
const FACTOR_DIVISOR: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ag_dec.c dyn_get and dyn_get_32bit", doc="Adaptive Golomb word or fixed-width escape.")]
#[wire_computed(rice_parameter, doc = "Parameter selected from the current history.")]
pub struct GolombCode {
    /// Truncated unary quotient, nine ones select a fixed-width escape.
    prefix: u8,
    /// Truncated binary remainder, or the entire unsigned escape value.
    suffix: u32,
    #[wire(skip)]
    parameter: NonZeroU8,
    #[wire(skip)]
    bits: u8,
}

impl GolombCode {
    pub const fn prefix(self) -> u8 {
        self.prefix
    }
    pub const fn suffix(self) -> u32 {
        self.suffix
    }
    pub const fn parameter(self) -> u8 {
        self.parameter.get()
    }
    pub const fn is_escape(self) -> bool {
        self.prefix as u32 == ESCAPE_PREFIX
    }
    pub fn unsigned(self) -> u32 {
        if self.is_escape() {
            self.suffix
        } else {
            // k <= 23 from the 32-bit history. The quotient is below nine.
            u32::from(self.prefix) * ((1 << self.parameter.get()) - 1) + self.suffix
        }
    }
    fn read(
        b: &mut impl BitCursor,
        packet: Boundary,
        k: u32,
        width: u32,
    ) -> Result<Self, AlacError> {
        let parameter = NonZeroU8::new(k as u8).ok_or(AlacError::RiceLimit)?;
        let f = Self::F;
        let start = packet.position(b);
        b.computed(f.rice_parameter, || (SyntaxValue::UInt(u64::from(k)), None));
        let prefix = b.truncated_unary(f.prefix, ESCAPE_PREFIX)?;
        let suffix = if prefix == ESCAPE_PREFIX {
            b.u32_bits(f.suffix, width)?
        } else if k == 1 {
            0
        } else {
            // The alphabet is 2^k - 1. Only zero uses k - 1 bits.
            b.ns(f.suffix, (1 << k) - 1)?
        };
        Ok(Self {
            prefix: prefix as u8,
            suffix,
            parameter,
            bits: (packet.position(b) - start) as u8,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ag_dec.c dyn_decomp", doc="One signed prediction error and any subsequent zero run.")]
#[wire_computed(signed_error, doc = "Signed error including the post-run bias.")]
pub struct Residual {
    /// Folded signed prediction error.
    code: GolombCode,
    /// Number of zero errors following this scalar, when coded.
    zero_run: Option<GolombCode>,
    #[wire(skip)]
    error: i32,
    #[wire(skip)]
    start: u32,
}

impl Residual {
    pub const fn code(&self) -> GolombCode {
        self.code
    }
    pub const fn error(&self) -> i32 {
        self.error
    }
    pub const fn zero_run(&self) -> Option<GolombCode> {
        self.zero_run
    }
    pub fn code_bits(&self) -> Range<u32> {
        self.start..self.start + u32::from(self.code.bits)
    }
    pub fn run_bits(&self) -> Option<Range<u32>> {
        let start = self.code_bits().end;
        self.zero_run
            .map(|code| start..start + u32::from(code.bits))
    }
}

#[derive(Clone, Copy)]
struct History {
    mean: u32,
    bias: bool,
    zeros: u32,
}

impl History {
    fn parameter(self, limit: u8) -> u32 {
        ((self.mean >> HISTORY_BITS) + 3)
            .ilog2()
            .min(u32::from(limit))
    }

    fn run_parameter(self, limit: u8) -> u32 {
        // lead(0) is 32 in Apple's encoder and decoder.
        let k =
            self.mean.leading_zeros() - RUN_LEADING_BIAS + ((self.mean + RUN_OFFSET) >> RUN_SCALE);
        k.min(u32::from(limit))
    }

    fn advance(&mut self, raw: u32, folded: u32, multiplier: u32) {
        // The reference accumulator is unsigned 32-bit, including the
        // multiply before the right shift. Clamp on the unbiased code.
        self.mean = if raw > HISTORY_LIMIT {
            HISTORY_LIMIT
        } else {
            let decay = self.mean.wrapping_mul(multiplier) >> HISTORY_BITS;
            self.mean
                .wrapping_add(folded.wrapping_mul(multiplier))
                .wrapping_sub(decay)
        };
        self.bias = false;
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ag_dec.c dyn_decomp", doc="One bounded channel of prediction errors.")]
#[wire_scope(
    sample,
    local,
    doc = "Index in the original channel. Zero runs share their length field."
)]
pub struct ResidualStream {
    /// Only entries with physical codes. Runs stay compact.
    entries: Vec<Residual>,
}

impl ResidualStream {
    pub fn entries(&self) -> &[Residual] {
        &self.entries
    }
    pub fn errors(&self) -> impl Iterator<Item = i32> + '_ {
        self.entries.iter().flat_map(|entry| {
            let zeros = entry.zero_run.map_or(0, GolombCode::unsigned);
            std::iter::once(entry.error).chain(std::iter::repeat_n(0, zeros as usize))
        })
    }

    pub(crate) fn read(
        b: &mut impl BitCursor,
        packet: Boundary,
        config: &SpecificConfig,
        factor: u8,
        samples: u32,
        precision: u8,
    ) -> Result<Self, AlacError> {
        let f = Residual::F;
        let multiplier = (u32::from(config.pb) * u32::from(factor)) / FACTOR_DIVISOR;
        let initial = History {
            mean: config.mb.into(),
            bias: false,
            zeros: 0,
        };
        let mut entries = Vec::new();
        b.table_rows_with_state(
            Self::F.sample,
            0..samples,
            initial,
            &mut entries,
            |b, index, state, entries| {
                if state.zeros != 0 {
                    state.zeros -= 1;
                    return Ok(());
                }
                let start = packet.position(b);
                let (code, folded) = b.scope(f.code, |b| {
                    let code =
                        GolombCode::read(b, packet, state.parameter(config.kb), precision.into())?;
                    let folded = code
                        .unsigned()
                        .checked_add(u32::from(state.bias))
                        .ok_or_else(|| {
                            b.field_error(GolombCode::F.suffix, AlacError::ResidualOverflow)
                        })?;
                    Ok::<_, AlacError>((code, folded))
                })?;
                let error = ((folded >> 1) as i32) ^ -((folded & 1) as i32);
                b.computed(f.signed_error, || {
                    (SyntaxValue::Int(i64::from(error)), None)
                });
                state.advance(code.unsigned(), folded, multiplier);
                let remaining = samples - index - 1;
                let zero_run = if state.mean < RUN_THRESHOLD && remaining != 0 {
                    let word = b.scope(f.zero_run, |b| {
                        let word =
                            GolombCode::read(b, packet, state.run_parameter(config.kb), u16::BITS)?;
                        let run = word.unsigned();
                        if run > remaining {
                            let field = if word.is_escape() || word.parameter() > 1 {
                                GolombCode::F.suffix
                            } else {
                                GolombCode::F.prefix
                            };
                            return Err(b.field_error(field, AlacError::ZeroRun { run, remaining }));
                        }
                        Ok(word)
                    })?;
                    let zeros = word.unsigned();
                    *state = History {
                        mean: 0,
                        bias: zeros < u32::from(u16::MAX),
                        zeros,
                    };
                    Some(word)
                } else {
                    None
                };
                entries.push(Residual {
                    code,
                    zero_run,
                    error,
                    start,
                });
                Ok::<_, AlacError>(())
            },
        )?;
        Ok(Self { entries })
    }
}
