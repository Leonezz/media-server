//! MPEG Surround single differences, frequency pairs and time pairs.
use super::{Kind, Quantizer, SpatialInput};
use crate::codebook::ordered::{Book, lookup};
use wire_codec::{
    BitCursor, ComputedSpec, FieldSpec, InspectLabel, ScopeSpec, SyntaxValue, WireSchema,
};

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

impl Direction {
    fn read<B: BitCursor, R: SpatialInput<B>>(b: &mut B, r: &mut R) -> Result<Self, R::Error> {
        r.labeled(b, Vector::F.diff_type, 1, &[Self::Frequency, Self::Time])
    }
    /// ISO/IEC 23003-3:2020 Table 64. The first dependent set can
    /// predict backwards. A pair can instead predict its first set forwards.
    pub(crate) fn read_group<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        scope: ScopeSpec,
        paired: bool,
        allow_back: bool,
    ) -> Result<[Self; 2], R::Error> {
        let mut choose = |i| b.scope_indexed(scope, i, |b| Self::read(b, r));
        let mut directions = [Self::Frequency; 2];
        if paired || allow_back {
            directions[0] = choose(0)?;
        }
        if paired && (allow_back || directions[0] == Self::Frequency) {
            directions[1] = choose(1)?;
        }
        Ok(directions)
    }
}

impl Scheme {
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        field: FieldSpec,
    ) -> Result<Self, R::Error> {
        r.labeled(b, field, 1, &[Self::OneDimensional, Self::TwoDimensional])
    }
}

/// A frequency vector starts with an absolute symbol. A time vector consists
/// entirely of differences from its reference parameter set.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_vector",spec=media_standards::ISO_23003_1_2007, syntax="5.2",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 65",role=syntax),reference(spec=media_standards::ISO_23003_3_2020,clause="Table 66",role=syntax),semantics="6.1")]
#[wire_computed(
    absolute_index,
    doc = "Decoded initial index, before offset removal for CLD."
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
    /// Adjacent frequency pairs. Empty in one-dimensional mode.
    #[wire(skip)]
    pub paired: PairSequence,
    /// All one-dimensional symbols, or the unpaired last delta.
    pub singles: Vec<Single>,
}

/// One codeword per band across a pair of parameter sets.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(name="huff_data_2d_time_pair",spec=media_standards::ISO_23003_3_2020,syntax="Table 67",semantics="6.2.13.2")]
#[wire_scope(initial_set, doc = "Initial index for one of the two parameter sets.")]
#[wire_computed(
    absolute_index,
    doc = "Decoded initial index, before offset removal for CLD."
)]
#[wire_computed(
    largest_absolute_value,
    doc = "Maximum magnitude of one component of a paired delta."
)]
pub struct TimePairs {
    /// Directions read by the containing differential group.
    #[wire(skip)]
    pub diff_type: [Direction; 2],
    /// Shared largest-absolute-value codebook index.
    pub lav_idx: u8,
    /// Initial indices in set order, absent for two time differences.
    pub huff_part0: Option<[u8; 2]>,
    #[wire(skip)]
    pub paired: PairSequence,
}

/// Pair codewords followed by a single stream of interleaved escape digits.
#[derive(Clone, Debug, Default, Eq, PartialEq, WireSchema)]
#[wire(name="mps_pair_sequence",spec=media_standards::ISO_23003_3_2020,syntax="Table 66",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 67",role=syntax),reference(spec=media_standards::ISO_23003_1_2007,clause="5.2",role=syntax))]
#[wire_scope(escape_group, doc = "Group of radix-packed escape symbols.")]
#[wire_computed(
    escape_delta,
    doc = "One signed difference in the order of the escaped pairs."
)]
pub struct PairSequence {
    /// Two-dimensional codewords in frequency order.
    pub pairs: Vec<Pair>,
    /// Escaped differences in the same order as the escape codewords.
    pub escape_pcm: Vec<[i8; 2]>,
}

/// Magnitude and optional sign of a one-dimensional delta.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_single",spec=media_standards::ISO_23003_1_2007, syntax="Annex A.1",reference(spec=media_standards::ISO_23003_3_2020,clause="Annex A.3",role=syntax),semantics="6.1")]
#[wire_computed(delta, doc = "Differential value after the optional sign bit.")]
pub struct Single {
    /// Unsigned magnitude from the selected Huffman table.
    pub huff_1d: u8,
    /// Sign bit, absent for zero magnitude and IPD.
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
#[wire(id="ld_mps_pair",spec=media_standards::ISO_23003_1_2007, syntax="Annex A.1",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 68",role=syntax),reference(spec=media_standards::ISO_23003_3_2020,clause="Annex A.3",role=syntax),semantics="6.1")]
#[wire_computed(delta_0, doc = "First difference after symmetry restoration.")]
#[wire_computed(delta_1, doc = "Second difference after symmetry restoration.")]
#[wire_computed(
    escape,
    doc = "The pair is represented by subsequent grouped PCM symbols."
)]
pub struct Pair {
    /// Pair before the optional symmetry operations, or escape.
    pub huff_2d: PairSymbol,
    /// Negate CLD/ICC differences when their sum is non-zero. Absent for IPD.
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

fn symbol<B: BitCursor, R: SpatialInput<B>, T: Copy>(
    b: &mut B,
    r: &mut R,
    field: FieldSpec,
    book: Book<T>,
) -> Result<T, R::Error> {
    let entry = lookup(book, r.lookahead(b)?);
    r.bits(b, field, entry.width)?;
    Ok(entry.symbol)
}

impl Vector {
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        quantizer: Quantizer,
        bands: usize,
        diff_type: Direction,
        scheme: Scheme,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let codes = quantizer.codes();
        let lav_idx = (scheme == Scheme::TwoDimensional)
            .then(|| read_lav(b, r, quantizer, f.lav_idx, f.largest_absolute_value))
            .transpose()?;
        let huff_part0 = (diff_type == Direction::Frequency)
            .then(|| read_absolute(b, r, quantizer, f.huff_part0, f.absolute_index))
            .transpose()?;
        let mut remaining = bands - usize::from(huff_part0.is_some());
        let paired = if let Some(index) = lav_idx {
            let book = codes.frequency[diff_type as usize][index as usize];
            let seq = PairSequence::read(
                b,
                r,
                quantizer.kind,
                book,
                quantizer.lav(index),
                remaining / 2,
            )?;
            remaining %= 2;
            seq
        } else {
            PairSequence::default()
        };
        let mut singles = Vec::with_capacity(remaining);
        for i in 0..remaining {
            singles.push(b.scope_indexed(f.singles, i as u32, |b| {
                let f = &Single::F;
                let huff_1d = symbol(b, r, f.huff_1d, codes.single[diff_type as usize])?;
                let sign = (huff_1d != 0 && quantizer.kind != Kind::Ipd)
                    .then(|| r.flag(b, f.sign))
                    .transpose()?;
                let delta = Single { huff_1d, sign };
                b.computed(f.delta, || (SyntaxValue::Int(delta.delta().into()), None));
                Ok::<_, R::Error>(delta)
            })?);
        }
        Ok(Self {
            diff_type,
            lav_idx,
            huff_part0,
            paired,
            singles,
        })
    }
}

fn read_lav<B: BitCursor, R: SpatialInput<B>>(
    b: &mut B,
    r: &mut R,
    q: Quantizer,
    field: FieldSpec,
    derived: ComputedSpec,
) -> Result<u8, R::Error> {
    // Truncated unary 0, 10, 110, 111.
    let index = r.lookahead(b)?.leading_ones().min(3);
    r.bits(b, field, (index + 1).min(3))?;
    b.computed(derived, || {
        (SyntaxValue::UInt(q.lav(index as u8).into()), None)
    });
    Ok(index as u8)
}

fn read_absolute<B: BitCursor, R: SpatialInput<B>>(
    b: &mut B,
    r: &mut R,
    q: Quantizer,
    field: FieldSpec,
    derived: ComputedSpec,
) -> Result<u8, R::Error> {
    let at = r.mark();
    let value = symbol(b, r, field, q.codes().absolute)?;
    if value >= q.huffman_levels() {
        return Err(r.invalid(
            b,
            field,
            at,
            value,
            "MPEG Surround initial index exceeds quantizer range",
        ));
    }
    b.computed(derived, || (SyntaxValue::UInt(value.into()), None));
    Ok(value)
}

impl TimePairs {
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        q: Quantizer,
        bands: usize,
        diff_type: [Direction; 2],
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let lav_idx = read_lav(b, r, q, f.lav_idx, f.largest_absolute_value)?;
        // A mixed pair also sends two starting indices, but selects the
        // time-difference book for the remaining bands.
        let huff_part0 = if diff_type.contains(&Direction::Frequency) {
            let mut indices = [0; 2];
            for (i, index) in indices.iter_mut().enumerate() {
                *index = b.scope_indexed(f.initial_set, i as u32, |b| {
                    read_absolute(b, r, q, f.huff_part0, f.absolute_index)
                })?;
            }
            Some(indices)
        } else {
            None
        };
        let direction = if diff_type.contains(&Direction::Time) {
            Direction::Time
        } else {
            Direction::Frequency
        };
        let book = q.codes().time[direction as usize][lav_idx as usize];
        let count = bands - usize::from(huff_part0.is_some());
        let paired = PairSequence::read(b, r, q.kind, book, q.lav(lav_idx), count)?;
        Ok(Self {
            diff_type,
            lav_idx,
            huff_part0,
            paired,
        })
    }
}

impl PairSequence {
    fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        kind: Kind,
        book: Book<PairSymbol>,
        lav: u8,
        count: usize,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let mut pairs = Vec::with_capacity(count);
        let mut escapes = 0;
        for i in 0..count {
            let pair = b.scope_indexed(f.pairs, i as u32, |b| Pair::read(b, r, book, kind))?;
            escapes += usize::from(pair.huff_2d == PairSymbol::Escape);
            pairs.push(pair);
        }
        let escape_pcm = read_escapes(b, r, lav, escapes)?;
        Ok(Self { pairs, escape_pcm })
    }
}
impl Pair {
    fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        book: Book<PairSymbol>,
        kind: Kind,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let huff_2d = symbol(b, r, f.huff_2d, book)?;
        let (negate, swap) = match huff_2d {
            PairSymbol::Values(x, y) => (
                (x + y != 0 && kind != Kind::Ipd)
                    .then(|| r.flag(b, f.negate))
                    .transpose()?,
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
fn read_escapes<B: BitCursor, R: SpatialInput<B>>(
    b: &mut B,
    r: &mut R,
    lav: u8,
    pairs: usize,
) -> Result<Vec<[i8; 2]>, R::Error> {
    let f = &PairSequence::F;
    let levels = 2 * u32::from(lav) + 1;
    let group = match levels {
        3 => 5,
        7 => 6,
        11 => 2,
        15 => 1,
        19 => 4,
        _ => unreachable!("MPEG Surround escape alphabet"),
    };
    let mut output = vec![[0; 2]; pairs];
    for (i, digits) in output.as_flattened_mut().chunks_mut(group).enumerate() {
        b.scope_indexed(f.escape_group, i as u32, |b| {
            let at = r.mark();
            let range = levels.pow(digits.len() as u32);
            let mut word = r.bits(b, f.escape_pcm, (range - 1).ilog2() + 1)? as u32;
            if word >= range {
                return Err(r.invalid(
                    b,
                    f.escape_pcm,
                    at,
                    word,
                    "MPEG Surround escape word outside packed range",
                ));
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
