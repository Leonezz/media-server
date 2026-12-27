//! MPEG Surround differential payloads. Each vector has its own direction
//! and largest absolute value. LD-MPS pairs adjacent frequency bands only.
use super::{DecodeError, Input, parameters::Quantizer};
use crate::decode::books::ordered::{Book, lookup};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, SyntaxValue, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="aac.ld_mps.direction", spec=media_standards::ISO_23003_1_2007, clause="5.2")]
#[repr(u8)]
pub enum Direction {
    Frequency = 0,
    Time = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="aac.ld_mps.coding_scheme", spec=media_standards::ISO_23003_1_2007, clause="5.2")]
#[repr(u8)]
pub enum Scheme {
    OneDimensional = 0,
    TwoDimensional = 1,
}

/// Huffman representation of one or two parameter sets.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_differential",spec=media_standards::ISO_23003_2_2018, syntax="Annex B",semantics="Annex B")]
#[wire_scope(direction, doc = "Transmitted differential direction for one set.")]
pub struct Differential {
    /// Whether to code individual deltas or adjacent pairs.
    #[wire(values=Scheme)]
    pub coding_scheme: Scheme,
    /// Vectors in parameter-set order. Their directions precede the shared coding scheme.
    pub vectors: Vec<Vector>,
}

/// A frequency vector starts with an absolute symbol. A time vector consists
/// entirely of differences from the preceding parameter set.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_vector",spec=media_standards::ISO_23003_1_2007, syntax="5.2",semantics="6.1")]
#[wire_scope(escape_group, doc = "Group of radix-packed escape symbols.")]
#[wire_computed(
    escape_delta,
    doc = "One signed difference in the order of the escaped pairs."
)]
#[wire_computed(
    absolute_index,
    doc = "Decoded initial index before removing the CLD offset."
)]
#[wire_computed(
    largest_absolute_value,
    doc = "Maximum magnitude of one component of a paired delta."
)]
pub struct Vector {
    /// Implied frequency direction if no direction bit was present.
    #[wire(values=Direction)]
    pub diff_type: Direction,
    /// Index selecting the largest absolute value in the two-dimensional book.
    pub lav_idx: Option<u8>,
    /// First frequency symbol, decoded using the absolute codebook.
    pub huff_part0: Option<u8>,
    /// Two-dimensional codewords in frequency order.
    pub pairs: Vec<Pair>,
    /// Escaped differences in the same order as the escape codewords.
    pub escape_pcm: Vec<[i8; 2]>,
    /// All one-dimensional symbols, or the unpaired last delta.
    pub singles: Vec<Single>,
}

/// Sign and magnitude of a one-dimensional delta.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_single",spec=media_standards::ISO_23003_1_2007, syntax="Annex A.1",semantics="6.1")]
#[wire_computed(delta, doc = "Signed differential value.")]
pub struct Single {
    /// Unsigned magnitude from the selected Huffman table.
    pub huff_1d: u8,
    /// Sign bit, absent for zero magnitude.
    pub sign: Option<bool>,
}

impl Single {
    pub fn delta(&self) -> i8 {
        let v = self.huff_1d as i8;
        if self.sign == Some(true) { -v } else { v }
    }
}

/// The pair book either gives a representative of a symmetry class or
/// selects a pair deferred to the escape section of this vector.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairSymbol {
    Values(i8, i8),
    Escape,
}

#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_pair",spec=media_standards::ISO_23003_1_2007, syntax="Annex A.1",semantics="6.1")]
#[wire_computed(delta_0, doc = "First signed difference after symmetry restoration.")]
#[wire_computed(delta_1, doc = "Second signed difference after symmetry restoration.")]
#[wire_computed(
    escape,
    doc = "The pair is represented by subsequent grouped PCM symbols."
)]
pub struct Pair {
    /// Signed pair before the optional symmetry operations, or escape.
    pub huff_2d: PairSymbol,
    /// Negate both differences when their sum is non-zero.
    pub negate: Option<bool>,
    /// Exchange the two restored differences when they differ.
    pub swap: Option<bool>,
}
impl Pair {
    pub fn deltas(&self) -> Option<[i8; 2]> {
        let PairSymbol::Values(mut x, mut y) = self.huff_2d else {
            return None;
        };
        if self.negate == Some(true) {
            x = -x;
            y = -y;
        }
        Some(if self.swap == Some(true) {
            [y, x]
        } else {
            [x, y]
        })
    }
}

fn symbol<T: Copy>(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    field: FieldSpec,
    book: Book<T>,
) -> Result<T, DecodeError> {
    let entry = lookup(book, r.lookahead());
    r.bits(b, field, entry.width)?;
    Ok(entry.symbol)
}

impl Differential {
    pub(super) fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        quantizer: Quantizer,
        bands: usize,
        paired: bool,
        allow_time: bool,
    ) -> Result<Self, DecodeError> {
        use Direction::{Frequency, Time};
        let f = &Self::F;
        let mut choose = |i| {
            b.scope_indexed(f.direction, i, |b| {
                r.labeled(b, Vector::F.diff_type, 1, &[Frequency, Time])
            })
        };
        let mut directions = [Frequency; 2];
        if paired || allow_time {
            directions[0] = choose(0)?;
        }
        if paired && (allow_time || directions[0] == Frequency) {
            directions[1] = choose(1)?;
        }
        let coding_scheme = r.labeled(
            b,
            f.coding_scheme,
            1,
            &[Scheme::OneDimensional, Scheme::TwoDimensional],
        )?;
        let mut vectors = Vec::with_capacity(1 + usize::from(paired));
        for (i, &direction) in directions[..=usize::from(paired)].iter().enumerate() {
            vectors.push(b.scope_indexed(f.vectors, i as u32, |b| {
                Vector::read(b, r, quantizer, bands, direction, coding_scheme)
            })?);
        }
        Ok(Self {
            coding_scheme,
            vectors,
        })
    }
}

impl Vector {
    fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        quantizer: Quantizer,
        bands: usize,
        diff_type: Direction,
        scheme: Scheme,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let codes = quantizer.codes();
        let lav_idx = if scheme == Scheme::TwoDimensional {
            // Truncated unary 0, 10, 110, 111.
            let index = r.lookahead().leading_ones().min(3);
            r.bits(b, f.lav_idx, (index + 1).min(3))?;
            b.computed(f.largest_absolute_value, || {
                (SyntaxValue::UInt(quantizer.lav(index as u8).into()), None)
            });
            Some(index as u8)
        } else {
            None
        };
        let huff_part0 = if diff_type == Direction::Frequency {
            let at = r.pos;
            let initial = symbol(b, r, f.huff_part0, codes.absolute)?;
            if initial >= quantizer.levels() {
                return Err(r.invalid(b, f.huff_part0, at, initial));
            }
            b.computed(f.absolute_index, || {
                (SyntaxValue::UInt(initial.into()), None)
            });
            Some(initial)
        } else {
            None
        };
        let mut remaining = bands - usize::from(huff_part0.is_some());
        let mut pairs = Vec::new();
        let mut escape_pcm = Vec::new();
        if let Some(index) = lav_idx {
            let book = codes.pairs[diff_type as usize][index as usize];
            let mut escapes = 0;
            for i in 0..remaining / 2 {
                let pair = b.scope_indexed(f.pairs, i as u32, |b| Pair::read(b, r, book))?;
                escapes += usize::from(pair.huff_2d == PairSymbol::Escape);
                pairs.push(pair);
            }
            remaining %= 2;
            if escapes != 0 {
                escape_pcm = read_escapes(b, r, quantizer.lav(index), escapes)?;
            }
        }
        let mut singles = Vec::with_capacity(remaining);
        for i in 0..remaining {
            singles.push(b.scope_indexed(f.singles, i as u32, |b| {
                let f = &Single::F;
                let huff_1d = symbol(b, r, f.huff_1d, codes.single[diff_type as usize])?;
                let sign = (huff_1d != 0).then(|| r.flag(b, f.sign)).transpose()?;
                let delta = Single { huff_1d, sign };
                b.computed(f.delta, || (SyntaxValue::Int(delta.delta().into()), None));
                Ok::<_, DecodeError>(delta)
            })?);
        }
        Ok(Self {
            diff_type,
            lav_idx,
            huff_part0,
            pairs,
            escape_pcm,
            singles,
        })
    }
}
impl Pair {
    fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        book: Book<PairSymbol>,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let huff_2d = symbol(b, r, f.huff_2d, book)?;
        let (negate, swap) = match huff_2d {
            PairSymbol::Values(x, y) => (
                (x + y != 0).then(|| r.flag(b, f.negate)).transpose()?,
                (x != y).then(|| r.flag(b, f.swap)).transpose()?,
            ),
            PairSymbol::Escape => (None, None),
        };
        let pair = Self {
            huff_2d,
            negate,
            swap,
        };
        if let Some([x, y]) = pair.deltas() {
            b.computed(f.delta_0, || (SyntaxValue::Int(x.into()), None));
            b.computed(f.delta_1, || (SyntaxValue::Int(y.into()), None));
        } else {
            b.computed(f.escape, || (SyntaxValue::Bool(true), None));
        }
        Ok(pair)
    }
}

/// Grouped digits are most significant first. A 15-level code uses one
/// digit per word. A word can end in the middle of an escaped pair.
fn read_escapes(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    lav: u8,
    pairs: usize,
) -> Result<Vec<[i8; 2]>, DecodeError> {
    let f = &Vector::F;
    let levels = 2 * u32::from(lav) + 1;
    let group = match levels {
        3 => 5,
        7 => 6,
        11 => 2,
        15 => 1,
        19 => 4,
        _ => unreachable!("LD-MPS CLD/ICC alphabet"),
    };
    let mut output = vec![[0; 2]; pairs];
    for (i, digits) in output.as_flattened_mut().chunks_mut(group).enumerate() {
        b.scope_indexed(f.escape_group, i as u32, |b| {
            let at = r.pos;
            let range = levels.pow(digits.len() as u32);
            let mut word = r.bits(b, f.escape_pcm, (range - 1).ilog2() + 1)? as u32;
            if word >= range {
                return Err(r.invalid(b, f.escape_pcm, at, word));
            }
            for digit in digits.iter_mut().rev() {
                *digit = (word % levels) as i8 - lav as i8;
                word /= levels;
            }
            for &digit in digits.iter() {
                b.computed(f.escape_delta, || (SyntaxValue::Int(digit.into()), None));
            }
            Ok(())
        })?;
    }
    Ok(output)
}
