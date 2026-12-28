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

impl Alpha {
    pub const fn bit_depth(self) -> Option<u8> {
        match self {
            Self::None => None,
            Self::Eight => Some(8),
            Self::Sixteen => Some(16),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.1.1", semantics = "6.1.1")]
#[wire_transient(reserved, doc = "Reserved octet preceding the bitstream version.")]
#[wire_transient(
    chroma_format,
    doc = "Chroma sampling code, with 2 for 4:2:2 and 3 for 4:4:4."
)]
#[wire_transient(
    reserved_chroma,
    doc = "Reserved bits between chroma format and interlace mode."
)]
#[wire_transient(
    interlace_mode,
    doc = "Identifies progressive coding, top field first or bottom field first."
)]
#[wire_transient(
    reserved_interlace,
    doc = "Reserved low bits following the field order."
)]
#[wire_transient(
    reserved_alpha,
    doc = "Reserved upper bits of the alpha channel description."
)]
#[wire_transient(
    alpha_channel_type,
    doc = "Indicates absent, 8-bit or 16-bit alpha data."
)]
#[wire_transient(
    reserved_quantization,
    doc = "Reserved bits preceding the quantization matrix presence flags."
)]
#[wire_transient(
    load_luma_quantization_matrix,
    doc = "Signals that the frame header supplies the luma quantization matrix."
)]
#[wire_transient(
    load_chroma_quantization_matrix,
    doc = "Signals that the frame header supplies the chroma quantization matrix."
)]
#[wire_transient(
    weight,
    doc = "Quantization weight for one transform coefficient position."
)]
#[wire_transient(
    extension,
    semantics = "6.4",
    doc = "Additional header bytes within the signalled frame header size."
)]
#[wire_scope(flags, doc = "Packed chroma sampling and field order information.")]
#[wire_scope(display, doc = "Packed aspect ratio and frame rate codes.")]
#[wire_scope(
    alpha_flags,
    doc = "Octet identifying the presence and precision of the alpha plane."
)]
#[wire_scope(
    matrix_flags,
    doc = "Presence flags for explicit luma and chroma quantization matrices."
)]
#[wire_scope(
    luma_quantization_matrix,
    doc = "Explicit 8 by 8 matrix of weights used for luma inverse quantization."
)]
#[wire_scope(
    chroma_quantization_matrix,
    doc = "Explicit 8 by 8 matrix of weights used for chroma inverse quantization."
)]
#[wire_scope(
    entry,
    doc = "One matrix position in the transmitted sequence of weights."
)]
pub struct FrameHeader {
    /// Length in bytes of the frame header including its size field.
    pub frame_header_size: u16,
    /// Version of the ProRes bitstream syntax governing the available coding modes.
    pub bitstream_version: u8,
    /// Four-byte code identifying the encoder that produced this frame.
    pub encoder_identifier: [u8; 4],
    /// Width of the frame in luma samples.
    pub horizontal_size: u16,
    /// Height of the complete frame in luma samples, including both fields when interlaced.
    pub vertical_size: u16,
    #[wire(skip)]
    pub chroma: Chroma,
    #[wire(skip)]
    pub order: FieldOrder,
    /// Code describing the intended aspect ratio of the picture.
    pub aspect_ratio_information: u8,
    /// Code indicating the nominal frame rate.
    pub frame_rate_code: u8,
    /// Code identifying the chromaticities of the source primaries and white point.
    pub color_primaries: u8,
    /// Code identifying the transfer function used for the colour signals.
    pub transfer_characteristic: u8,
    /// Code identifying the matrix relating the colour components to luma and chroma.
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
