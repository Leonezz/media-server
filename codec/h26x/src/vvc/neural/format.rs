//! H.274 §8.28.1. The format is the unchanged part of an update,
//! from nnpfc_num_input_pics_minus1 through the padding parameters.
use super::{
    MAX_INPUTS, NeuralCursor, VvcNeuralFilterCharacteristics as Purpose, VvcNeuralTensor, bounded,
};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.nnpfc_out_colour_format_idc",spec=media_standards::H274_V4,clause="8.28.1.2")]
pub enum VvcNeuralColourFormat {
    #[inspect(value = 1, label = "4:2:0")]
    Yuv420,
    #[inspect(value = 2, label = "4:2:2")]
    Yuv422,
    #[inspect(value = 3, label = "4:4:4")]
    Yuv444,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.nnpfc_padding_type",spec=media_standards::H274_V4,clause="Table 23")]
pub enum VvcNeuralPadding {
    #[inspect(value = 0)]
    Zero,
    #[inspect(value = 1)]
    Replication,
    #[inspect(value = 2)]
    Reflection,
    #[inspect(value = 3)]
    WrapAround,
    #[inspect(value = 4)]
    Fixed,
    #[inspect(range=5..=15,status=reserved)]
    Reserved(u8),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="filter_format",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
#[wire_transient(
    nnpfc_num_input_pics_minus1,
    domain = Numeric,
    doc = "Number of input pictures minus one. A single input has no explicit flags."
)]
#[wire_scope(inputs, doc = "Pictures in reverse output order.")]
#[wire_scope(intervals, doc = "Consecutive picture pairs in reverse output order.")]
pub struct VvcNeuralFormat {
    /// Ordered input-to-output flags. Omitted for a single input.
    #[wire(domain = Flag)]
    pub nnpfc_input_pic_filtering_flag: Option<Box<[bool]>>,
    /// Replace absent inputs with zeros instead of a neighbouring picture.
    #[wire(domain = Flag)]
    pub nnpfc_absent_input_pic_zero_flag: Option<bool>,
    /// Chroma upsampling output, true for 4:4:4, false for 4:2:2.
    #[wire(domain = Flag)]
    pub nnpfc_out_sub_c_flag: Option<bool>,
    /// Chroma format following colourization.
    #[wire(values=VvcNeuralColourFormat)]
    pub nnpfc_out_colour_format_idc: Option<VvcNeuralColourFormat>,
    /// Resampling factors before any spatial extrapolation.
    #[wire(domain = Structure)]
    pub resampling: Option<VvcNeuralResampling>,
    /// Number of interpolated pictures between adjacent inputs.
    #[wire(domain = Numeric)]
    pub nnpfc_interpolated_pics: Box<[u8]>,
    /// Extrapolated picture count minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_extrapolated_pics_minus1: Option<u8>,
    /// Signed spatial extrapolation offsets.
    #[wire(domain = Structure)]
    pub spatial: Option<VvcNeuralSpatialOffsets>,
    /// Tensor formatting and auxiliary data.
    #[wire(domain = Structure)]
    pub tensor: VvcNeuralTensor,
    /// Overlap in luma samples. Inferred zero for spatial extrapolation.
    #[wire(domain = Numeric)]
    pub nnpfc_overlap: Option<u16>,
    /// A fixed patch size is inferred for spatial extrapolation.
    #[wire(domain = Flag)]
    pub nnpfc_constant_patch_size_flag: Option<bool>,
    /// Width of a fixed input patch minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_patch_width_minus1: Option<u16>,
    /// Height of a fixed input patch minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_patch_height_minus1: Option<u16>,
    /// Extended width step excluding overlap, minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_extended_patch_width_cd_delta_minus1: Option<u16>,
    /// Extended height step excluding overlap, minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_extended_patch_height_cd_delta_minus1: Option<u16>,
    /// Table 23 sample padding process.
    #[wire(values=VvcNeuralPadding)]
    pub nnpfc_padding_type: VvcNeuralPadding,
    /// Fixed luma padding in the input picture's sample domain.
    #[wire(domain = Numeric)]
    pub nnpfc_luma_padding_val: Option<u32>,
    /// Fixed Cb padding in the input picture's sample domain.
    #[wire(domain = Numeric)]
    pub nnpfc_cb_padding_val: Option<u32>,
    /// Fixed Cr padding in the input picture's sample domain.
    #[wire(domain = Numeric)]
    pub nnpfc_cr_padding_val: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="resampling",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
pub struct VvcNeuralResampling {
    /// Horizontal numerator minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_pic_width_num_minus1: u16,
    /// Horizontal denominator minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_pic_width_denom_minus1: u16,
    /// Vertical numerator minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_pic_height_num_minus1: u16,
    /// Vertical denominator minus one.
    #[wire(domain = Numeric)]
    pub nnpfc_pic_height_denom_minus1: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="spatial_extrapolation",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
pub struct VvcNeuralSpatialOffsets {
    /// Left offset in output chroma sample spacing.
    #[wire(domain = Numeric)]
    pub nnpfc_spatial_extrapolation_left_offset: i32,
    /// Right offset in output chroma sample spacing.
    #[wire(domain = Numeric)]
    pub nnpfc_spatial_extrapolation_right_offset: i32,
    /// Top offset in output chroma sample spacing.
    #[wire(domain = Numeric)]
    pub nnpfc_spatial_extrapolation_top_offset: i32,
    /// Bottom offset in output chroma sample spacing.
    #[wire(domain = Numeric)]
    pub nnpfc_spatial_extrapolation_bottom_offset: i32,
}

impl VvcNeuralResampling {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let mut pair = |num, denom| {
            let n = bounded(b, num, u32::from(u16::MAX))?;
            let d = b.try_map_ue(denom, |v| {
                let a = u64::from(n) + 1;
                if v > u64::from(u16::MAX) || a > 16 * (v + 1) || v + 1 > 16 * a {
                    return Err(WireCodecError::InvalidData(
                        "invalid NNPFC resampling factor",
                    ));
                }
                Ok(v as u16)
            })?;
            Ok::<_, WireCodecError>((n as u16, d))
        };
        let (nnpfc_pic_width_num_minus1, nnpfc_pic_width_denom_minus1) =
            pair(f.nnpfc_pic_width_num_minus1, f.nnpfc_pic_width_denom_minus1)?;
        let (nnpfc_pic_height_num_minus1, nnpfc_pic_height_denom_minus1) = pair(
            f.nnpfc_pic_height_num_minus1,
            f.nnpfc_pic_height_denom_minus1,
        )?;
        Ok(Self {
            nnpfc_pic_width_num_minus1,
            nnpfc_pic_width_denom_minus1,
            nnpfc_pic_height_num_minus1,
            nnpfc_pic_height_denom_minus1,
        })
    }
}

impl VvcNeuralSpatialOffsets {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let mut positive = false;
        let mut offset = |field: FieldSpec, last: bool| {
            b.try_map_se(field, |v| {
                positive |= v > 0;
                ((-65536..=65536).contains(&v) && (!last || positive))
                    .then_some(v as i32)
                    .ok_or(WireCodecError::InvalidData(
                        "invalid NNPFC spatial extrapolation",
                    ))
            })
        };
        Ok(Self {
            nnpfc_spatial_extrapolation_left_offset: offset(
                f.nnpfc_spatial_extrapolation_left_offset,
                false,
            )?,
            nnpfc_spatial_extrapolation_right_offset: offset(
                f.nnpfc_spatial_extrapolation_right_offset,
                false,
            )?,
            nnpfc_spatial_extrapolation_top_offset: offset(
                f.nnpfc_spatial_extrapolation_top_offset,
                false,
            )?,
            nnpfc_spatial_extrapolation_bottom_offset: offset(
                f.nnpfc_spatial_extrapolation_bottom_offset,
                true,
            )?,
        })
    }
}

impl VvcNeuralFormat {
    pub fn input_pictures(&self) -> usize {
        self.nnpfc_input_pic_filtering_flag
            .as_deref()
            .map_or(1, <[bool]>::len)
    }
    pub(super) fn ignored(&self) -> bool {
        self.tensor.ignored() || matches!(self.nnpfc_padding_type, VvcNeuralPadding::Reserved(_))
    }
    pub(super) fn heap_bytes(&self) -> usize {
        self.nnpfc_input_pic_filtering_flag
            .as_deref()
            .map_or(0, <[bool]>::len)
            + self.nnpfc_interpolated_pics.len()
            + self.tensor.heap_bytes()
    }

    pub(super) fn decode(
        b: &mut impl NeuralCursor,
        purpose: u16,
        left: &mut usize,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let rate = purpose & Purpose::PICTURE_RATE_UPSAMPLING != 0;
        let temporal = purpose & Purpose::TEMPORAL_EXTRAPOLATION != 0;
        let n = b.try_map_ue(f.nnpfc_num_input_pics_minus1, |v| {
            (v < u64::from(MAX_INPUTS) && (!rate || v != 0))
                .then_some(v as u32)
                .ok_or(WireCodecError::InvalidData(
                    "invalid NNPFC input picture count",
                ))
        })?;
        let (nnpfc_input_pic_filtering_flag, nnpfc_absent_input_pic_zero_flag) = if n > 0 {
            let mut flags = Vec::with_capacity(n as usize + 1);
            let mut output = rate || temporal;
            for i in 0..=n {
                flags.push(b.scope_indexed(f.inputs, i, |b| {
                    b.try_map_bit(f.nnpfc_input_pic_filtering_flag, |v| {
                        output |= v;
                        (i < n || output)
                            .then_some(v)
                            .ok_or(WireCodecError::InvalidData("NNPFC has no output picture"))
                    })
                })?);
            }
            *left = left.saturating_sub(flags.len());
            (
                Some(flags.into_boxed_slice()),
                Some(b.bit(f.nnpfc_absent_input_pic_zero_flag)?),
            )
        } else {
            (None, None)
        };
        let nnpfc_out_sub_c_flag = (purpose & Purpose::CHROMA_UPSAMPLING != 0)
            .then(|| b.bit(f.nnpfc_out_sub_c_flag))
            .transpose()?;
        let nnpfc_out_colour_format_idc = (purpose & Purpose::COLOURIZATION != 0)
            .then(|| {
                b.try_map_bits(f.nnpfc_out_colour_format_idc, 2, |v| match v {
                    1 => Ok(VvcNeuralColourFormat::Yuv420),
                    2 => Ok(VvcNeuralColourFormat::Yuv422),
                    3 => Ok(VvcNeuralColourFormat::Yuv444),
                    _ => Err(WireCodecError::InvalidData(
                        "invalid NNPFC colourization format",
                    )),
                })
            })
            .transpose()?;
        let resampling = (purpose & Purpose::RESOLUTION_RESAMPLING != 0)
            .then(|| b.scope(f.resampling, VvcNeuralResampling::decode))
            .transpose()?;
        let mut interpolated = Vec::new();
        if rate {
            *left = left.saturating_sub(n as usize);
            interpolated.reserve_exact(n as usize);
            let mut any = false;
            for i in 0..n {
                interpolated.push(b.scope_indexed(f.intervals, i, |b| {
                    b.try_map_ue(f.nnpfc_interpolated_pics, |v| {
                        any |= v != 0;
                        (v <= 63 && (i + 1 < n || any)).then_some(v as u8).ok_or(
                            WireCodecError::InvalidData("invalid NNPFC interpolation count"),
                        )
                    })
                })?);
            }
        }
        let nnpfc_extrapolated_pics_minus1 = temporal
            .then(|| bounded(b, f.nnpfc_extrapolated_pics_minus1, 62).map(|v| v as u8))
            .transpose()?;
        let spatial = (purpose & Purpose::SPATIAL_EXTRAPOLATION != 0)
            .then(|| b.scope(f.spatial, VvcNeuralSpatialOffsets::decode))
            .transpose()?;
        let tensor = b.scope(f.tensor, |b| {
            VvcNeuralTensor::decode(
                b,
                purpose,
                nnpfc_out_sub_c_flag,
                nnpfc_out_colour_format_idc,
                left,
            )
        })?;
        let (nnpfc_overlap, nnpfc_constant_patch_size_flag) = if spatial.is_none() {
            (
                Some(bounded(b, f.nnpfc_overlap, 16383)? as u16),
                Some(b.bit(f.nnpfc_constant_patch_size_flag)?),
            )
        } else {
            (None, None)
        };
        let mut size = |field| bounded(b, field, 32766).map(|v| Some(v as u16));
        let (
            nnpfc_patch_width_minus1,
            nnpfc_patch_height_minus1,
            nnpfc_extended_patch_width_cd_delta_minus1,
            nnpfc_extended_patch_height_cd_delta_minus1,
        ) = if nnpfc_constant_patch_size_flag.unwrap_or(true) {
            (
                size(f.nnpfc_patch_width_minus1)?,
                size(f.nnpfc_patch_height_minus1)?,
                None,
                None,
            )
        } else {
            (
                None,
                None,
                size(f.nnpfc_extended_patch_width_cd_delta_minus1)?,
                size(f.nnpfc_extended_patch_height_cd_delta_minus1)?,
            )
        };
        let nnpfc_padding_type = match bounded(b, f.nnpfc_padding_type, 15)? as u8 {
            0 => VvcNeuralPadding::Zero,
            1 => VvcNeuralPadding::Replication,
            2 => VvcNeuralPadding::Reflection,
            3 => VvcNeuralPadding::WrapAround,
            4 => VvcNeuralPadding::Fixed,
            v => VvcNeuralPadding::Reserved(v),
        };
        let (nnpfc_luma_padding_val, nnpfc_cb_padding_val, nnpfc_cr_padding_val) =
            if nnpfc_padding_type == VvcNeuralPadding::Fixed {
                // The actual input picture can be the result of a prior process,
                // rather than the cropped VCL picture. Check its depth at binding.
                use super::VvcNeuralTensorOrder::{Chroma, Luma};
                let y = (tensor.nnpfc_inp_order_idc != Chroma)
                    .then(|| bounded(b, f.nnpfc_luma_padding_val, u32::MAX))
                    .transpose()?;
                if tensor.nnpfc_inp_order_idc == Luma {
                    (y, None, None)
                } else {
                    (
                        y,
                        Some(bounded(b, f.nnpfc_cb_padding_val, u32::MAX)?),
                        Some(bounded(b, f.nnpfc_cr_padding_val, u32::MAX)?),
                    )
                }
            } else {
                (None, None, None)
            };
        Ok(Self {
            nnpfc_input_pic_filtering_flag,
            nnpfc_absent_input_pic_zero_flag,
            nnpfc_out_sub_c_flag,
            nnpfc_out_colour_format_idc,
            resampling,
            nnpfc_interpolated_pics: interpolated.into_boxed_slice(),
            nnpfc_extrapolated_pics_minus1,
            spatial,
            tensor,
            nnpfc_overlap,
            nnpfc_constant_patch_size_flag,
            nnpfc_patch_width_minus1,
            nnpfc_patch_height_minus1,
            nnpfc_extended_patch_width_cd_delta_minus1,
            nnpfc_extended_patch_height_cd_delta_minus1,
            nnpfc_padding_type,
            nnpfc_luma_padding_val,
            nnpfc_cb_padding_val,
            nnpfc_cr_padding_val,
        })
    }
}
