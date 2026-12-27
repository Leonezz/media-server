//! Lossless alpha is run-length coded in slice raster order, independently
//! of the transform blocks and their quantization matrices.
use std::ops::Range;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith,
    WireSchema,
};

use crate::{
    Alpha, ProResError, Slice,
    error::{bounded, invalid},
};

use super::MB;

const MAX_SAMPLES: usize = 8 * MB * MB;
const SHORT_RUN_BITS: u32 = 4;
const LONG_RUN_BITS: u32 = 11;
const FIRST_LONG_RUN_MINUS_ONE: u16 = 1 << SHORT_RUN_BITS;

#[derive(Clone, Copy, Debug)]
pub struct AlphaLayout {
    bits: u32,
    samples: usize,
    padded: usize,
}

impl AlphaLayout {
    /// Decode an exact sample count, including right-edge padding.
    pub fn exact(depth: Alpha, samples: usize) -> Result<Self, ProResError> {
        let bits = depth
            .bit_depth()
            .ok_or_else(|| invalid("alpha_channel_type", 0u8))?;
        if samples == 0 {
            return Err(invalid("alpha_count", 0u8));
        }
        bounded("alpha samples", samples, MAX_SAMPLES)?;
        Ok(Self {
            bits: bits.into(),
            samples,
            padded: samples,
        })
    }

    /// The final macroblock row may cover fewer than 16 lines.
    pub fn slice(depth: Alpha, width_in_mb: u8, rows: u8) -> Result<Self, ProResError> {
        if !matches!(width_in_mb, 1 | 2 | 4 | 8) {
            return Err(invalid("slice_width", width_in_mb));
        }
        if !(1..=MB).contains(&usize::from(rows)) {
            return Err(invalid("alpha_rows", rows));
        }
        let stride = MB * usize::from(width_in_mb);
        Ok(Self {
            padded: stride * MB,
            ..Self::exact(depth, stride * usize::from(rows))?
        })
    }
    /// The stored alpha rows are local to one picture, including fields.
    pub fn for_slice(
        depth: Alpha,
        slice: &Slice,
        picture_height: usize,
    ) -> Result<Self, ProResError> {
        let top = usize::from(slice.mb_y) * MB;
        let rows = picture_height.saturating_sub(top).min(MB);
        Self::slice(depth, slice.width_in_mb, rows as u8)
    }

    /// Replay one stored sample without allocating an expanded plane. Finish
    /// validating the entire partition before publishing the selected run.
    pub fn trace(self, raw: Bytes, selected: usize) -> Result<AlphaTrace, ProResError> {
        if selected >= self.samples {
            return Err(invalid("alpha_sample", selected as u64));
        }
        let mut reader = ByteReader::from_bytes(raw);
        let mut selected_entry = None;
        let mut bit = 0;
        scan(&mut reader, self, |entry| {
            if selected_entry.is_some() {
                return;
            }
            let split = bit + entry.difference.coded_bits(self.bits);
            let end = split + entry.run.coded_bits();
            if entry.samples().contains(&selected) {
                selected_entry = Some(AlphaTrace {
                    entry: entry.index,
                    first: entry.first,
                    selected,
                    previous: entry.previous,
                    difference: entry.difference,
                    run: entry.run,
                    value: entry.value,
                    difference_bits: bit..split,
                    run_bits: split..end,
                });
            }
            bit = end;
        })?;
        selected_entry.ok_or_else(|| invalid("alpha_sample", selected as u64))
    }
}

/// A complete run and its selected position in slice raster order. Bit
/// ranges are relative to the first byte of the alpha partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlphaTrace {
    pub entry: usize,
    pub first: usize,
    pub selected: usize,
    /// The first run uses the normative initial value of −1.
    pub previous: Option<u16>,
    pub difference: AlphaDifference,
    pub run: AlphaRun,
    pub value: u16,
    pub difference_bits: Range<usize>,
    pub run_bits: Range<usize>,
}

impl AlphaTrace {
    /// Numeric leaf to reveal in a syntax inspector. The complete difference
    /// code also contains the escape flag and, for a short code, its sign.
    pub fn difference_field(&self) -> Range<usize> {
        let signed = matches!(self.difference, AlphaDifference::Short(_));
        self.difference_bits.start + 1..self.difference_bits.end - usize::from(signed)
    }

    /// Target the length itself, not the short/long discriminator. In the
    /// single-sample case the single flag is the entire code.
    pub fn run_field(&self) -> Range<usize> {
        let width = match self.run {
            AlphaRun::Single => 1,
            AlphaRun::Short(_) => SHORT_RUN_BITS,
            AlphaRun::Long(_) => LONG_RUN_BITS,
        };
        self.run_bits.end - width as usize..self.run_bits.end
    }
}

/// The two alpha_difference codes in RDD 36 Tables 13 and 14.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaDifference {
    Short(ShortDifference),
    Modulo(ModuloDifference),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.3", semantics = "6.3.3", semantics = "7.1.2")]
pub struct ShortDifference {
    /// Magnitude of the short alpha difference minus one.
    pub abs_minus_one: u8,
    /// Indicates subtraction of the short difference magnitude when set.
    pub sign: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.3", semantics = "6.3.3", semantics = "7.1.2")]
pub struct ModuloDifference {
    /// Full-width difference added to the preceding alpha value modulo the sample range.
    pub delta: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.3", semantics = "6.3.3", semantics = "7.1.2", table = "Table 12")]
pub struct ShortRun {
    /// Four-bit run length minus one, with zero introducing the long form.
    short_run: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.3", semantics = "6.3.3", semantics = "7.1.2", table = "Table 12")]
pub struct LongRun {
    /// Eleven-bit run length minus one for a run of at least seventeen samples.
    long_run: u16,
}

/// The alpha_run code form, retaining the original run length field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaRun {
    Single,
    Short(ShortRun),
    Long(LongRun),
}

struct Entry {
    index: usize,
    first: usize,
    previous: Option<u16>,
    difference: AlphaDifference,
    run: AlphaRun,
    value: u16,
}

impl Entry {
    fn samples(&self) -> Range<usize> {
        self.first..self.first + self.run.count()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3.3", semantics = "6.3.3", semantics = "7.1.2")]
#[wire_transient(
    escape,
    doc = "Selects a full-precision modular difference instead of a short signed difference."
)]
#[wire_transient(
    single,
    table = "Table 12",
    doc = "A set bit assigns the new alpha value to a single sample."
)]
#[wire_transient(
    zero_bit,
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
        let mut samples = Vec::new();
        scan(c, ctx, |entry| {
            if entry.first == 0 {
                samples.reserve_exact(ctx.samples);
            }
            samples.resize(entry.samples().end.min(ctx.samples), entry.value);
        })?;
        Ok(Self { samples })
    }
}

fn scan<C: ByteCursor>(
    c: &mut C,
    ctx: AlphaLayout,
    mut emit: impl FnMut(Entry),
) -> Result<(), ProResError> {
    let f = AlphaSamples::F;
    let bits = ctx.bits;
    let len = c.remaining();
    bounded("component bytes", len, usize::from(u16::MAX))?;
    let mut tail = [0; 1];
    c.peek_tail(&mut tail);
    let pad = tail[0].trailing_zeros().min(7) as usize;
    c.msb_bits(f.data, len, |b| {
        let mut previous = None;
        let mut first = 0;
        let mut index = 0;
        // RDD 36 omits bottom padding. Some encoders (prores_ks)
        // code an entire macroblock row even on the lower edge. Allow
        // exactly these two lengths, parsing every run in both cases.
        while first < ctx.padded {
            if first == ctx.samples && !b.has_bits(pad + 1) {
                break;
            }
            let (difference, run) = b.scope_indexed(f.entry, index, |b| {
                let delta = AlphaDifference::read(b, bits)?;
                let run = AlphaRun::read(b, ctx.padded - first)?;
                Ok::<_, ProResError>((delta, run))
            })?;
            // Initial −1, modulo wrapping and short endpoint crossings
            // all use the same reconstruction (RDD 36 §7.1.2).
            let value =
                ((previous.map_or(-1, i32::from) + difference.value()) & ((1 << bits) - 1)) as u16;
            emit(Entry {
                index: index as usize,
                first,
                previous,
                difference,
                run,
                value,
            });
            first += run.count();
            previous = Some(value);
            index += 1;
        }
        super::align(b, f.padding_bit, f.zero_bit)?;
        if b.has_bits(8) {
            b.u8_bits(f.trailing_byte, 8)?;
            return Err(b.field_error(f.trailing_byte, invalid("alpha_trailing_data", len as u64)));
        }
        Ok(())
    })
}

impl AlphaDifference {
    fn magnitude_bits(bits: u32) -> u32 {
        if bits == 8 { 3 } else { 6 }
    }

    fn read(b: &mut impl BitCursor, bits: u32) -> Result<Self, ProResError> {
        if b.bit(AlphaSamples::F.escape)? {
            Ok(Self::Modulo(ModuloDifference {
                delta: b.u16_bits(ModuloDifference::F.delta, bits)?,
            }))
        } else {
            Ok(Self::Short(ShortDifference {
                abs_minus_one: b
                    .u8_bits(ShortDifference::F.abs_minus_one, Self::magnitude_bits(bits))?,
                sign: b.bit(ShortDifference::F.sign)?,
            }))
        }
    }

    pub fn value(self) -> i32 {
        match self {
            Self::Modulo(d) => i32::from(d.delta),
            Self::Short(d) => {
                let mag = 1 + i32::from(d.abs_minus_one);
                if d.sign { -mag } else { mag }
            }
        }
    }

    fn coded_bits(self, bits: u32) -> usize {
        match self {
            Self::Modulo(_) => 1 + bits as usize,
            Self::Short(_) => 2 + Self::magnitude_bits(bits) as usize,
        }
    }
}

impl AlphaRun {
    pub fn count(self) -> usize {
        match self {
            Self::Single => 1,
            Self::Short(v) => 1 + usize::from(v.short_run),
            Self::Long(v) => 1 + usize::from(v.long_run),
        }
    }

    fn coded_bits(self) -> usize {
        match self {
            Self::Single => 1,
            Self::Short(_) => 1 + SHORT_RUN_BITS as usize,
            Self::Long(_) => 1 + SHORT_RUN_BITS as usize + LONG_RUN_BITS as usize,
        }
    }

    fn read(b: &mut impl BitCursor, left: usize) -> Result<Self, ProResError> {
        if b.bit(AlphaSamples::F.single)? {
            return Ok(Self::Single);
        }
        let short_run = b.u8_bits(ShortRun::F.short_run, SHORT_RUN_BITS)?;
        if short_run == 0 {
            let long_run = b.try_map_bits(LongRun::F.long_run, LONG_RUN_BITS, |v| {
                if v < u64::from(FIRST_LONG_RUN_MINUS_ONE) || v as usize >= left {
                    return Err(invalid("alpha_run", v + 1));
                }
                Ok(v as u16)
            })?;
            Ok(Self::Long(LongRun { long_run }))
        } else if usize::from(short_run) >= left {
            Err(b.field_error(ShortRun::F.short_run, invalid("alpha_run", short_run + 1)))
        } else {
            Ok(Self::Short(ShortRun { short_run }))
        }
    }
}
