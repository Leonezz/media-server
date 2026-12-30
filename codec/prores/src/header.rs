//! RDD 36 sections 5.1, 6.1 and 6.4. Version variants may extend
//! a header. The declared size always determines the next boundary.
use wire_codec::{
    BitCursor, ByteCursor, InspectLabel, InspectValues, ValueInfo, ValueTable, WireSchema,
};

use crate::{ProResError, error::invalid};

// These closed enums only represent accepted values. Keep reserved raw codes
// available to inspection even when the version or picture checks reject a field.
macro_rules! header_codes {
    ($ty:ident, $name:literal, $clause:tt, {
        $(reserved $low:ident $low_args:tt;)?
        $($code:literal => $variant:ident, $label:literal, $summary:literal;)+
        $(reserved $high:ident $high_args:tt;)?
    }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $ty {
            $(#[doc = $summary] $variant,)+
        }

        impl $ty {
            fn from_code(code: u8) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl InspectValues for $ty {
            const TABLE: &'static ValueTable = {
                wire_codec::value_table! {
                    Codes, $name, media_standards::SMPTE_RDD_36_2015, $clause,
                    [
                        $(($low $low_args, Reserved, "Reserved", "Reserved in RDD 36:2015."),)?
                        $((Exact($code), Assigned, $label, $summary),)+
                        $(($high $high_args, Reserved, "Reserved", "Reserved in RDD 36:2015."),)?
                    ]
                }
                Codes::TABLE
            };
        }

        impl InspectLabel for $ty {
            fn value_info(&self) -> Option<&'static ValueInfo> {
                Self::TABLE.lookup(match self {
                    $(Self::$variant => $code,)+
                })
            }

            fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
                self.value_info().map(|info| info.label.into())
            }
        }
    };
}

const VERSION_1: u8 = 1;

wire_codec::value_table! {
    BitstreamVersion, "prores.bitstream_version", media_standards::SMPTE_RDD_36_2015, "6.4",
    [
        (Exact(0), Assigned, "Version 0", "4:2:2 sampling without an alpha channel."),
        (Exact(VERSION_1 as u64), Assigned, "Version 1", "4:2:2 or 4:4:4 sampling with optional alpha."),
    ]
}

header_codes! {
    Chroma, "prores.chroma_format", "Table 1", {
        reserved Range(0, 1);
        2 => Yuv422, "4:2:2", "Chroma has half the horizontal luma resolution.";
        3 => Yuv444, "4:4:4", "Chroma has full luma resolution. Requires version 1.";
    }
}

header_codes! {
    FieldOrder, "prores.interlace_mode", "Table 2", {
        0 => Progressive, "Progressive", "One progressive picture per frame.";
        1 => TopFirst, "Top field first", "Two field pictures with the top field first.";
        2 => BottomFirst, "Bottom field first", "Two field pictures with the bottom field first.";
        reserved Exact(3);
    }
}

impl FieldOrder {
    pub fn pictures(self) -> usize {
        if self == Self::Progressive { 1 } else { 2 }
    }
}

wire_codec::value_table! {
    AspectRatio, "prores.aspect_ratio_information", media_standards::SMPTE_RDD_36_2015, "Table 3",
    [
        (Exact(0), Unspecified, "Unspecified", "No aspect ratio is specified."),
        (Exact(1), Assigned, "Square pixels", "The sample aspect ratio is 1:1."),
        (Exact(2), Assigned, "4:3", "The image aspect ratio is 4:3."),
        (Exact(3), Assigned, "16:9", "The image aspect ratio is 16:9."),
        (Range(4, 15), Reserved, "Reserved", "Reserved aspect ratio codes."),
    ]
}

wire_codec::value_table! {
    FrameRate, "prores.frame_rate_code", media_standards::SMPTE_RDD_36_2015, "Table 4",
    [
        (Exact(0), Unspecified, "Unspecified", "No frame rate is specified."),
        (Exact(1), Assigned, "24000/1001 fps", "Approximately 23.976 frames per second."),
        (Exact(2), Assigned, "24 fps", "24 frames per second."),
        (Exact(3), Assigned, "25 fps", "25 frames per second."),
        (Exact(4), Assigned, "30000/1001 fps", "Approximately 29.970 frames per second."),
        (Exact(5), Assigned, "30 fps", "30 frames per second."),
        (Exact(6), Assigned, "50 fps", "50 frames per second."),
        (Exact(7), Assigned, "60000/1001 fps", "Approximately 59.940 frames per second."),
        (Exact(8), Assigned, "60 fps", "60 frames per second."),
        (Exact(9), Assigned, "100 fps", "100 frames per second."),
        (Exact(10), Assigned, "120000/1001 fps", "Approximately 119.880 frames per second."),
        (Exact(11), Assigned, "120 fps", "120 frames per second."),
        (Range(12, 15), Reserved, "Reserved", "Reserved frame rate codes."),
    ]
}

// RDD 36:2015 defines its own colour codes. In particular, both 0 and 2
// are unspecified in all three fields, including the matrix coefficients.
wire_codec::value_table! {
    ColorPrimaries, "prores.color_primaries", media_standards::SMPTE_RDD_36_2015, "Table 5",
    [
        (Exact(0), Unspecified, "Unspecified", "No colour primaries are specified."),
        (Exact(1), Assigned, "BT.709", "BT.709 primaries with a D65 white point."),
        (Exact(2), Unspecified, "Unspecified", "No colour primaries are specified."),
        (Range(3, 4), Reserved, "Reserved", "Reserved colour primaries codes."),
        (Exact(5), Assigned, "BT.601 (625)", "625-line BT.601 primaries with a D65 white point."),
        (Exact(6), Assigned, "BT.601 (525)", "525-line BT.601 primaries with a D65 white point."),
        (Range(7, 8), Reserved, "Reserved", "Reserved colour primaries codes."),
        (Exact(9), Assigned, "BT.2020", "BT.2020 primaries with a D65 white point."),
        (Exact(10), Reserved, "Reserved", "Reserved colour primaries code."),
        (Exact(11), Assigned, "DCI-P3", "P3 primaries with the DCI white point."),
        (Exact(12), Assigned, "P3-D65", "P3 primaries with a D65 white point."),
        (Range(13, 255), Reserved, "Reserved", "Reserved colour primaries codes."),
    ]
}

wire_codec::value_table! {
    TransferCharacteristic, "prores.transfer_characteristic", media_standards::SMPTE_RDD_36_2015, "6.1.1",
    [
        (Exact(0), Unspecified, "Unspecified", "No transfer characteristic is specified."),
        (Exact(1), Assigned, "BT.601 / BT.709 / BT.2020", "Opto-electronic transfer function of BT.601, BT.709 or BT.2020."),
        (Exact(2), Unspecified, "Unspecified", "No transfer characteristic is specified."),
        (Range(3, 15), Reserved, "Reserved", "Reserved transfer characteristic codes."),
        (Exact(16), Assigned, "SMPTE ST 2084 (PQ)", "Inverse of the ST 2084 electro-optical transfer function."),
        (Range(17, 255), Reserved, "Reserved", "Reserved transfer characteristic codes in RDD 36:2015."),
    ]
}

wire_codec::value_table! {
    MatrixCoefficients, "prores.matrix_coefficients", media_standards::SMPTE_RDD_36_2015, "Table 6",
    [
        (Exact(0), Unspecified, "Unspecified", "No matrix coefficients are specified."),
        (Exact(1), Assigned, "BT.709", "BT.709 luma and chroma matrix coefficients."),
        (Exact(2), Unspecified, "Unspecified", "No matrix coefficients are specified."),
        (Range(3, 5), Reserved, "Reserved", "Reserved matrix coefficient codes."),
        (Exact(6), Assigned, "BT.601", "BT.601 luma and chroma matrix coefficients."),
        (Range(7, 8), Reserved, "Reserved", "Reserved matrix coefficient codes."),
        (Exact(9), Assigned, "BT.2020", "BT.2020 luma and chroma matrix coefficients."),
        (Range(10, 255), Reserved, "Reserved", "Reserved matrix coefficient codes."),
    ]
}

header_codes! {
    Alpha, "prores.alpha_channel_type", "Table 7", {
        0 => None, "No alpha", "No alpha component is coded.";
        1 => Eight, "8-bit alpha", "Alpha samples have 8 bits of precision. Requires version 1.";
        2 => Sixteen, "16-bit alpha", "Alpha samples have 16 bits of precision. Requires version 1.";
        reserved Range(3, 15);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.1.1", semantics = "6.1.1")]
#[wire_transient(reserved, domain = Reserved, doc = "Reserved octet preceding the bitstream version.")]
#[wire_transient(
    chroma_format,
    values = Chroma,
    doc = "Chroma sampling code. Only version 1 permits 4:4:4."
)]
#[wire_transient(
    reserved_chroma,
    domain = Reserved,
    doc = "Reserved bits between chroma format and interlace mode."
)]
#[wire_transient(
    interlace_mode,
    values = FieldOrder,
    doc = "Identifies progressive coding, top field first or bottom field first."
)]
#[wire_transient(
    reserved_interlace,
    domain = Reserved,
    doc = "Reserved low bits following the field order."
)]
#[wire_transient(
    reserved_alpha,
    domain = Reserved,
    doc = "Reserved upper bits of the alpha channel description."
)]
#[wire_transient(
    alpha_channel_type,
    values = Alpha,
    doc = "Indicates absent, 8-bit or 16-bit alpha data. Only version 1 permits alpha."
)]
#[wire_transient(
    reserved_quantization,
    domain = Reserved,
    doc = "Reserved bits preceding the quantization matrix presence flags."
)]
#[wire_transient(
    load_luma_quantization_matrix,
    domain = Flag,
    doc = "Load the transmitted luma matrix when set. Otherwise each luma weight is 4."
)]
#[wire_transient(
    load_chroma_quantization_matrix,
    domain = Flag,
    doc = "Load the transmitted chroma matrix when set. Otherwise use the luma matrix."
)]
#[wire_transient(
    weight,
    domain = Numeric,
    doc = "Quantization weight from 2 to 63 for one transform coefficient position."
)]
#[wire_transient(
    extension,
    domain = Opaque,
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
    #[wire(domain = Numeric)]
    pub frame_header_size: u16,
    /// Version of the ProRes bitstream syntax governing the available coding modes.
    #[wire(values = BitstreamVersion, semantics = "6.4")]
    pub bitstream_version: u8,
    /// Four-byte encoder vendor or product identifier from Apple's separate registry.
    #[wire(domain = Identifier)]
    pub encoder_identifier: [u8; 4],
    /// Width of the frame in luma samples.
    #[wire(domain = Numeric)]
    pub horizontal_size: u16,
    /// Height of the complete frame in luma samples, including both fields when interlaced.
    #[wire(domain = Numeric)]
    pub vertical_size: u16,
    #[wire(skip)]
    pub chroma: Chroma,
    #[wire(skip)]
    pub order: FieldOrder,
    /// Code describing the intended aspect ratio of the picture.
    #[wire(values = AspectRatio)]
    pub aspect_ratio_information: u8,
    /// Code indicating the nominal frame rate.
    #[wire(values = FrameRate)]
    pub frame_rate_code: u8,
    /// Code identifying the chromaticities of the source primaries and white point.
    #[wire(values = ColorPrimaries)]
    pub color_primaries: u8,
    /// Code identifying the transfer function used for the colour signals.
    #[wire(values = TransferCharacteristic)]
    pub transfer_characteristic: u8,
    /// Code identifying the matrix relating the colour components to luma and chroma.
    #[wire(values = MatrixCoefficients)]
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
            if v > VERSION_1 {
                return Err(ProResError::Version(v));
            }
            Ok(v)
        })?;
        let encoder_identifier = c.array::<4>(f.encoder_identifier)?;
        let horizontal_size =
            c.try_map_u16_be(f.horizontal_size, |n| dimension("horizontal_size", n))?;
        let vertical_size = c.try_map_u16_be(f.vertical_size, |n| dimension("vertical_size", n))?;
        let (chroma, order) = c.msb_fields::<1, _, _, ProResError, _>(f.flags, |b| {
            let code = b.u8_bits(f.chroma_format, 2)?;
            let chroma = Chroma::from_code(code)
                .filter(|&v| v == Chroma::Yuv422 || bitstream_version == VERSION_1)
                .ok_or_else(|| b.field_error(f.chroma_format, invalid("chroma_format", code)))?;
            b.u8_bits(f.reserved_chroma, 2)?;
            let code = b.u8_bits(f.interlace_mode, 2)?;
            let order = FieldOrder::from_code(code)
                .filter(|&v| v == FieldOrder::Progressive || vertical_size >= 2)
                .ok_or_else(|| b.field_error(f.interlace_mode, invalid("interlace_mode", code)))?;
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
            let code = b.u8_bits(f.alpha_channel_type, 4)?;
            Alpha::from_code(code)
                .filter(|&v| v == Alpha::None || bitstream_version == VERSION_1)
                .ok_or_else(|| {
                    b.field_error(f.alpha_channel_type, invalid("alpha_channel_type", code))
                })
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
