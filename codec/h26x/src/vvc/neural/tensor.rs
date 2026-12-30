//! NNPFC tensor layout and independent H.273 codes.
use super::{
    NeuralCursor, TextKind, VvcNeuralColourFormat, VvcNeuralFilterCharacteristics as Purpose,
    VvcNeuralText, align, bounded, octet, string,
};
use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficientsV4, CicpTransferCharacteristics},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.nnpfc_tensor_format",spec=media_standards::H274_V4,clause="8.28.1.2")]
pub enum VvcNeuralTensorFormat {
    #[inspect(value = 0)]
    Real,
    #[inspect(value = 1)]
    UnsignedInteger,
    #[inspect(range=2..=255,status=reserved)]
    Reserved(u8),
}
impl VvcNeuralTensorFormat {
    fn decode(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<Self> {
        Ok(match octet(b, field)? {
            0 => Self::Real,
            1 => Self::UnsignedInteger,
            v => Self::Reserved(v),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.nnpfc_tensor_order",spec=media_standards::H274_V4,clause="8.28.1.2")]
pub enum VvcNeuralTensorOrder {
    #[inspect(value = 0)]
    Luma,
    #[inspect(value = 1)]
    Chroma,
    #[inspect(value = 2)]
    LumaChroma,
    #[inspect(value = 3)]
    InterleavedLumaChroma,
    #[inspect(range=4..=255,status=reserved)]
    Reserved(u8),
}
impl VvcNeuralTensorOrder {
    fn decode(
        b: &mut impl BitCursor,
        field: FieldSpec,
        purpose: u16,
        output: bool,
    ) -> WireCodecResult<Self> {
        b.try_map_ue(field, |v| {
            let up = purpose & Purpose::CHROMA_UPSAMPLING != 0;
            let colour = purpose & Purpose::COLOURIZATION != 0;
            match v {
                0 if !up && !(output && colour) => Ok(Self::Luma),
                1 => Ok(Self::Chroma),
                2 => Ok(Self::LumaChroma),
                3 if !(up && output) => Ok(Self::InterleavedLumaChroma),
                4..=255 => Ok(Self::Reserved(v as u8)),
                _ => Err(WireCodecError::InvalidData("invalid NNPFC tensor order")),
            }
        })
    }
    fn depths(
        self,
        b: &mut impl BitCursor,
        format: VvcNeuralTensorFormat,
        y: FieldSpec,
        c: FieldSpec,
    ) -> WireCodecResult<(Option<u8>, Option<u8>)> {
        if format != VvcNeuralTensorFormat::UnsignedInteger {
            return Ok((None, None));
        }
        let mut depth = |field| bounded(b, field, 24).map(|v| v as u8);
        Ok((
            (self != Self::Chroma).then(|| depth(y)).transpose()?,
            (self != Self::Luma).then(|| depth(c)).transpose()?,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="tensor",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
#[wire_transient(nnpfc_alignment_zero_bit_c, domain = Reserved, doc = "Byte alignment before the prompt.")]
#[wire_scope(prompt_alignment, doc = "Zero alignment bits.")]
#[wire_transient(
    nnpfc_separate_colour_description_present_flag,
    domain = Flag,
    doc = "Separate colour information follows."
)]
pub struct VvcNeuralTensor {
    /// Store component channels in the last tensor dimension.
    #[wire(domain = Flag)]
    pub nnpfc_component_last_flag: bool,
    /// Numeric representation of input samples.
    #[wire(values=VvcNeuralTensorFormat)]
    pub nnpfc_inp_format_idc: VvcNeuralTensorFormat,
    /// Auxiliary inputs. Bits 0, 1 and 2 request strength, prompt and seed.
    #[wire(domain = Bitmask)]
    pub nnpfc_auxiliary_inp_idc: u8,
    /// Request the prompt from the bitstream.
    #[wire(domain = Flag)]
    pub nnpfc_inband_prompt_flag: Option<bool>,
    /// A null prompt requires a prompt update at activation.
    #[wire(domain = Text)]
    pub nnpfc_prompt: Option<VvcNeuralText>,
    // Starting byte of the actual st(v), relative to the containing payload.
    // Comparison still needs this range if optional text details were omitted.
    #[wire(skip)]
    pub(super) prompt_byte: Option<u32>,
    /// Request the seed from the bitstream.
    #[wire(domain = Flag)]
    pub nnpfc_inband_seed_flag: Option<bool>,
    /// Seed before any per-activation replacement.
    #[wire(domain = Numeric)]
    pub nnpfc_seed: Option<u16>,
    /// Input channel layout.
    #[wire(values=VvcNeuralTensorOrder)]
    pub nnpfc_inp_order_idc: VvcNeuralTensorOrder,
    /// Integer input luma precision minus eight.
    #[wire(domain = Numeric)]
    pub nnpfc_inp_tensor_luma_bitdepth_minus8: Option<u8>,
    /// Integer input chroma precision minus eight.
    #[wire(domain = Numeric)]
    pub nnpfc_inp_tensor_chroma_bitdepth_minus8: Option<u8>,
    /// Numeric representation of output samples.
    #[wire(values=VvcNeuralTensorFormat)]
    pub nnpfc_out_format_idc: VvcNeuralTensorFormat,
    /// Output channel layout.
    #[wire(values=VvcNeuralTensorOrder)]
    pub nnpfc_out_order_idc: VvcNeuralTensorOrder,
    /// Integer output luma precision minus eight.
    #[wire(domain = Numeric)]
    pub nnpfc_out_tensor_luma_bitdepth_minus8: Option<u8>,
    /// Integer output chroma precision minus eight.
    #[wire(domain = Numeric)]
    pub nnpfc_out_tensor_chroma_bitdepth_minus8: Option<u8>,
    /// Colour description of the output, not the VCL picture.
    #[wire(domain = Structure)]
    pub colour: Option<VvcNeuralColour>,
    /// Explicit only for non-luma output.
    #[wire(domain = Flag)]
    pub nnpfc_chroma_loc_info_present_flag: Option<bool>,
    /// Chroma sample location in the generated picture.
    #[wire(values = crate::vui::H274ChromaSampleLocType)]
    pub nnpfc_chroma_sample_loc_type_frame: Option<u8>,
}

impl VvcNeuralTensor {
    pub(super) fn ignored(&self) -> bool {
        self.nnpfc_auxiliary_inp_idc > 7
            || matches!(
                self.nnpfc_inp_format_idc,
                VvcNeuralTensorFormat::Reserved(_)
            )
            || matches!(
                self.nnpfc_out_format_idc,
                VvcNeuralTensorFormat::Reserved(_)
            )
            || matches!(self.nnpfc_inp_order_idc, VvcNeuralTensorOrder::Reserved(_))
            || matches!(self.nnpfc_out_order_idc, VvcNeuralTensorOrder::Reserved(_))
    }
    pub(super) fn heap_bytes(&self) -> usize {
        self.nnpfc_prompt
            .as_ref()
            .map_or(0, VvcNeuralText::heap_bytes)
    }
    pub(super) fn decode(
        b: &mut impl NeuralCursor,
        purpose: u16,
        out_sub_c: Option<bool>,
        colourization: Option<VvcNeuralColourFormat>,
        left: &mut usize,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let nnpfc_component_last_flag = b.bit(f.nnpfc_component_last_flag)?;
        let nnpfc_inp_format_idc = VvcNeuralTensorFormat::decode(b, f.nnpfc_inp_format_idc)?;
        let nnpfc_auxiliary_inp_idc = octet(b, f.nnpfc_auxiliary_inp_idc)?;
        let nnpfc_inband_prompt_flag = (nnpfc_auxiliary_inp_idc & 2 != 0)
            .then(|| b.bit(f.nnpfc_inband_prompt_flag))
            .transpose()?;
        let mut prompt_byte = None;
        let nnpfc_prompt = if nnpfc_inband_prompt_flag == Some(true) {
            align(b, f.prompt_alignment, f.nnpfc_alignment_zero_bit_c)?;
            prompt_byte = Some(b.position() / 8);
            Some(string(b, f.nnpfc_prompt, TextKind::Prompt, left, None)?)
        } else {
            None
        };
        let nnpfc_inband_seed_flag = (nnpfc_auxiliary_inp_idc & 4 != 0)
            .then(|| b.bit(f.nnpfc_inband_seed_flag))
            .transpose()?;
        let nnpfc_seed = (nnpfc_inband_seed_flag == Some(true))
            .then(|| b.u16_bits(f.nnpfc_seed, 16))
            .transpose()?;
        let nnpfc_inp_order_idc =
            VvcNeuralTensorOrder::decode(b, f.nnpfc_inp_order_idc, purpose, false)?;
        let (iy, ic) = nnpfc_inp_order_idc.depths(
            b,
            nnpfc_inp_format_idc,
            f.nnpfc_inp_tensor_luma_bitdepth_minus8,
            f.nnpfc_inp_tensor_chroma_bitdepth_minus8,
        )?;
        let nnpfc_out_format_idc = VvcNeuralTensorFormat::decode(b, f.nnpfc_out_format_idc)?;
        if purpose & Purpose::BIT_DEPTH_UPSAMPLING != 0
            && nnpfc_out_format_idc == VvcNeuralTensorFormat::Real
        {
            return Err(b.field_error(
                f.nnpfc_out_format_idc,
                WireCodecError::InvalidData("NNPFC bit-depth upsampling requires integer output"),
            ));
        }
        let nnpfc_out_order_idc =
            VvcNeuralTensorOrder::decode(b, f.nnpfc_out_order_idc, purpose, true)?;
        let (oy, oc) = nnpfc_out_order_idc.depths(
            b,
            nnpfc_out_format_idc,
            f.nnpfc_out_tensor_luma_bitdepth_minus8,
            f.nnpfc_out_tensor_chroma_bitdepth_minus8,
        )?;
        if let (Some(iy), Some(ic), Some(oy), Some(oc)) = (iy, ic, oy, oc)
            && ((oy > iy && oc < ic) || (oy < iy && oc > ic))
        {
            return Err(b.field_error(
                f.nnpfc_out_tensor_chroma_bitdepth_minus8,
                WireCodecError::InvalidData("opposite NNPFC luma and chroma depth changes"),
            ));
        }
        let colour = if b.bit(f.nnpfc_separate_colour_description_present_flag)? {
            // In the absence of either purpose subsampling comes from the
            // input picture. Check only contradictions visible in this syntax.
            let may_be_444 = out_sub_c.unwrap_or(true)
                && colourization.is_none_or(|c| c == VvcNeuralColourFormat::Yuv444);
            Some(b.scope(f.colour, |b| {
                VvcNeuralColour::decode(
                    b,
                    nnpfc_out_format_idc,
                    oy.zip(oc),
                    nnpfc_out_order_idc,
                    may_be_444,
                )
            })?)
        } else {
            None
        };
        let nnpfc_chroma_loc_info_present_flag = (nnpfc_out_order_idc
            != VvcNeuralTensorOrder::Luma)
            .then(|| {
                b.try_map_bit(f.nnpfc_chroma_loc_info_present_flag, |v| {
                    (!v || colourization == Some(VvcNeuralColourFormat::Yuv420))
                        .then_some(v)
                        .ok_or(WireCodecError::InvalidData(
                            "NNPFC chroma location outside 4:2:0 colourization",
                        ))
                })
            })
            .transpose()?;
        let nnpfc_chroma_sample_loc_type_frame = (nnpfc_chroma_loc_info_present_flag == Some(true))
            .then(|| bounded(b, f.nnpfc_chroma_sample_loc_type_frame, 6).map(|v| v as u8))
            .transpose()?;
        Ok(Self {
            nnpfc_component_last_flag,
            nnpfc_inp_format_idc,
            nnpfc_auxiliary_inp_idc,
            nnpfc_inband_prompt_flag,
            nnpfc_prompt,
            prompt_byte,
            nnpfc_inband_seed_flag,
            nnpfc_seed,
            nnpfc_inp_order_idc,
            nnpfc_inp_tensor_luma_bitdepth_minus8: iy,
            nnpfc_inp_tensor_chroma_bitdepth_minus8: ic,
            nnpfc_out_format_idc,
            nnpfc_out_order_idc,
            nnpfc_out_tensor_luma_bitdepth_minus8: oy,
            nnpfc_out_tensor_chroma_bitdepth_minus8: oc,
            colour,
            nnpfc_chroma_loc_info_present_flag,
            nnpfc_chroma_sample_loc_type_frame,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="output_colour",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
pub struct VvcNeuralColour {
    /// Output colour primaries.
    #[wire(
        values = wire_codec::cicp::CicpColorPrimariesV4,
        reference(spec = media_standards::H273_V4, clause = "Table 2", role = value_table),
    )]
    pub nnpfc_colour_primaries: CicpColorPrimaries,
    /// Output transfer characteristics.
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 3", role = value_table),
    )]
    pub nnpfc_transfer_characteristics: CicpTransferCharacteristics,
    /// Matrix coefficients for integer tensor output.
    #[wire(
        values = wire_codec::cicp::CicpMatrixCoefficientsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 4", role = value_table),
    )]
    pub nnpfc_matrix_coeffs: Option<CicpMatrixCoefficientsV4>,
    /// Range for integer tensor output.
    #[wire(domain = Flag)]
    pub nnpfc_full_range_flag: Option<bool>,
}

impl VvcNeuralColour {
    fn decode(
        b: &mut impl BitCursor,
        format: VvcNeuralTensorFormat,
        depths: Option<(u8, u8)>,
        order: VvcNeuralTensorOrder,
        may_be_444: bool,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let nnpfc_colour_primaries = b.try_map_bits(f.nnpfc_colour_primaries, 8, |v| {
            CicpColorPrimaries::from_u8_opt(v as u8).ok_or(WireCodecError::InvalidData(
                "forbidden NNPFC colour primaries",
            ))
        })?;
        let nnpfc_transfer_characteristics =
            b.try_map_bits(f.nnpfc_transfer_characteristics, 8, |v| {
                CicpTransferCharacteristics::from_u8_opt(v as u8).ok_or(
                    WireCodecError::InvalidData("forbidden NNPFC transfer characteristics"),
                )
            })?;
        let (nnpfc_matrix_coeffs, nnpfc_full_range_flag) =
            if format == VvcNeuralTensorFormat::UnsignedInteger {
                let matrix = b.try_map_bits(f.nnpfc_matrix_coeffs, 8, |v| {
                    use CicpMatrixCoefficientsV4::{Identity, YCgCo, YCgCoRe, YCgCoRo};
                    let full = order == VvcNeuralTensorOrder::LumaChroma && may_be_444;
                    let matrix = CicpMatrixCoefficientsV4::from_u8_opt(v as u8).ok_or(
                        WireCodecError::InvalidData("forbidden NNPFC matrix coefficients"),
                    )?;
                    let valid = match matrix {
                        Identity | YCgCoRe | YCgCoRo => full && depths.is_some_and(|(y, c)| y == c),
                        YCgCo => depths.is_some_and(|(y, c)| y == c || (full && y + 1 == c)),
                        _ => true,
                    };
                    valid.then_some(matrix).ok_or(WireCodecError::InvalidData(
                        "inconsistent NNPFC matrix and output tensor",
                    ))
                })?;
                (Some(matrix), Some(b.bit(f.nnpfc_full_range_flag)?))
            } else {
                (None, None)
            };
        Ok(Self {
            nnpfc_colour_primaries,
            nnpfc_transfer_characteristics,
            nnpfc_matrix_coeffs,
            nnpfc_full_range_flag,
        })
    }
}
