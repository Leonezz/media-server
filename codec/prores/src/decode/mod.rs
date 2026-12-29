//! Bounded in-process ProRes reconstruction. No state is shared between
//! frames. The caller owns the output and may interrupt at slice boundaries.
mod alpha;
mod coefficients;
mod probe;
mod transform;

use bytes::Bytes;
use wire_codec::{BitCursor, ByteReader, FieldSpec, ScopeSpec, WireCodecError, WireDecodeWith};

use crate::{
    Alpha, Chroma, Component, Field, Framing, ProResError, ProResFrame, Slice,
    error::{bounded, invalid},
};
use transform::Transform;

pub use alpha::{
    AlphaDifference, AlphaLayout, AlphaRun, AlphaSamples, AlphaTrace, LongRun, ModuloDifference,
    ShortDifference, ShortRun,
};
pub use coefficients::{BlockLayout, Coefficients};
pub use probe::{BlockTrace, ColorPlane, SliceAt};

const MB: usize = 16;
const MAX_PIXELS: usize = 8192 * 4320;

#[derive(Debug)]
pub struct DecodedFrame {
    /// Includes color description and field order. Fields are woven into
    /// frame coordinates without spatial or temporal interpolation.
    pub frame: ProResFrame,
    /// Color planes are tightly packed, 10-bit for 4:2:2 and 12-bit for 4:4:4.
    pub bit_depth: u8,
    pub y: Vec<u16>,
    pub cb: Vec<u16>,
    pub cr: Vec<u16>,
    /// Original lossless values at the depth specified by the frame header.
    pub alpha: Option<Vec<u16>>,
}

/// Decode one complete compressed frame. An error or cancellation never
/// returns a partially reconstructed picture.
pub fn decode(
    raw: Bytes,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedFrame, ProResError> {
    decode_with_framing(raw, Framing::Frame, cancelled)
}

/// Decode one record in the framing declared by the caller. All error
/// offsets and component ranges refer to the supplied bytes.
pub fn decode_with_framing(
    raw: Bytes,
    framing: Framing,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedFrame, ProResError> {
    if cancelled() {
        return Err(ProResError::Cancelled);
    }
    let mut reader = ByteReader::from_bytes(raw.clone());
    let frame = ProResFrame::read_with(&mut reader, framing, |h| {
        let pixels = usize::from(h.horizontal_size) * usize::from(h.vertical_size);
        bounded("decoded pixels", pixels, MAX_PIXELS)
    })?;
    if reader.remaining() != 0 {
        return Err(WireCodecError::TrailingBytes(reader.remaining()).into());
    }
    let h = &frame.header;
    let width = usize::from(h.horizontal_size);
    let height = usize::from(h.vertical_size);
    let pixels = width * height;
    let bit_depth = h.chroma.decoded_depth();
    let chroma = ColorPlane::Cb.geometry(h.chroma);
    let chroma_width = width.div_ceil(chroma.step_x());
    if cancelled() {
        return Err(ProResError::Cancelled);
    }
    let transform = Transform::new(bit_depth);
    let mut y = vec![0; pixels];
    let neutral = 1u16 << (bit_depth - 1);
    let mut cb = vec![neutral; chroma_width * height];
    let mut cr = vec![neutral; chroma_width * height];
    let mut alpha = (h.alpha != Alpha::None).then(|| vec![0; pixels]);
    for picture in &frame.pictures {
        for slice in &picture.slices {
            if cancelled() {
                return Err(ProResError::Cancelled);
            }
            let region = Region {
                slice,
                field: picture.field,
                raw: &raw,
                transform: &transform,
                height: usize::from(picture.height),
            };
            region.color(slice.luma, &mut y, width, &h.luma_matrix, Plane::Luma)?;
            if !slice.cb.range().is_empty() {
                region.color(slice.cb, &mut cb, chroma_width, &h.chroma_matrix, chroma)?;
                region.color(slice.cr, &mut cr, chroma_width, &h.chroma_matrix, chroma)?;
            }
            if let (Some(part), Some(dest)) = (slice.alpha, &mut alpha) {
                region.alpha(part, dest, width, h.alpha)?;
            }
        }
    }
    Ok(DecodedFrame {
        frame,
        bit_depth,
        y,
        cb,
        cr,
        alpha,
    })
}

#[derive(Clone, Copy)]
enum Plane {
    Luma,
    Chroma422,
    Chroma444,
}

impl Chroma {
    /// Native output precision for the color planes in this representation.
    pub const fn decoded_depth(self) -> u8 {
        match self {
            Self::Yuv422 => 10,
            Self::Yuv444 => 12,
        }
    }
}

impl Plane {
    fn step_x(self) -> usize {
        if matches!(self, Self::Chroma422) {
            2
        } else {
            1
        }
    }

    fn layout(self, field: Field, slice: &Slice) -> Result<BlockLayout, ProResError> {
        if !matches!(slice.width_in_mb, 1 | 2 | 4 | 8) {
            return Err(invalid("slice width", slice.width_in_mb));
        }
        Ok(BlockLayout {
            field,
            blocks: slice.width_in_mb * self.blocks() as u8,
        })
    }

    fn origin(self, slice: &Slice, i: usize) -> (usize, usize) {
        let (bx, by) = self.position(i);
        (
            usize::from(slice.mb_x) * MB / self.step_x() + bx * 8,
            usize::from(slice.mb_y) * MB + by * 8,
        )
    }

    fn blocks(self) -> usize {
        match self {
            Self::Chroma422 => 2,
            _ => 4,
        }
    }
    /// In 4:4:4 the two chroma blocks in a column precede the next
    /// column. Luma is always in row-major order (figures 6–8).
    fn position(self, i: usize) -> (usize, usize) {
        match self {
            Self::Luma => ((i / 4) * 2 + i % 2, (i / 2) % 2),
            Self::Chroma422 => (i / 2, i % 2),
            Self::Chroma444 => ((i / 4) * 2 + (i / 2) % 2, i % 2),
        }
    }
}

struct Region<'a> {
    slice: &'a Slice,
    field: Field,
    height: usize,
    raw: &'a Bytes,
    transform: &'a Transform,
}

impl Region<'_> {
    fn line(&self, row: usize) -> usize {
        match self.field {
            Field::Progressive => row,
            Field::Top => 2 * row,
            Field::Bottom => 2 * row + 1,
        }
    }

    fn color(
        &self,
        part: Component,
        dst: &mut [u16],
        width: usize,
        weights: &[u8; 64],
        plane: Plane,
    ) -> Result<(), ProResError> {
        let layout = plane.layout(self.field, self.slice)?;
        let data = Coefficients::decode_with_exact(self.raw.slice(part.range()), layout)
            .map_err(|e| partition(part, e))?;
        for (i, block) in data.blocks.iter().enumerate() {
            let (x, y) = plane.origin(self.slice, i);
            if x >= width || y >= self.height {
                continue;
            }
            let values = self
                .transform
                .block(block, weights, self.slice.quantization_index);
            let count = 8.min(width - x);
            for (j, row) in values.iter().take(self.height - y).enumerate() {
                let start = self.line(y + j) * width + x;
                dst[start..start + count].copy_from_slice(&row[..count]);
            }
        }
        Ok(())
    }

    fn alpha(
        &self,
        part: Component,
        dst: &mut [u16],
        width: usize,
        depth: Alpha,
    ) -> Result<(), ProResError> {
        let left = usize::from(self.slice.mb_x) * MB;
        let top = usize::from(self.slice.mb_y) * MB;
        let stride = usize::from(self.slice.width_in_mb) * MB;
        let data = AlphaSamples::decode_with_exact(
            self.raw.slice(part.range()),
            AlphaLayout::for_slice(depth, self.slice, self.height)?,
        )
        .map_err(|e| partition(part, e))?;
        let count = stride.min(width - left);
        for (j, row) in data.samples.chunks_exact(stride).enumerate() {
            let start = self.line(top + j) * width + left;
            dst[start..start + count].copy_from_slice(&row[..count]);
        }
        Ok(())
    }
}

fn partition(part: Component, source: ProResError) -> ProResError {
    ProResError::Partition {
        offset: part.range().start,
        source: Box::new(source),
    }
}

fn align(b: &mut impl BitCursor, scope: ScopeSpec, zero: FieldSpec) -> Result<(), ProResError> {
    let mut i = 0;
    while !b.is_byte_aligned() {
        b.scope_indexed(scope, i, |b| {
            if b.bit(zero)? {
                return Err(b.field_error(zero, invalid("zero_bit", 1u8)));
            }
            Ok::<_, ProResError>(())
        })?;
        i += 1;
    }
    Ok(())
}
