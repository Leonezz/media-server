//! Geometry determines the slice count. The legacy count in the
//! picture header is advisory and can be zero even on a valid picture.
use wire_codec::{BitCursor, ByteCursor, WireSchema};

use crate::{
    Alpha, FieldOrder, FrameHeader, ProResError, Slice,
    error::{bounded, invalid},
    slice::Position,
};

const MAX_SLICES: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Progressive,
    Top,
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.2", semantics = "6.2")]
#[wire_transient(
    reserved,
    domain = Reserved,
    semantics = "6.2.1",
    doc = "Reserved bits following the picture header length."
)]
#[wire_transient(
    reserved_before,
    domain = Reserved,
    semantics = "6.2.1",
    doc = "Reserved bits preceding the desired slice width code."
)]
#[wire_transient(
    reserved_after,
    domain = Reserved,
    semantics = "6.2.1",
    doc = "Reserved bits following the desired slice width code."
)]
#[wire_transient(
    extension,
    domain = Opaque,
    semantics = "6.4",
    doc = "Additional bytes covered by the signalled picture header size."
)]
#[wire_transient(
    coded_size_of_slice,
    domain = Numeric,
    syntax = "5.2.2",
    semantics = "6.2.2",
    doc = "Length in bytes of the corresponding slice, including its header."
)]
#[wire_scope(
    flags,
    semantics = "6.2.1",
    doc = "Packed picture header size and reserved bits."
)]
#[wire_scope(
    layout,
    semantics = "6.2.1",
    doc = "Octet containing the code for the desired slice width."
)]
#[wire_scope(
    slice_table,
    syntax = "5.2.2",
    semantics = "6.2.2",
    doc = "Ordered table of byte lengths for the slices in the picture."
)]
#[wire_scope(
    entry,
    syntax = "5.2.2",
    semantics = "6.2.2",
    doc = "One slice length in picture coding order."
)]
#[wire_scope(
    slice,
    syntax = "5.3",
    doc = "A coded group of horizontally adjacent macroblocks within one row."
)]
pub struct Picture {
    #[wire(skip)]
    pub field: Field,
    #[wire(skip)]
    pub height: u16,
    /// Byte length of the picture header, including the size field.
    #[wire(semantics = "6.2.1", domain = Numeric)]
    pub picture_header_size: u8,
    /// Total picture length in bytes, including its header, slice table and slices.
    #[wire(semantics = "6.2.1", domain = Numeric)]
    pub picture_size: u32,
    /// Legacy slice count, set to zero when the count exceeds 65535 and ignored by decoders.
    #[wire(semantics = "6.2.1", domain = Numeric)]
    pub deprecated_number_of_slices: u16,
    /// Base-two logarithm of the desired slice width in macroblocks.
    #[wire(semantics = "6.2.1", domain = Numeric)]
    pub log2_desired_slice_size_in_mb: u8,
    #[wire(skip)]
    pub slices: Vec<Slice>,
}

impl Picture {
    pub(super) fn read(
        c: &mut impl ByteCursor,
        header: &FrameHeader,
        index: usize,
        start: usize,
        limit: usize,
    ) -> Result<Self, ProResError> {
        let f = Self::F;
        let (field, height) = match (header.order, index) {
            (FieldOrder::Progressive, _) => (Field::Progressive, header.vertical_size),
            (FieldOrder::TopFirst, 0) | (FieldOrder::BottomFirst, 1) => {
                (Field::Top, header.vertical_size.div_ceil(2))
            }
            _ => (Field::Bottom, header.vertical_size / 2),
        };
        let picture_header_size = c.msb_fields::<1, _, _, ProResError, _>(f.flags, |b| {
            let n = b.try_map_bits(f.picture_header_size, 5, |n| {
                if n < 8 {
                    return Err(invalid("picture_header_size", n));
                }
                Ok(n as u8)
            })?;
            b.u8_bits(f.reserved, 3)?;
            Ok(n)
        })?;
        let header_len = usize::from(picture_header_size);
        let picture_size = c.try_map_u32_be(f.picture_size, |n| {
            if !(header_len..=limit).contains(&(n as usize)) {
                return Err(invalid("picture_size", n));
            }
            Ok(n)
        })?;
        let deprecated_number_of_slices = c.u16_be(f.deprecated_number_of_slices)?;
        let width_in_mb = header.horizontal_size.div_ceil(16);
        let rows = height.div_ceil(16);
        let has_alpha = header.alpha != Alpha::None;
        let min_slice = Slice::min_size(has_alpha);
        let log2_desired_slice_size_in_mb =
            c.msb_fields::<1, _, _, ProResError, _>(f.layout, |b| {
                b.u8_bits(f.reserved_before, 2)?;
                let log = b.try_map_bits(f.log2_desired_slice_size_in_mb, 2, |v| {
                    let per_row = slices_per_row(width_in_mb, 1 << v);
                    let count = per_row * usize::from(rows);
                    bounded("slices per picture", count, MAX_SLICES)?;
                    if count * (2 + min_slice) > picture_size as usize - header_len {
                        return Err(invalid("slice_table_size", count as u64));
                    }
                    Ok(v as u8)
                })?;
                b.u8_bits(f.reserved_after, 4)?;
                Ok(log)
            })?;
        if header_len > 8 {
            c.bytes(f.extension, header_len - 8)?;
        }
        let desired = 1 << log2_desired_slice_size_in_mb;
        let count = slices_per_row(width_in_mb, desired) * usize::from(rows);
        let first_slice = header_len + count * 2;
        let sizes = c.scope(f.slice_table, |c| {
            let mut left = picture_size as usize - first_slice;
            let mut sizes = Vec::with_capacity(count.min(c.remaining() / 2));
            for i in 0..count {
                let pending = count - (i + 1);
                let size = c.scope_indexed(f.entry, i as u32, |c| {
                    c.try_map_u16_be(f.coded_size_of_slice, |n| {
                        let bytes = usize::from(n);
                        if bytes < min_slice
                            || bytes + pending * min_slice > left
                            || (pending == 0 && bytes != left)
                        {
                            return Err(invalid("coded_size_of_slice", n));
                        }
                        Ok(n)
                    })
                })?;
                left -= usize::from(size);
                sizes.push(size);
            }
            Ok::<_, ProResError>(sizes)
        })?;
        let mut offset = start + first_slice;
        let mut slices = Vec::with_capacity(count.min(c.remaining() / min_slice));
        for mb_y in 0..rows {
            let mut mb_x = 0;
            let mut width = desired;
            while mb_x < width_in_mb {
                while width > width_in_mb - mb_x {
                    width /= 2;
                }
                let i = slices.len();
                let len = sizes[i];
                let pos = Position {
                    mb_x,
                    mb_y,
                    width_in_mb: width as u8,
                    offset: offset as u32,
                };
                let slice =
                    c.scope_indexed(f.slice, i as u32, |c| Slice::read(c, pos, len, has_alpha))?;
                slices.push(slice);
                offset += usize::from(len);
                mb_x += width;
            }
        }
        Ok(Self {
            field,
            height,
            picture_header_size,
            picture_size,
            deprecated_number_of_slices,
            log2_desired_slice_size_in_mb,
            slices,
        })
    }
}

/// Each set bit in the tail contributes one successively smaller slice.
fn slices_per_row(width: u16, desired: u16) -> usize {
    usize::from(width / desired) + (width % desired).count_ones() as usize
}
