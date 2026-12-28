//! One H.262 non-scalable slice, starting at its three-byte prefix.
//! Callers select the active sequence and picture. Header-only readers
//! keep the original range and do not instantiate any macroblocks.
mod context;
mod macroblock;
mod motion;
mod tables;

use super::{StartCode, codes::SlicePosition};
use crate::{VideoError, VideoResult, error::invalid, start};
use bytes::Buf;
use std::{fmt, num::NonZeroU8};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, MsbLookahead, StructSchema, WireDecodeWith,
    WireInspectWith, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

pub use context::NonScalable;
pub use macroblock::{Macroblock, MacroblockType, Patterns, Prediction};
pub use motion::{
    Axis, Differential, FieldMode, FrameMode, MotionCode, MotionMode, MotionVector, Vectors,
};

const NEXT_START_BITS: usize = 23;
const SCALE_BITS: u32 = 5;

fn scale(b: &mut impl BitCursor, field: FieldSpec) -> VideoResult<NonZeroU8> {
    b.try_map_bits(field, SCALE_BITS, |v| {
        NonZeroU8::new(v as u8).ok_or_else(|| invalid("quantiser_scale_code", v))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.4",semantics="6.3.16")]
#[wire_transient(
    slice_picture_id_enable,
    doc = "Distinguishes an active ID from fixed zero bits."
)]
pub struct SliceExtension {
    /// Every macroblock must be intra-coded when this flag is set.
    pub intra_slice: bool,
    /// Optional six-bit picture identifier, including enabled ID zero.
    pub slice_picture_id: Option<u8>,
}

impl SliceExtension {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let intra_slice = b.bit(f.intra_slice)?;
        let enabled = b.bit(f.slice_picture_id_enable)?;
        let slice_picture_id = b.try_map_bits(f.slice_picture_id, 6, |v| {
            if !enabled && v != 0 {
                return Err(invalid("slice_picture_id", v));
            }
            Ok::<_, VideoError>(v as u8)
        })?;
        Ok(Self {
            intra_slice,
            slice_picture_id: enabled.then_some(slice_picture_id),
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.4",semantics="6.3.16")]
#[wire_transient(start_code_prefix, doc = "Byte-aligned 00 00 01 prefix.")]
#[wire_transient(slice_extension_flag, doc = "Set before the optional slice extension.")]
#[wire_transient(extra_bit_slice, doc = "Indicates a further information octet.")]
#[wire_transient(
    zero_bit,
    doc = "Zero alignment and stuffing before the following start code."
)]
#[wire_scope(data, doc = "Slice header and consecutive macroblocks.")]
#[wire_scope(extension, doc = "Optional intra and picture identifier constraints.")]
#[wire_scope(extra, doc = "One reserved information octet.")]
#[wire_scope(macroblock, doc = "One coded macroblock in transmission order.")]
pub struct Slice {
    /// One-based position from the low octet of slice_start_code.
    pub slice_vertical_position: SlicePosition,
    /// Additional row bits for pictures taller than 2800 lines.
    pub slice_vertical_position_extension: Option<u8>,
    /// Initial non-zero scale index. A macroblock may replace it.
    pub quantiser_scale_code: NonZeroU8,
    #[wire(skip)]
    pub extension: Option<SliceExtension>,
    /// Reserved extra information in transmission order.
    pub extra_information_slice: Vec<u8>,
    #[wire(skip)]
    macroblocks: Vec<Macroblock>,
}

impl fmt::Debug for Slice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slice")
            .field("row", &self.row())
            .field("quantiser_scale_code", &self.quantiser_scale_code)
            .field("extension", &self.extension)
            .field("extra_bytes", &self.extra_information_slice.len())
            .field("macroblocks", &self.macroblocks.len())
            .finish()
    }
}

impl Slice {
    /// Zero-based macroblock row in the current frame or field picture.
    pub fn row(&self) -> u16 {
        context::row(
            self.slice_vertical_position,
            self.slice_vertical_position_extension,
        )
    }

    pub fn macroblocks(&self) -> &[Macroblock] {
        &self.macroblocks
    }

    fn data(
        b: &mut impl MsbLookahead,
        ctx: NonScalable<'_>,
        position: SlicePosition,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let upper = if ctx.tall {
            Some(b.try_map_bits(f.slice_vertical_position_extension, 3, |v| {
                ctx.check_extension(position, v as u8)
            })?)
        } else {
            None
        };
        let quantiser_scale_code = scale(b, f.quantiser_scale_code)?;
        let extension = if b.has_bits(1) && b.peek_bits(1)? != 0 {
            start::literal(b, f.slice_extension_flag, 1, 1, "slice_extension_flag")?;
            Some(b.scope(f.extension, SliceExtension::read)?)
        } else {
            None
        };
        let extra_information_slice = super::extra_information(
            b,
            f.extra_bit_slice,
            f.extra,
            f.extra_information_slice,
            "slice information bytes",
        )?;
        let intra_only = extension.as_ref().is_some_and(|v| v.intra_slice);
        let mut macroblocks = Vec::new();
        let row = context::row(position, upper);
        loop {
            // A non-empty slice never continues into another row (§6.1.2).
            // Each address is checked before allocating its residual blocks.
            let index = macroblocks.len();
            let mb = b
                .scope_indexed(f.macroblock, index as u32, |b| {
                    Macroblock::read(b, ctx, macroblocks.last(), intra_only)
                })
                .ctx(VideoError::Macroblock, |e| {
                    frame!("mpeg_video.macroblock", row, index).with_reason(e.diagnostic())
                })?;
            macroblocks.push(mb);
            // The delimiter is outside this bounded payload. Look only
            // at available bits, then validate the entire zero suffix.
            let ahead = b.available_bits_up_to(NEXT_START_BITS) as u32;
            if ahead == 0 || b.peek_bits(ahead)? == 0 {
                break;
            }
        }
        start::padding(b, f.zero_bit)?;
        Ok(Self {
            slice_vertical_position: position,
            slice_vertical_position_extension: upper,
            quantiser_scale_code,
            extension,
            extra_information_slice,
            macroblocks,
        })
    }
}

impl WireDecodeWith<NonScalable<'_>> for Slice {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: NonScalable<'_>,
    ) -> VideoResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<NonScalable<'_>> for Slice {
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: NonScalable<'_>) -> VideoResult<Self> {
        let f = Self::F;
        start::prefix(c, f.start_code_prefix)?;
        let position = c.try_map_u8(f.slice_vertical_position, |v| {
            let StartCode::Slice(position) = StartCode::try_from(v)? else {
                return Err(invalid("slice_start_code", v));
            };
            ctx.check_vertical(position)?;
            Ok::<_, VideoError>(position)
        })?;
        let bytes = start::payload_bytes(c)?;
        c.msb_bits(f.data, bytes, |b| Self::data(b, ctx, position))
    }
}
