//! USAC algebraic vector quantization, ISO/IEC 23003-3:2020
//! Tables 37, 39, 43 and §7.12. Each index describes eight components.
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

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 39", semantics = "7.12")]
#[wire_scope(component, doc = "Component of the Voronoi extension index.")]
#[wire_computed(
    codebook_number,
    doc = "Effective codebook after decoding the Q0 and Q1 special cases."
)]
pub struct AvqIndex {
    /// Modified unary code for the codebook number (Table 37).
    #[wire(reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 37", role = syntax))]
    pub qn: CodebookNumber,
    /// Index within the base codebook, absent for the zero vector.
    pub code_book_index: Option<u16>,
    /// Voronoi extension, present only above Q4.
    pub kv: Option<[u16; DIMENSION]>,
}

impl AvqIndex {
    fn read(b: &mut impl BitCursor, qn: CodebookNumber) -> AACCodecResult<Self> {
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
        Ok(Self {
            qn,
            code_book_index,
            kv,
        })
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
    pub(super) fn read(
        b: &mut impl BitCursor,
        core_samples: usize,
        short: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let fac_gain = b.u8_bits(f.fac_gain, 7)?;
        // Tables 29 and 99. Both 768 and 1024 divide exactly.
        let length = core_samples / if short { 16 } else { 8 };
        let mut code_book_indices = Vec::with_capacity(length / DIMENSION);
        for i in 0..length / DIMENSION {
            code_book_indices.push(b.scope_indexed(f.code_book_indices, i as u32, |b| {
                let qn = CodebookNumber::unary(b)?;
                AvqIndex::read(b, qn)
            })?);
        }
        Ok(Self {
            fac_gain,
            code_book_indices,
        })
    }
}
