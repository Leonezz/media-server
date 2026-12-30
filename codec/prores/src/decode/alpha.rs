//! Lossless alpha is run-length coded in slice raster order, independently
//! of the transform blocks and their quantization matrices.
use bytes::Buf;
use wire_codec::{
    BitCursor, BitRead, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith,
    WireSchema,
};

use crate::{
    Alpha, ProResError,
    error::{bounded, invalid},
};

#[derive(Clone, Copy, Debug)]
pub struct AlphaLayout {
    depth: Alpha,
    samples: usize,
    padded: usize,
}

impl AlphaLayout {
    /// Decode an exact sample count, including right-edge padding.
    pub fn exact(depth: Alpha, samples: usize) -> Self {
        Self {
            depth,
            samples,
            padded: samples,
        }
    }
    /// The final macroblock row may cover fewer than 16 lines.
    pub fn slice(depth: Alpha, width_in_mb: u8, rows: u8) -> Result<Self, ProResError> {
        if !matches!(width_in_mb, 1 | 2 | 4 | 8) {
            return Err(invalid("slice_width", width_in_mb));
        }
        if !(1..=16).contains(&rows) {
            return Err(invalid("alpha_rows", rows));
        }
        let stride = 16 * usize::from(width_in_mb);
        Ok(Self {
            depth,
            samples: stride * usize::from(rows),
            padded: stride * 16,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.3", semantics = "6.3.3", semantics = "7.1.2")]
#[wire_transient(
    escape,
    domain = Flag,
    doc = "Selects a full-precision modular difference instead of a short signed difference."
)]
#[wire_transient(
    delta,
    domain = Numeric,
    doc = "Full-width difference added to the preceding alpha value modulo the sample range."
)]
#[wire_transient(
    abs_minus_one,
    domain = Numeric,
    doc = "Magnitude of the short alpha difference minus one."
)]
#[wire_transient(
    sign,
    domain = Flag,
    doc = "Indicates subtraction of the short difference magnitude when set."
)]
#[wire_transient(
    single,
    domain = Flag,
    table = "Table 12",
    doc = "A set bit assigns the new alpha value to a single sample."
)]
#[wire_transient(
    short_run,
    domain = Numeric,
    table = "Table 12",
    doc = "Four-bit run length minus one, with zero introducing the long form."
)]
#[wire_transient(
    long_run,
    domain = Numeric,
    table = "Table 12",
    doc = "Eleven-bit run length minus one for a run of at least seventeen samples."
)]
#[wire_transient(
    zero_bit,
    domain = Reserved,
    doc = "A zero bit aligning the end of the alpha data to an octet boundary."
)]
#[wire_transient(
    trailing_byte,
    local,
    doc = "Unexpected complete byte beyond the aligned end of the alpha samples."
)]
#[wire_scope(data, doc = "Run-length coded alpha values for one slice.")]
#[wire_scope(
    entry,
    doc = "A change in alpha value followed by its repetition count."
)]
#[wire_scope(
    padding_bit,
    doc = "One position in the zero padding to the next byte boundary."
)]
pub struct AlphaSamples {
    #[wire(skip)]
    pub samples: Vec<u16>,
}

impl WireDecodeWith<AlphaLayout> for AlphaSamples {
    type Error = ProResError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: AlphaLayout,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl WireInspectWith<AlphaLayout> for AlphaSamples {
    type Error = ProResError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: AlphaLayout) -> Result<Self, ProResError> {
        let f = Self::F;
        let bits = match ctx.depth {
            Alpha::Eight => 8,
            Alpha::Sixteen => 16,
            Alpha::None => return Err(invalid("alpha_channel_type", 0u8)),
        };
        if ctx.samples == 0 {
            return Err(invalid("alpha_count", 0u8));
        }
        bounded("alpha samples", ctx.samples, 2048)?;
        let len = c.remaining();
        bounded("component bytes", len, usize::from(u16::MAX))?;
        let mut tail = [0; 1];
        c.peek_tail(&mut tail);
        let pad = tail[0].trailing_zeros().min(7) as usize;
        c.msb_bits(f.data, len, |b| {
            let mut samples = Vec::with_capacity(ctx.padded);
            let mut prev = -1i32;
            let mut i = 0;
            // RDD 36 omits bottom padding. Some encoders (prores_ks)
            // code an entire macroblock row even on the lower edge. Allow
            // exactly these two lengths, parsing every run in both cases.
            while samples.len() < ctx.padded {
                if samples.len() == ctx.samples && !b.has_bits(pad + 1) {
                    break;
                }
                let (v, n) = b.scope_indexed(f.entry, i, |b| {
                    let v = alpha(b, prev, bits)?;
                    let n = run(b, ctx.padded - samples.len())?;
                    Ok::<_, ProResError>((v, n))
                })?;
                samples.resize(samples.len() + n, v as u16);
                prev = v;
                i += 1;
            }
            super::align(b, f.padding_bit, f.zero_bit)?;
            if b.has_bits(8) {
                b.u8_bits(f.trailing_byte, 8)?;
                return Err(
                    b.field_error(f.trailing_byte, invalid("alpha_trailing_data", len as u64))
                );
            }
            samples.truncate(ctx.samples);
            Ok(Self { samples })
        })
    }
}

fn alpha(b: &mut impl BitCursor, prev: i32, bits: u32) -> Result<i32, ProResError> {
    let f = AlphaSamples::F;
    let mask = (1 << bits) - 1;
    if b.bit(f.escape)? {
        Ok((prev + b.bits(f.delta, bits)? as i32) & mask)
    } else {
        let mag = 1 + b.bits(f.abs_minus_one, if bits == 8 { 3 } else { 6 })? as i32;
        let negative = b.bit(f.sign)?;
        let value = if negative { prev - mag } else { prev + mag };
        // The same modulo operation is permitted for short differences
        // (7.1.2) and needed for encoders that cross the endpoint.
        Ok(value & mask)
    }
}

fn run(b: &mut impl BitCursor, left: usize) -> Result<usize, ProResError> {
    let f = AlphaSamples::F;
    if b.bit(f.single)? {
        return Ok(1);
    }
    let short = b.u8_bits(f.short_run, 4)?;
    if short == 0 {
        b.try_map_bits(f.long_run, 11, |v| {
            if v < 16 || v as usize >= left {
                return Err(invalid("alpha_run", v + 1));
            }
            Ok((v + 1) as usize)
        })
    } else if usize::from(short) >= left {
        Err(b.field_error(f.short_run, invalid("alpha_run", short + 1)))
    } else {
        Ok(usize::from(short) + 1)
    }
}
