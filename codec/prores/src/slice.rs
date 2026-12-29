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
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.3", semantics = "6.3")]
#[wire_transient(
    reserved,
    domain = Reserved,
    semantics = "6.3.1",
    doc = "Reserved low bits of the slice header size octet."
)]
#[wire_transient(
    coded_size_of_y_data,
    domain = Numeric,
    semantics = "6.3.1",
    doc = "Number of bytes occupied by coded luma data."
)]
#[wire_transient(
    coded_size_of_cb_data,
    domain = Numeric,
    semantics = "6.3.1",
    doc = "Number of bytes occupied by coded blue-difference chroma data."
)]
#[wire_transient(
    coded_size_of_cr_data,
    domain = Numeric,
    semantics = "6.3.1",
    doc = "Number of bytes occupied by coded red-difference chroma data, signalled when alpha is present."
)]
#[wire_transient(
    extension,
    domain = Opaque,
    semantics = "6.4",
    doc = "Additional bytes within the signalled slice header length."
)]
#[wire_scope(
    flags,
    semantics = "6.3.1",
    doc = "Packed slice header length and reserved bits."
)]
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
    /// Byte length of the slice header including its size field.
    #[wire(semantics = "6.3.1", domain = Numeric)]
    pub slice_header_size: u8,
    /// Quantization scale for indices 1 to 128. Higher indices through 224 add four per step.
    #[wire(semantics = "6.3.1", table = "Table 15", domain = Numeric)]
    pub quantization_index: u8,
    /// Coded transform coefficients for the luma component.
    #[wire(syntax = "5.3.2", domain = Structure)]
    pub luma: Component,
    /// Coded blue-difference chroma data. Both chroma ranges are empty after luma on a luma-only slice.
    #[wire(syntax = "5.3.2", domain = Structure)]
    pub cb: Component,
    /// Coded red-difference chroma data, sized from the remaining slice extent when alpha is absent.
    #[wire(syntax = "5.3.2", domain = Structure)]
    pub cr: Component,
    /// Run-length coded alpha samples following the colour components.
    #[wire(syntax = "5.3.3", domain = Structure)]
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
