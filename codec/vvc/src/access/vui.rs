//! H.274 V4 §§7.2–7.3 in the byte-delimited H.266 VUI payload.
use codec_h26x::{
    ColourDescription, VideoSignal, VvcSourceScanType,
    vui::{AspectRatioIdc, H274ChromaSampleLocType},
};
use wire_codec::{
    BitCursor, RbspByteCursor, WireCodecError, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficientsV4, CicpTransferCharacteristics},
};

use crate::{VvcChromaFormat, VvcCodecError, VvcCodecResult, params::bounded_ue, profile::zero};

// H.274 §7.3 also permits code 6 (unspecified) for 4:2:0 chroma siting.
const MAX_CHROMA_LOCATION: u8 = 6;

/// H.274 §8.14.2. Eligibility of content colour volume (CCV) for this
/// picture, independently of whether a local CCV declaration was sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VvcColourVolumeStatus {
    /// The known colour description allows a CCV interpretation.
    Applicable,
    /// A mandatory ignore condition is known, even for a cancellation.
    Ignored,
    /// Missing external context, an unassigned matrix or an ATC that
    /// is known only for part of the picture prevents a positive claim.
    #[default]
    Unknown,
}

impl VvcColourVolumeStatus {
    pub(super) fn from_vui(vui: Option<&VvcVuiParameters>) -> Self {
        use CicpTransferCharacteristics as Transfer;
        let Some(vui) = vui else {
            // H.266 D.11 allows the absent *structure* to be supplied
            // externally. Missing fields inside a VUI instead infer 2.
            return Self::Unknown;
        };
        let (Some(primaries), Some(transfer), Some(matrix)) = (
            vui.vui_colour_primaries,
            vui.vui_transfer_characteristics,
            vui.vui_matrix_coeffs,
        ) else {
            return Self::Ignored;
        };
        // The separate restriction on the nominal transfer applies even
        // when the preferred transfer is usable. H.274 §7.3 equates
        // reserved primaries and transfer codes with 2, but does not
        // specify that interpretation for reserved matrix codes.
        if matches!(
            primaries,
            CicpColorPrimaries::Unspecified | CicpColorPrimaries::FutureReserved(_)
        ) || matrix == CicpMatrixCoefficientsV4::Unspecified
            || matches!(
                transfer,
                Transfer::Unspecified
                    | Transfer::FutureReserved(_)
                    | Transfer::Gamma22
                    | Transfer::Gamma28
            )
        {
            Self::Ignored
        } else if matches!(matrix, CicpMatrixCoefficientsV4::FutureReserved(_)) {
            Self::Unknown
        } else {
            Self::Applicable
        }
    }

    pub(super) fn with_transfer(
        self,
        preferred: Option<codec_h26x::VvcAlternativeTransfer>,
        partial: bool,
    ) -> Self {
        use CicpTransferCharacteristics as Transfer;
        if self == Self::Ignored
            || preferred.is_some_and(|p| {
                matches!(
                    p.preferred_transfer_characteristics,
                    Transfer::Unspecified | Transfer::FutureReserved(_)
                )
            })
        {
            Self::Ignored
        } else if partial {
            Self::Unknown
        } else {
            self
        }
    }
}

/// Scan type constraints signalled by the active SPS. D.11 permits
/// external VUI when the whole structure is absent.
#[derive(Clone, Copy)]
pub(super) enum SourceScan {
    Mixed,
    Known(VvcSourceScanType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vui_parameters", spec = media_standards::H274_V4, syntax = "7.2", semantics = "7.3")]
#[wire_transient(
    vui_aspect_ratio_info_present_flag,
    domain = Flag,
    doc = "Sample aspect ratio information follows."
)]
#[wire_transient(vui_overscan_info_present_flag, domain = Flag, doc = "Overscan suitability follows.")]
#[wire_transient(
    vui_colour_description_present_flag,
    domain = Flag,
    doc = "Colour codes and sample range follow."
)]
#[wire_transient(
    vui_chroma_loc_info_present_flag,
    domain = Flag,
    doc = "Frame or field chroma locations follow."
)]
#[wire_opaque(vui_reserved_payload_extension_data, doc = "Reserved bits preceding payload alignment.", spec = media_standards::H266_V4, syntax = "7.3.2.21", semantics = "7.4.3.21")]
#[wire_transient(vui_payload_bit_equal_to_one, domain = Fixed, doc = "Stop bit for a nonempty VUI suffix.", spec = media_standards::H266_V4, syntax = "7.3.2.21", semantics = "7.4.3.21")]
#[wire_transient(vui_payload_bit_equal_to_zero, domain = Reserved, doc = "VUI byte alignment padding.", spec = media_standards::H266_V4, syntax = "7.3.2.21", semantics = "7.4.3.21")]
pub struct VvcVuiParameters {
    /// Progressive source scan indication.
    #[wire(domain = Flag)]
    pub vui_progressive_source_flag: bool,
    /// Interlaced source scan indication.
    #[wire(domain = Flag)]
    pub vui_interlaced_source_flag: bool,
    /// Frame packing arrangement SEI is excluded.
    #[wire(domain = Flag)]
    pub vui_non_packed_constraint_flag: bool,
    /// Projection SEI messages are excluded.
    #[wire(domain = Flag)]
    pub vui_non_projected_constraint_flag: bool,
    /// The signalled sample aspect ratio applies throughout the CLVS.
    #[wire(domain = Flag)]
    pub vui_aspect_ratio_constant_flag: Option<bool>,
    /// H.273 sample aspect ratio code, including extended and reserved values.
    #[wire(values = AspectRatioIdc)]
    pub vui_aspect_ratio_idc: Option<AspectRatioIdc>,
    /// Horizontal size of a sample in an explicitly coded aspect ratio.
    #[wire(domain = Numeric)]
    pub vui_sar_width: Option<u16>,
    /// Vertical size of a sample in an explicitly coded aspect ratio.
    #[wire(domain = Numeric)]
    pub vui_sar_height: Option<u16>,
    /// Cropped output is suitable for an overscanning display.
    #[wire(domain = Flag)]
    pub vui_overscan_appropriate_flag: Option<bool>,
    /// Source colour primaries as specified by H.273.
    #[wire(values = wire_codec::cicp::CicpColorPrimariesV4)]
    pub vui_colour_primaries: Option<CicpColorPrimaries>,
    /// Source transfer characteristics as specified by H.273.
    #[wire(values = wire_codec::cicp::CicpTransferCharacteristicsV4)]
    pub vui_transfer_characteristics: Option<CicpTransferCharacteristics>,
    /// Matrix coefficients as specified by H.273.
    #[wire(values = wire_codec::cicp::CicpMatrixCoefficientsV4)]
    pub vui_matrix_coeffs: Option<CicpMatrixCoefficientsV4>,
    /// Full range when true, limited range when false.
    #[wire(domain = Flag)]
    pub vui_full_range_flag: Option<bool>,
    /// Chroma location shared by both fields of progressive frames.
    #[wire(values = H274ChromaSampleLocType, note = "Ignored unless the chroma format is 4:2:0.")]
    pub vui_chroma_sample_loc_type_frame: Option<u8>,
    /// Chroma location for top fields.
    #[wire(values = H274ChromaSampleLocType, note = "Ignored unless the chroma format is 4:2:0.")]
    pub vui_chroma_sample_loc_type_top_field: Option<u8>,
    /// Chroma location for bottom fields.
    #[wire(values = H274ChromaSampleLocType, note = "Ignored unless the chroma format is 4:2:0.")]
    pub vui_chroma_sample_loc_type_bottom_field: Option<u8>,
    /// Logical length of the ignored H.266 reserved extension before alignment.
    #[wire(skip)]
    pub reserved_extension_bits: u32,
}

impl VvcVuiParameters {
    /// H.274 §7.3. Baseline luma sample shape before any applicable SARI.
    pub fn sample_size(&self) -> Option<(u16, u16)> {
        self.vui_aspect_ratio_idc?
            .sample_size(self.vui_sar_width.zip(self.vui_sar_height))
    }

    pub(super) fn source_scan(&self) -> SourceScan {
        match (
            self.vui_progressive_source_flag,
            self.vui_interlaced_source_flag,
        ) {
            (true, true) => SourceScan::Mixed,
            (true, false) => SourceScan::Known(VvcSourceScanType::Progressive),
            (false, true) => SourceScan::Known(VvcSourceScanType::Interlaced),
            (false, false) => SourceScan::Known(VvcSourceScanType::Unspecified),
        }
    }

    /// Explicit range and colour information. Preserve the distinction between
    /// omitted VUI colour information and signalled unspecified CICP values.
    pub fn signal(&self) -> Option<VideoSignal> {
        Some(VideoSignal {
            full_range: self.vui_full_range_flag?,
            colour: Some(ColourDescription {
                primaries: self.vui_colour_primaries?.into(),
                transfer: self.vui_transfer_characteristics?.into(),
                matrix: self.vui_matrix_coeffs?.into(),
            }),
        })
    }

    pub(super) fn decode(
        b: &mut impl RbspByteCursor,
        chroma: VvcChromaFormat,
        size: u32,
    ) -> VvcCodecResult<Self> {
        let available = b.remaining_rbsp_bits()?;
        let mut parameters = b.scope(Self::SCHEMA.root, |b| Self::parameters(b, chroma))?;
        let f = &Self::F;
        if b.has_bits(1) {
            if let Some(count) = b.rbsp_data_bits()?.filter(|&count| count > 0) {
                b.bit_range(f.vui_reserved_payload_extension_data, count)?;
                parameters.reserved_extension_bits = count;
            }
            b.try_map_bit(f.vui_payload_bit_equal_to_one, |bit| {
                if bit {
                    Ok(())
                } else {
                    Err(VvcCodecError::invalid(f.vui_payload_bit_equal_to_one, bit))
                }
            })?;
            while !b.is_byte_aligned() {
                zero(b, f.vui_payload_bit_equal_to_zero)?;
            }
            if b.has_bits(1) {
                return Err(VvcCodecError::picture("data after VUI payload alignment"));
            }
        }
        if available < size * 8 {
            return Err(WireCodecError::eof_bits(size as usize * 8, available as usize).into());
        }
        Ok(parameters)
    }

    fn parameters(b: &mut impl BitCursor, chroma: VvcChromaFormat) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let progressive = b.bit(f.vui_progressive_source_flag)?;
        let interlaced = b.bit(f.vui_interlaced_source_flag)?;
        let non_packed = b.bit(f.vui_non_packed_constraint_flag)?;
        let non_projected = b.bit(f.vui_non_projected_constraint_flag)?;
        let aspect = b.bit(f.vui_aspect_ratio_info_present_flag)?;
        let constant = aspect
            .then(|| b.bit(f.vui_aspect_ratio_constant_flag))
            .transpose()?;
        let ratio = aspect
            .then(|| {
                b.u8_bits(f.vui_aspect_ratio_idc, 8)
                    .map(AspectRatioIdc::from)
            })
            .transpose()?;
        let (width, height) = if ratio == Some(AspectRatioIdc::ExtendedSAR) {
            let width = b.u16_bits(f.vui_sar_width, 16)?;
            let height = b.try_map_bits(f.vui_sar_height, 16, |raw| {
                let height = raw as u16;
                if width != 0 && height != 0 {
                    let (mut a, mut b) = (width, height);
                    while b != 0 {
                        (a, b) = (b, a % b);
                    }
                    if a != 1 {
                        return Err(VvcCodecError::invalid(f.vui_sar_height, raw));
                    }
                }
                Ok(height)
            })?;
            (Some(width), Some(height))
        } else {
            (None, None)
        };
        let overscan = b
            .bit(f.vui_overscan_info_present_flag)?
            .then(|| b.bit(f.vui_overscan_appropriate_flag))
            .transpose()?;
        let (primaries, transfer, matrix, full_range) =
            if b.bit(f.vui_colour_description_present_flag)? {
                let primaries = b.try_map_bits(f.vui_colour_primaries, 8, |v| {
                    CicpColorPrimaries::from_u8_opt(v as u8)
                        .ok_or_else(|| VvcCodecError::invalid(f.vui_colour_primaries, v))
                })?;
                let transfer = b.try_map_bits(f.vui_transfer_characteristics, 8, |v| {
                    CicpTransferCharacteristics::from_u8_opt(v as u8)
                        .ok_or_else(|| VvcCodecError::invalid(f.vui_transfer_characteristics, v))
                })?;
                let matrix = b.try_map_bits(f.vui_matrix_coeffs, 8, |v| {
                    let code = CicpMatrixCoefficientsV4::from_u8_opt(v as u8)
                        .ok_or_else(|| VvcCodecError::invalid(f.vui_matrix_coeffs, v))?;
                    // H.274 §7.3. H.266 has equal luma and chroma bit depths.
                    if chroma != VvcChromaFormat::Yuv444
                        && matches!(
                            code,
                            CicpMatrixCoefficientsV4::Identity
                                | CicpMatrixCoefficientsV4::YCgCoRe
                                | CicpMatrixCoefficientsV4::YCgCoRo
                        )
                    {
                        return Err(VvcCodecError::invalid(f.vui_matrix_coeffs, v));
                    }
                    Ok(code)
                })?;
                (
                    Some(primaries),
                    Some(transfer),
                    Some(matrix),
                    Some(b.bit(f.vui_full_range_flag)?),
                )
            } else {
                (None, None, None, None)
            };
        let located = b.bit(f.vui_chroma_loc_info_present_flag)?;
        let frame = progressive && !interlaced;
        let mut location = |present: bool, field| {
            present
                .then(|| bounded_ue(b, field, MAX_CHROMA_LOCATION))
                .transpose()
        };
        Ok(Self {
            vui_progressive_source_flag: progressive,
            vui_interlaced_source_flag: interlaced,
            vui_non_packed_constraint_flag: non_packed,
            vui_non_projected_constraint_flag: non_projected,
            vui_aspect_ratio_constant_flag: constant,
            vui_aspect_ratio_idc: ratio,
            vui_sar_width: width,
            vui_sar_height: height,
            vui_overscan_appropriate_flag: overscan,
            vui_colour_primaries: primaries,
            vui_transfer_characteristics: transfer,
            vui_matrix_coeffs: matrix,
            vui_full_range_flag: full_range,
            vui_chroma_sample_loc_type_frame: location(
                located && frame,
                f.vui_chroma_sample_loc_type_frame,
            )?,
            vui_chroma_sample_loc_type_top_field: location(
                located && !frame,
                f.vui_chroma_sample_loc_type_top_field,
            )?,
            vui_chroma_sample_loc_type_bottom_field: location(
                located && !frame,
                f.vui_chroma_sample_loc_type_bottom_field,
            )?,
            reserved_extension_bits: 0,
        })
    }
}
