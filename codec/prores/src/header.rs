//! RDD 36 sections 5.1, 6.1 and 6.4. Version variants may extend
//! a header. The declared size always determines the next boundary.
use wire_codec::{BitCursor, ByteCursor, WireSchema};

use crate::{ProResError, error::invalid};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chroma {
    Yuv422,
    Yuv444,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldOrder {
    Progressive,
    TopFirst,
    BottomFirst,
}

impl FieldOrder {
    pub fn pictures(self) -> usize {
        if self == Self::Progressive { 1 } else { 2 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alpha {
    None,
    Eight,
    Sixteen,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire_transient(reserved)]
#[wire_transient(chroma_format)]
#[wire_transient(reserved_chroma)]
#[wire_transient(interlace_mode)]
#[wire_transient(reserved_interlace)]
#[wire_transient(reserved_alpha)]
#[wire_transient(alpha_channel_type)]
#[wire_transient(reserved_quantization)]
#[wire_transient(load_luma_quantization_matrix)]
#[wire_transient(load_chroma_quantization_matrix)]
#[wire_transient(weight)]
#[wire_transient(extension)]
#[wire_scope(flags)]
#[wire_scope(display)]
#[wire_scope(alpha_flags)]
#[wire_scope(matrix_flags)]
#[wire_scope(luma_quantization_matrix)]
#[wire_scope(chroma_quantization_matrix)]
#[wire_scope(entry)]
pub struct FrameHeader {
    pub frame_header_size: u16,
    pub bitstream_version: u8,
    pub encoder_identifier: [u8; 4],
    pub horizontal_size: u16,
    pub vertical_size: u16,
    #[wire(skip)]
    pub chroma: Chroma,
    #[wire(skip)]
    pub order: FieldOrder,
    pub aspect_ratio_information: u8,
    pub frame_rate_code: u8,
    pub color_primaries: u8,
    pub transfer_characteristic: u8,
    pub matrix_coefficients: u8,
    #[wire(skip)]
    pub alpha: Alpha,
    /// Effective weights in raster order, including default and inherited values.
    #[wire(skip)]
    pub luma_matrix: [u8; 64],
    #[wire(skip)]
    pub chroma_matrix: [u8; 64],
}

impl FrameHeader {
    pub(super) fn read(c: &mut impl ByteCursor, available: usize) -> Result<Self, ProResError> {
        let f = Self::F;
        let frame_header_size = c.try_map_u16_be(f.frame_header_size, |n| {
            if !(20..=available).contains(&usize::from(n)) {
                return Err(invalid("frame_header_size", n));
            }
            Ok(n)
        })?;
        c.u8(f.reserved)?;
        let bitstream_version = c.try_map_u8(f.bitstream_version, |v| {
            if v > 1 {
                return Err(ProResError::Version(v));
            }
            Ok(v)
        })?;
        let encoder_identifier = c.array::<4>(f.encoder_identifier)?;
        let horizontal_size =
            c.try_map_u16_be(f.horizontal_size, |n| dimension("horizontal_size", n))?;
        let vertical_size = c.try_map_u16_be(f.vertical_size, |n| dimension("vertical_size", n))?;
        let (chroma, order) = c.msb_fields::<1, _, _, ProResError, _>(f.flags, |b| {
            let chroma = match b.u8_bits(f.chroma_format, 2)? {
                2 => Chroma::Yuv422,
                3 if bitstream_version == 1 => Chroma::Yuv444,
                v => return Err(b.field_error(f.chroma_format, invalid("chroma_format", v))),
            };
            b.u8_bits(f.reserved_chroma, 2)?;
            let order = match b.u8_bits(f.interlace_mode, 2)? {
                0 => FieldOrder::Progressive,
                1 if vertical_size >= 2 => FieldOrder::TopFirst,
                2 if vertical_size >= 2 => FieldOrder::BottomFirst,
                v => return Err(b.field_error(f.interlace_mode, invalid("interlace_mode", v))),
            };
            b.u8_bits(f.reserved_interlace, 2)?;
            Ok((chroma, order))
        })?;
        let (aspect_ratio_information, frame_rate_code) =
            c.msb_fields::<1, _, _, ProResError, _>(f.display, |b| {
                Ok((
                    b.u8_bits(f.aspect_ratio_information, 4)?,
                    b.u8_bits(f.frame_rate_code, 4)?,
                ))
            })?;
        let color_primaries = c.u8(f.color_primaries)?;
        let transfer_characteristic = c.u8(f.transfer_characteristic)?;
        let matrix_coefficients = c.u8(f.matrix_coefficients)?;
        let alpha = c.msb_fields::<1, _, _, ProResError, _>(f.alpha_flags, |b| {
            b.u8_bits(f.reserved_alpha, 4)?;
            match b.u8_bits(f.alpha_channel_type, 4)? {
                0 => Ok(Alpha::None),
                1 if bitstream_version == 1 => Ok(Alpha::Eight),
                2 if bitstream_version == 1 => Ok(Alpha::Sixteen),
                v => Err(b.field_error(f.alpha_channel_type, invalid("alpha_channel_type", v))),
            }
        })?;
        let (luma, chroma_weights) =
            c.msb_fields::<2, _, _, ProResError, _>(f.matrix_flags, |b| {
                b.u16_bits(f.reserved_quantization, 14)?;
                let luma = b.bit(f.load_luma_quantization_matrix)?;
                if luma && frame_header_size < 84 {
                    return Err(b.field_error(
                        f.load_luma_quantization_matrix,
                        invalid("frame_header_size", frame_header_size),
                    ));
                }
                let chroma = b.bit(f.load_chroma_quantization_matrix)?;
                if chroma && frame_header_size < 84 + 64 * u16::from(luma) {
                    return Err(b.field_error(
                        f.load_chroma_quantization_matrix,
                        invalid("frame_header_size", frame_header_size),
                    ));
                }
                Ok((luma, chroma))
            })?;
        let luma_matrix = if luma {
            c.scope(f.luma_quantization_matrix, Self::weights)?
        } else {
            [4; 64]
        };
        let chroma_matrix = if chroma_weights {
            c.scope(f.chroma_quantization_matrix, Self::weights)?
        } else {
            luma_matrix
        };
        let used = 20 + 64 * (usize::from(luma) + usize::from(chroma_weights));
        if usize::from(frame_header_size) > used {
            c.bytes(f.extension, usize::from(frame_header_size) - used)?;
        }
        Ok(Self {
            frame_header_size,
            bitstream_version,
            encoder_identifier,
            horizontal_size,
            vertical_size,
            chroma,
            order,
            aspect_ratio_information,
            frame_rate_code,
            color_primaries,
            transfer_characteristic,
            matrix_coefficients,
            alpha,
            luma_matrix,
            chroma_matrix,
        })
    }

    fn weights(c: &mut impl ByteCursor) -> Result<[u8; 64], ProResError> {
        let mut data = [0; 64];
        for (i, slot) in data.iter_mut().enumerate() {
            *slot = c.scope_indexed(Self::F.entry, i as u32, |c| {
                c.try_map_u8(Self::F.weight, |v| {
                    if (2..=63).contains(&v) {
                        Ok(v)
                    } else {
                        Err(invalid("quantization_weight", v))
                    }
                })
            })?;
        }
        Ok(data)
    }
}

fn dimension(name: &'static str, n: u16) -> Result<u16, ProResError> {
    if n == 0 {
        return Err(invalid(name, n));
    }
    Ok(n)
}
