//! Single-block replay. Prediction of quantized coefficients spans a
//! partition, but inverse quantization and IDCT are local to one block.
use bytes::Bytes;
use wire_codec::WireDecodeWith;

use super::{AlphaLayout, AlphaTrace, BlockLayout, Coefficients, MB, Plane, Transform, partition};
use crate::{
    Chroma, Component, Field, FrameHeader, ProResError, ProResFrame, Slice, error::invalid,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorPlane {
    Y,
    Cb,
    Cr,
}

impl ColorPlane {
    pub fn partition(self, slice: &Slice) -> Component {
        match self {
            Self::Y => slice.luma,
            Self::Cb => slice.cb,
            Self::Cr => slice.cr,
        }
    }

    pub(super) fn geometry(self, chroma: Chroma) -> Plane {
        match (self, chroma) {
            (Self::Y, _) => Plane::Luma,
            (_, Chroma::Yuv422) => Plane::Chroma422,
            (_, Chroma::Yuv444) => Plane::Chroma444,
        }
    }

    pub fn layout(
        self,
        chroma: Chroma,
        field: Field,
        slice: &Slice,
    ) -> Result<BlockLayout, ProResError> {
        self.geometry(chroma).layout(field, slice)
    }
}

/// A visible point and the coded slice which owns it. Field coordinates
/// count rows within one picture, independent of its order in the file.
#[derive(Clone, Copy, Debug)]
pub struct SliceAt<'a> {
    pub slice: &'a Slice,
    pub field: Field,
    pub field_point: (u32, u32),
    /// Slice number across all pictures in encoded order.
    pub index: usize,
    header: &'a FrameHeader,
    picture_height: u16,
}

impl ProResFrame {
    /// Locate a luma position in the woven frame without visiting the
    /// entropy data or allocating a per-pixel index.
    pub fn slice_at(&self, x: u32, y: u32) -> Option<SliceAt<'_>> {
        if x >= u32::from(self.header.horizontal_size) || y >= u32::from(self.header.vertical_size)
        {
            return None;
        }
        let mut base = 0;
        for picture in &self.pictures {
            let row = match picture.field {
                Field::Progressive => y,
                Field::Top if y % 2 == 0 => y / 2,
                Field::Bottom if y % 2 == 1 => y / 2,
                _ => {
                    base += picture.slices.len();
                    continue;
                }
            };
            if row >= u32::from(picture.height) {
                return None;
            }
            let pos = ((row / MB as u32) as u16, (x / MB as u32) as u16);
            let index = picture
                .slices
                .partition_point(|s| (s.mb_y, s.mb_x) <= pos)
                .checked_sub(1)?;
            let slice = picture.slices.get(index)?;
            if slice.mb_y != pos.0 || pos.1 - slice.mb_x >= u16::from(slice.width_in_mb) {
                return None;
            }
            return Some(SliceAt {
                slice,
                field: picture.field,
                field_point: (x, row),
                index: base + index,
                header: &self.header,
                picture_height: picture.height,
            });
        }
        None
    }
}

#[derive(Debug)]
pub struct BlockTrace {
    /// Upper left in component samples and picture rows.
    pub origin: (u32, u32),
    /// Index in the partition's coded block order.
    pub index: usize,
    /// Index in a raster-ordered 8x8 block.
    pub selected: usize,
    pub layout: BlockLayout,
    pub quantizer: u16,
    /// None denotes a monochrome slice's implicit neutral chroma.
    pub levels: Option<[i32; 64]>,
    pub unclipped: [i64; 64],
    pub samples: [u16; 64],
}

impl SliceAt<'_> {
    /// Supply exactly this slice's alpha partition. Rows use the coded
    /// stride, including columns beyond the right edge of the picture.
    pub fn alpha(&self, raw: Bytes) -> Result<AlphaTrace, ProResError> {
        let part = self
            .slice
            .alpha
            .ok_or_else(|| invalid("alpha_channel_type", 0u8))?;
        if raw.len() != part.range().len() {
            return Err(invalid("component bytes", raw.len() as u64));
        }
        let layout =
            AlphaLayout::for_slice(self.header.alpha, self.slice, self.picture_height.into())?;
        let x = self.field_point.0 as usize;
        let y = self.field_point.1 as usize;
        let stride = usize::from(self.slice.width_in_mb) * MB;
        let col = x
            .checked_sub(usize::from(self.slice.mb_x) * MB)
            .filter(|&v| v < stride && x < usize::from(self.header.horizontal_size))
            .ok_or_else(|| invalid("alpha_column", self.field_point.0))?;
        let row = y
            .checked_sub(usize::from(self.slice.mb_y) * MB)
            .filter(|&v| v < MB && y < usize::from(self.picture_height))
            .ok_or_else(|| invalid("alpha_row", self.field_point.1))?;
        layout
            .trace(raw, row * stride + col)
            .map_err(|e| partition(part, e))
    }

    /// Supply exactly the bytes at `plane.partition(at.slice).range()`.
    pub fn block(&self, plane: ColorPlane, raw: Bytes) -> Result<BlockTrace, ProResError> {
        let part = plane.partition(self.slice);
        if raw.len() != part.range().len() {
            return Err(invalid("component bytes", raw.len() as u64));
        }
        let geometry = plane.geometry(self.header.chroma);
        let layout = geometry.layout(self.field, self.slice)?;
        let x = self.field_point.0 as usize / geometry.step_x();
        let y = self.field_point.1 as usize;
        let origin = (x / 8 * 8, y / 8 * 8);
        let index = (0..usize::from(layout.blocks))
            .find(|&i| geometry.origin(self.slice, i) == origin)
            .ok_or_else(|| invalid("block position", self.field_point.0))?;
        let depth = self.header.chroma.decoded_depth();
        let q = self.slice.quantization_index;
        let neutral = 1u16 << (depth - 1);
        let mut trace = BlockTrace {
            origin: (origin.0 as u32, origin.1 as u32),
            index,
            selected: y % 8 * 8 + x % 8,
            layout,
            quantizer: Transform::quantizer(q),
            levels: None,
            unclipped: [i64::from(neutral); 64],
            samples: [neutral; 64],
        };
        if raw.is_empty() && plane != ColorPlane::Y {
            return Ok(trace);
        }
        let data = Coefficients::decode_with_exact(raw, layout).map_err(|e| partition(part, e))?;
        let levels = &data.blocks[index];
        let weights = match plane {
            ColorPlane::Y => &self.header.luma_matrix,
            _ => &self.header.chroma_matrix,
        };
        let values =
            Transform::new(depth).project(levels, weights, q, |sum, sample| (sum as i64, sample));
        for (i, &(sum, sample)) in values.as_flattened().iter().enumerate() {
            trace.unclipped[i] = sum;
            trace.samples[i] = sample;
        }
        trace.levels = Some(*levels);
        Ok(trace)
    }
}
