//! USAC algebraic vector quantization, ISO/IEC 23003-3:2020
//! Tables 37, 39, 43 and §7.12. Each index describes eight components.
mod re8;

use super::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, SyntaxValue, WireSchema};

const DIMENSION: usize = 8;
const MAX_CODEBOOK: u8 = 36;
const FIRST_EXTENSIBLE: u8 = 3;
const LAST_BASE: u8 = 4;

/// The zero vector uses Q0. Q1 does not exist. Q5 through Q36 extend
/// Q3 or Q4 with up to sixteen bits per Voronoi component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodebookNumber(u8);

impl TryFrom<u8> for CodebookNumber {
    type Error = AACCodecError;
    fn try_from(number: u8) -> AACCodecResult<Self> {
        match number {
            0 | 2..=MAX_CODEBOOK => Ok(Self(number)),
            _ => Err(AACCodecError::InvalidSyntax(
                "invalid USAC AVQ codebook number",
            )),
        }
    }
}

impl From<CodebookNumber> for u8 {
    fn from(book: CodebookNumber) -> Self {
        book.0
    }
}

impl CodebookNumber {
    /// One stop bit even at Q36. Reject the 36th one without reading
    /// into the next index or relying on the length of the packet.
    fn unary(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let field = AvqIndex::F.qn;
        let ones = b.truncated_unary(field, u32::from(MAX_CODEBOOK))? as u8;
        let number = if ones == 0 { 0 } else { ones + 1 };
        Self::try_from(number).map_err(|error| b.field_error(field, error))
    }

    fn widths(self) -> (u32, u32) {
        let extension = self.0.saturating_sub(FIRST_EXTENSIBLE) / 2;
        let base = self.0 - 2 * extension;
        debug_assert!(base <= LAST_BASE);
        (4 * u32::from(base), u32::from(extension))
    }
}

/// Table 37. Modes 0 and 3 share the same Q5, Q6, Q0 escape order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NumberCoding {
    Unary,
    Extended,
    ZeroFirst,
}

impl NumberCoding {
    fn read_pair(self, b: &mut impl BitCursor) -> AACCodecResult<[CodebookNumber; 2]> {
        let f = &AvqIndex::F;
        if self == Self::Unary {
            let mut read = |i| b.scope_indexed(f.qn_data, i, CodebookNumber::unary);
            return Ok([read(0)?, read(1)?]);
        }
        // The bases of both subvectors precede *either* escape.
        let mut base = |i| b.scope_indexed(f.qn_base, i, |b| b.u8_bits(f.qn, 2));
        let bases = [base(0)?, base(1)?];
        let mut number = |i: usize| {
            let q = 2 + bases[i];
            if q <= LAST_BASE {
                return CodebookNumber::try_from(q);
            }
            b.scope_indexed(f.qn_ext, i as u32, |b| {
                let limit = u32::from(MAX_CODEBOOK - LAST_BASE) + 1;
                let ones = b.truncated_unary(f.qn, limit)? as u8;
                let q = match (self, ones) {
                    (Self::ZeroFirst, 0) | (Self::Extended, 2) => 0,
                    (Self::Extended, 0) => 5,
                    (Self::Extended, 1) => 6,
                    _ => LAST_BASE + ones,
                };
                CodebookNumber::try_from(q).map_err(|e| b.field_error(f.qn, e))
            })
        };
        Ok([number(0)?, number(1)?])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 39", semantics = "7.12")]
#[wire_scope(qn_data, doc = "Unary number of an LPC subvector.")]
#[wire_scope(qn_base, doc = "Two-bit prefix of an LPC codebook number.")]
#[wire_scope(
    qn_ext,
    doc = "Unary extension of the corresponding escaped LPC prefix."
)]
#[wire_scope(subvector, doc = "LPC index after both codebook numbers.")]
#[wire_scope(component, doc = "Component of the Voronoi extension index.")]
#[wire_scope(coefficient, doc = "Decoded RE8 coefficient, in vector order.")]
#[wire_computed(avq_value, doc = "Signed value before FAC gain or LPC weighting.")]
#[wire_computed(
    codebook_number,
    doc = "Effective codebook after decoding the variable-length number."
)]
pub struct AvqIndex {
    /// Codebook number, signalled in unary or with a base and optional extension (Table 37).
    #[wire(reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 37", role = syntax))]
    qn: CodebookNumber,
    /// Index within the base codebook, absent for the zero vector.
    code_book_index: Option<u16>,
    /// Voronoi extension, present only above Q4.
    kv: Option<[u16; DIMENSION]>,
}

impl AvqIndex {
    /// Effective codebook number after any escape.
    pub const fn qn(&self) -> CodebookNumber {
        self.qn
    }

    /// Base permutation rank. Only Q0 omits the rank.
    pub const fn code_book_index(&self) -> Option<u16> {
        self.code_book_index
    }

    /// Eight raw Voronoi indices for Q5 and above.
    pub const fn kv(&self) -> Option<[u16; DIMENSION]> {
        self.kv
    }

    pub(super) fn read_pair(
        b: &mut impl BitCursor,
        coding: NumberCoding,
    ) -> AACCodecResult<[Self; 2]> {
        let [a, bk] = coding.read_pair(b)?;
        let mut read = |i, book| b.scope_indexed(Self::F.subvector, i, |b| Self::read(b, book));
        Ok([read(0, a)?, read(1, bk)?])
    }

    fn read<C: BitCursor>(b: &mut C, qn: CodebookNumber) -> AACCodecResult<Self> {
        let f = &Self::F;
        b.computed(f.codebook_number, || (SyntaxValue::UInt(qn.0.into()), None));
        let (base, extension) = qn.widths();
        let code_book_index = (base != 0)
            .then(|| b.u16_bits(f.code_book_index, base))
            .transpose()?;
        let kv = if extension == 0 {
            None
        } else {
            let mut values = [0; DIMENSION];
            for (index, value) in values.iter_mut().enumerate() {
                *value =
                    b.scope_indexed(f.component, index as u32, |b| b.u16_bits(f.kv, extension))?;
            }
            Some(values)
        };
        let index = Self {
            qn,
            code_book_index,
            kv,
        };
        if C::TRACING {
            for (i, value) in index.coefficients().into_iter().enumerate() {
                b.scope_indexed(f.coefficient, i as u32, |b| {
                    b.computed(f.avq_value, || (SyntaxValue::Int(i64::from(value)), None));
                    Ok::<_, AACCodecError>(())
                })?;
            }
        }
        Ok(index)
    }
}

/// Forward aliasing cancellation at a transition between coding domains.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 43", semantics = "7.12")]
pub struct FacData {
    /// Quantized transition gain.
    pub fac_gain: u8,
    /// One eight-dimensional vector per transform block.
    pub code_book_indices: Vec<AvqIndex>,
}

impl FacData {
    /// Tables 29 and 35. The FD window determines the transition
    /// length in both directions, even when no correction is coded.
    pub(crate) const fn length(core_samples: usize, short: bool) -> usize {
        core_samples / if short { 16 } else { 8 }
    }

    pub(super) fn read(
        b: &mut impl BitCursor,
        core_samples: usize,
        short: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let fac_gain = b.u8_bits(f.fac_gain, 7)?;
        let code_book_indices = Self::read_indices(b, core_samples, short)?;
        Ok(Self {
            fac_gain,
            code_book_indices,
        })
    }

    /// Internal LPD transitions carry the same vectors without a gain.
    pub(super) fn read_indices(
        b: &mut impl BitCursor,
        core_samples: usize,
        short: bool,
    ) -> AACCodecResult<Vec<AvqIndex>> {
        let f = &Self::F;
        let length = Self::length(core_samples, short);
        let mut code_book_indices = Vec::with_capacity(length / DIMENSION);
        for i in 0..length / DIMENSION {
            code_book_indices.push(b.scope_indexed(f.code_book_indices, i as u32, |b| {
                let qn = CodebookNumber::unary(b)?;
                AvqIndex::read(b, qn)
            })?);
        }
        Ok(code_book_indices)
    }
}
