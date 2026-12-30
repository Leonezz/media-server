//! SMPTE RDD 36 sections 5.3.2, 7.1.1 and 7.2.
//! One bounded entropy partition, not the complete compressed frame.
use bytes::Buf;
use wire_codec::{
    BitCursor, BitRead, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith,
    WireSchema,
};

use crate::{
    Field, ProResError,
    error::{bounded, invalid},
};

/// Geometry of one Y, Cb or Cr partition. 4 blocks per macroblock,
/// except for the two chroma blocks in 4:2:2.
#[derive(Clone, Copy, Debug)]
pub struct BlockLayout {
    pub blocks: u8,
    pub field: Field,
}

impl BlockLayout {
    /// Frequency scan order as indices into raster-ordered coefficients.
    pub fn scan(self) -> &'static [usize; 64] {
        if self.field == Field::Progressive {
            &PROGRESSIVE
        } else {
            &INTERLACED
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.2", semantics = "6.3.2", semantics = "7.1.1")]
#[wire_transient(bit, domain = Flag, doc = "One bit of the unary prefix, terminated by a one.")]
#[wire_transient(
    suffix,
    domain = Contextual,
    doc = "Remaining bits of a coefficient codeword, with length selected by its prefix and codebook."
)]
#[wire_transient(
    sign,
    domain = Flag,
    doc = "Sign of a nonzero AC coefficient, with one identifying a negative value."
)]
#[wire_transient(
    zero_bit,
    domain = Reserved,
    doc = "Zero bit used to align the end of the coefficient symbols to a byte boundary."
)]
#[wire_transient(
    zero_byte,
    domain = Reserved,
    doc = "All-zero octet following byte alignment of the coded component."
)]
#[wire_scope(
    data,
    doc = "Entropy-coded transform coefficients of one colour component in a slice."
)]
#[wire_scope(
    first_dc_coeff,
    doc = "DC value of the first transform block of the component."
)]
#[wire_scope(
    dc_coeff_difference,
    doc = "Coded change from the previous transform block's DC value."
)]
#[wire_scope(
    prefix,
    doc = "One position in the variable-length prefix of a coefficient codeword."
)]
#[wire_scope(
    ac,
    doc = "Run, magnitude and sign of a nonzero AC coefficient in scan order."
)]
#[wire_scope(
    run,
    doc = "Number of zero AC coefficients preceding the next nonzero coefficient."
)]
#[wire_scope(
    abs_level_minus_1,
    doc = "Absolute value of the nonzero AC coefficient minus one."
)]
#[wire_scope(
    padding_bit,
    doc = "One bit position used for zero alignment at the end of the component."
)]
#[wire_scope(
    padding_byte,
    doc = "One of up to three optional zero octets after alignment."
)]
pub struct Coefficients {
    /// Quantized coefficients in raster order within each coded block.
    #[wire(skip)]
    pub blocks: Vec<[i32; 64]>,
}

impl WireDecodeWith<BlockLayout> for Coefficients {
    type Error = ProResError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: BlockLayout,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl WireInspectWith<BlockLayout> for Coefficients {
    type Error = ProResError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: BlockLayout) -> Result<Self, ProResError> {
        let n = usize::from(ctx.blocks);
        if !matches!(n, 2 | 4 | 8 | 16 | 32) {
            return Err(invalid("num_blocks", ctx.blocks));
        }
        let len = c.remaining();
        bounded("component bytes", len, usize::from(u16::MAX))?;
        // endOfData() recognizes at most 31 trailing zero bits. Look only
        // inside this partition. The padding itself is consumed below.
        let mut tail = [0u8; 4];
        let used = c.peek_tail(&mut tail);
        tail.rotate_right(4 - used);
        let pad = (u32::from_be_bytes(tail).trailing_zeros() as usize).min(31);
        let f = Self::F;
        c.msb_bits(f.data, len, |b| {
            let mut blocks = vec![[0; 64]; n];
            read_dc(b, &mut blocks)?;
            read_ac(b, &mut blocks, ctx.scan(), pad)?;
            super::align(b, f.padding_bit, f.zero_bit)?;
            for i in 0..3 {
                if !b.has_bits(8) {
                    break;
                }
                b.scope_indexed(f.padding_byte, i, |b| {
                    b.try_map_bits(f.zero_byte, 8, |v| {
                        if v == 0 {
                            Ok(0u8)
                        } else {
                            Err(invalid("zero_byte", v))
                        }
                    })
                })?;
            }
            Ok(Self { blocks })
        })
    }
}

// The combination code starts with a number of Rice quotients, then
// continues with an offset exponential Golomb code. A pure exponential
// code has no Rice quotients.
#[derive(Clone, Copy)]
struct Code {
    rice_count: u32,
    rice_order: u32,
    exp_order: u32,
}

fn exp(k: u32) -> Code {
    Code {
        rice_count: 0,
        rice_order: 0,
        exp_order: k,
    }
}

fn combo(last: u32, r: u32, e: u32) -> Code {
    Code {
        rice_count: last + 1,
        rice_order: r,
        exp_order: e,
    }
}

impl Code {
    fn symbol(self, b: &mut impl BitCursor) -> Result<u32, ProResError> {
        let f = Coefficients::F;
        let mut q = 0;
        while !b.scope_indexed(f.prefix, q, |b| {
            let bit = b.bit(f.bit)?;
            if !bit && q + self.exp_order >= self.rice_count + 23 {
                return Err(b.field_error(f.bit, invalid("coefficient_prefix", q + 1)));
            }
            Ok(bit)
        })? {
            q += 1;
        }
        // At most 24 bits per symbol. Even 32 accumulated DC deltas
        // then fit in i32, well beyond the transform's 12 integer bits.
        let (start, width) = if q < self.rice_count {
            (q << self.rice_order, self.rice_order)
        } else {
            let width = q - self.rice_count + self.exp_order;
            (
                (self.rice_count << self.rice_order) + (1u32 << width) - (1 << self.exp_order),
                width,
            )
        };
        let extra = if width == 0 {
            0
        } else {
            b.bits(f.suffix, width)? as u32
        };
        Ok(start + extra)
    }

    fn signed(self, b: &mut impl BitCursor) -> Result<i32, ProResError> {
        let n = self.symbol(b)? as i32;
        Ok(if n & 1 == 0 { n / 2 } else { -(n + 1) / 2 })
    }
}

fn read_dc(b: &mut impl BitCursor, blocks: &mut [[i32; 64]]) -> Result<(), ProResError> {
    let f = Coefficients::F;
    let mut dc = b.scope(f.first_dc_coeff, |b| exp(5).signed(b))?;
    blocks[0][0] = dc;
    let mut delta = 3i32;
    for (i, block) in blocks.iter_mut().enumerate().skip(1) {
        let code = match delta.unsigned_abs() {
            0 => exp(0),
            1 => exp(1),
            2 => combo(1, 2, 3),
            _ => exp(3),
        };
        let v = b.scope_indexed(f.dc_coeff_difference, i as u32, |b| code.signed(b))?;
        delta = if delta < 0 { -v } else { v };
        dc += delta;
        block[0] = dc;
    }
    Ok(())
}

fn run_code(previous: u32) -> Code {
    match previous {
        0..=1 => combo(2, 0, 1),
        2..=3 => combo(1, 0, 1),
        4 => exp(0),
        5..=8 => combo(1, 1, 2),
        9..=14 => exp(1),
        _ => exp(2),
    }
}

fn level_code(previous: u32) -> Code {
    match previous {
        0 => combo(2, 0, 2),
        1 => combo(1, 0, 1),
        2 => combo(2, 0, 1),
        3 => exp(0),
        4..=7 => exp(1),
        _ => exp(2),
    }
}

fn read_ac(
    b: &mut impl BitCursor,
    blocks: &mut [[i32; 64]],
    scan: &[usize; 64],
    pad: usize,
) -> Result<(), ProResError> {
    let f = Coefficients::F;
    let n = blocks.len();
    let (mut pos, mut run, mut level, mut i) = (n, 4, 1, 0);
    while b.has_bits(pad + 1) {
        b.scope_indexed(f.ac, i, |b| {
            run = b.scope(f.run, |b| {
                let v = run_code(run).symbol(b)?;
                if v as usize >= n * 64 - pos {
                    return Err(invalid("run", v));
                }
                Ok(v)
            })?;
            pos += run as usize;
            level = b.scope(f.abs_level_minus_1, |b| level_code(level).symbol(b))?;
            let sign = if b.bit(f.sign)? { -1 } else { 1 };
            blocks[pos % n][scan[pos / n]] = sign * (level as i32 + 1);
            pos += 1;
            Ok::<_, ProResError>(())
        })?;
        i += 1;
    }
    Ok(())
}

// Invert the coordinates in RDD 36 figures 4 and 5 at compile time.
const fn scan(pattern: [usize; 64]) -> [usize; 64] {
    let mut result = [0; 64];
    let mut i = 0;
    while i < 64 {
        result[pattern[i]] = i;
        i += 1;
    }
    result
}
#[rustfmt::skip]
const PROGRESSIVE:[usize;64]=scan([
     0, 1, 4, 5,16,17,21,22,  2, 3, 6, 7,18,20,23,28,
     8, 9,12,13,19,24,27,29, 10,11,14,15,25,26,30,31,
    32,33,37,38,45,46,53,54, 34,36,39,44,47,52,55,60,
    35,40,43,48,51,56,59,61, 41,42,49,50,57,58,62,63,
]);
#[rustfmt::skip]
const INTERLACED:[usize;64]=scan([
     0, 2, 8,10,32,34,35,41,  1, 3, 9,11,33,36,40,42,
     4, 6,12,14,37,39,43,49,  5, 7,13,15,38,44,48,50,
    16,18,19,25,45,47,51,57, 17,20,24,26,46,52,56,58,
    21,23,27,30,53,55,59,62, 22,28,29,31,54,60,61,63,
]);
