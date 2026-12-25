use crate::{ProResError, error::invalid};
use std::ops::Range;
use wire_codec::{BitCursor, ByteCursor, WireSchema};

/// A component partition in the original compressed frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Component {
    offset: u32,
    len: u16,
}

impl Component {
    pub fn range(self) -> Range<usize> {
        let start = self.offset as usize;
        start..start + usize::from(self.len)
    }
}

pub(super) struct Position {
    pub mb_x: u16,
    pub mb_y: u16,
    pub width_in_mb: u8,
    pub offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire_transient(reserved)]
#[wire_transient(coded_size_of_y_data)]
#[wire_transient(coded_size_of_cb_data)]
#[wire_transient(coded_size_of_cr_data)]
#[wire_transient(extension)]
#[wire_scope(flags)]
pub struct Slice {
    #[wire(skip)]
    pub mb_x: u16,
    #[wire(skip)]
    pub mb_y: u16,
    #[wire(skip)]
    pub width_in_mb: u8,
    #[wire(skip)]
    pub offset: u32,
    #[wire(skip)]
    pub size: u16,
    pub slice_header_size: u8,
    pub quantization_index: u8,
    pub luma: Component,
    /// A luma-only slice codes both chroma lengths as zero. The two
    /// empty ranges still identify the precise end of the luma payload.
    pub cb: Component,
    pub cr: Component,
    pub alpha: Option<Component>,
}

impl Slice {
    pub(super) fn min_size(alpha: bool) -> usize {
        if alpha { 8 + 4 } else { 6 + 1 }
    }

    pub fn range(&self) -> Range<usize> {
        let start = self.offset as usize;
        start..start + usize::from(self.size)
    }

    pub(super) fn read(
        c: &mut impl ByteCursor,
        pos: Position,
        size: u16,
        alpha: bool,
    ) -> Result<Self, ProResError> {
        let f = Self::F;
        let fields = if alpha { 8 } else { 6 };
        let tail = if alpha { 4 } else { 1 };
        let slice_header_size = c.msb_fields::<1, _, _, ProResError, _>(f.flags, |b| {
            let len = b.try_map_bits(f.slice_header_size, 5, |v| {
                if (v as u8) < fields || v + tail > u64::from(size) {
                    return Err(invalid("slice_header_size", v));
                }
                Ok(v as u8)
            })?;
            b.u8_bits(f.reserved, 3)?;
            Ok(len)
        })?;
        let quantization_index = c.try_map_u8(f.quantization_index, |v| {
            if !(1..=224).contains(&v) {
                return Err(invalid("quantization_index", v));
            }
            Ok(v)
        })?;
        let mut left = size - u16::from(slice_header_size);
        let y = c.try_map_u16_be(f.coded_size_of_y_data, |n| {
            // The FFmpeg grayscale variant omits both chroma partitions
            // together. A lone Cb or Cr is never a partial success.
            if !alpha && n == left {
                return Ok(n);
            }
            part("coded_size_of_y_data", n, left, 2 + u16::from(alpha))
        })?;
        left -= y;
        let u = c.try_map_u16_be(f.coded_size_of_cb_data, |n| {
            if left == 0 && n == 0 {
                return Ok(0);
            }
            part("coded_size_of_cb_data", n, left, 1 + u16::from(alpha))
        })?;
        left -= u;
        let v = if alpha {
            c.try_map_u16_be(f.coded_size_of_cr_data, |n| {
                part("coded_size_of_cr_data", n, left, 1)
            })?
        } else {
            left
        };
        left -= v;
        if slice_header_size > fields {
            c.bytes(f.extension, usize::from(slice_header_size - fields))?;
        }
        let mut offset = pos.offset + u32::from(slice_header_size);
        let mut component = |field, len: u16| {
            c.bytes(field, len.into())?;
            let span = Component { offset, len };
            offset += u32::from(len);
            Ok::<_, ProResError>(span)
        };
        let luma = component(f.luma, y)?;
        let cb = component(f.cb, u)?;
        let cr = component(f.cr, v)?;
        let alpha = if alpha {
            Some(component(f.alpha, left)?)
        } else {
            None
        };
        Ok(Self {
            mb_x: pos.mb_x,
            mb_y: pos.mb_y,
            width_in_mb: pos.width_in_mb,
            offset: pos.offset,
            size,
            slice_header_size,
            quantization_index,
            luma,
            cb,
            cr,
            alpha,
        })
    }
}

fn part(name: &'static str, n: u16, available: u16, reserve: u16) -> Result<u16, ProResError> {
    if n == 0 || n > available.saturating_sub(reserve) {
        return Err(invalid(name, n));
    }
    Ok(n)
}
