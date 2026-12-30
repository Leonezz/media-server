use wire_codec::{
    BitCursor, BitDecode, BitRead, BitReadCursor, ByteCursor, StructSchema, WireInspect,
};

use crate::{
    errors::H264CodecError,
    reader::{map_ue_u8, ue_u8},
    scaling_list::{ScalingListRaw, SeqScalingMatrix},
    vui::VuiParameters,
};

use super::{
    FrameCropping, PicOrderCntType1, ProfileIdcRelated, Sps, chroma_format_idc::ChromaFormatIdc,
    profile,
};

impl ProfileIdcRelated {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let chroma_format_idc = map_ue_u8(cursor, f.chroma_format_idc, ChromaFormatIdc::try_from)?;
        let separate_colour_plane_flag = if matches!(chroma_format_idc, ChromaFormatIdc::Chroma444)
        {
            Some(cursor.bit(f.separate_colour_plane_flag)?)
        } else {
            None
        };
        let bit_depth_luma_minus8 = cursor.ue(f.bit_depth_luma_minus8)?;
        let bit_depth_chroma_minus8 = cursor.ue(f.bit_depth_chroma_minus8)?;
        let qpprime_y_zero_transform_bypass_flag =
            cursor.bit(f.qpprime_y_zero_transform_bypass_flag)?;
        let seq_scaling_matrix_present_flag = cursor.bit(f.seq_scaling_matrix_present_flag)?;
        let seq_scaling_matrix = if seq_scaling_matrix_present_flag {
            let cnt = if !matches!(chroma_format_idc, ChromaFormatIdc::Chroma444) {
                8
            } else {
                12
            };
            let mut seq_scaling_list_present_flag = [false; 12];
            let mut use_default_scaling_matrix_4x4_flag = [false; 6];
            let mut scaling_list_4x4 = [ScalingListRaw::<16>::default(); 6];
            let mut use_default_scaling_matrix_8x8_flag = [false; 6];
            let mut scaling_list_8x8 = [ScalingListRaw::<64>::default(); 6];
            for i in 0..cnt {
                seq_scaling_list_present_flag[i] =
                    cursor.bit(SeqScalingMatrix::F.seq_scaling_list_present_flag)?;
                if seq_scaling_list_present_flag[i] {
                    if i < 6 {
                        scaling_list_4x4[i] = ScalingListRaw::<16>::new_cursor(
                            cursor,
                            ScalingListRaw::<16>::F.delta_scale,
                            &mut use_default_scaling_matrix_4x4_flag[i],
                        )?;
                    } else {
                        scaling_list_8x8[i - 6] = ScalingListRaw::<64>::new_cursor(
                            cursor,
                            ScalingListRaw::<64>::F.delta_scale,
                            &mut use_default_scaling_matrix_8x8_flag[i - 6],
                        )?;
                    }
                }
            }
            Some(SeqScalingMatrix {
                scaling_list_4x4,
                scaling_list_8x8,
                seq_scaling_list_present_flag,
            })
        } else {
            None
        };
        Ok(Self {
            chroma_format_idc,
            separate_colour_plane_flag,
            bit_depth_luma_minus8,
            bit_depth_chroma_minus8,
            qpprime_y_zero_transform_bypass_flag,
            seq_scaling_matrix_present_flag,
            seq_scaling_matrix,
        })
    }
}

impl PicOrderCntType1 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let delta_pic_order_always_zero_flag = cursor.bit(f.delta_pic_order_always_zero_flag)?;
        let offset_for_non_ref_pic = cursor.se(f.offset_for_non_ref_pic)?;
        let offset_for_top_to_bottom_field = cursor.se(f.offset_for_top_to_bottom_field)?;
        let num_ref_frames_in_pic_order_cnt_cycle =
            cursor.ue(f.num_ref_frames_in_pic_order_cnt_cycle)?;
        if num_ref_frames_in_pic_order_cnt_cycle > 255 {
            return Err(H264CodecError::SyntaxError(format!(
                "num_ref_frames_in_pic_order_cnt_cycle out of range [0, 255]: {num_ref_frames_in_pic_order_cnt_cycle}"
            )));
        }
        let mut offset_for_ref_frame =
            Vec::with_capacity(num_ref_frames_in_pic_order_cnt_cycle as usize);
        for _ in 0..num_ref_frames_in_pic_order_cnt_cycle {
            offset_for_ref_frame.push(cursor.se(f.offset_for_ref_frame)?);
        }
        Ok(Self {
            delta_pic_order_always_zero_flag,
            offset_for_non_ref_pic,
            offset_for_top_to_bottom_field,
            num_ref_frames_in_pic_order_cnt_cycle,
            offset_for_ref_frame,
        })
    }
}

impl FrameCropping {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        Ok(Self {
            frame_crop_left_offset: cursor.ue(f.frame_crop_left_offset)?,
            frame_crop_right_offset: cursor.ue(f.frame_crop_right_offset)?,
            frame_crop_top_offset: cursor.ue(f.frame_crop_top_offset)?,
            frame_crop_bottom_offset: cursor.ue(f.frame_crop_bottom_offset)?,
        })
    }
}

impl Sps {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let profile_idc = cursor.bits(f.profile_idc, 8)? as u8;
        let constraint_set0_flag = cursor.bit(f.constraint_set0_flag)?;
        let constraint_set1_flag = cursor.bit(f.constraint_set1_flag)?;
        let constraint_set2_flag = cursor.bit(f.constraint_set2_flag)?;
        let constraint_set3_flag = cursor.bit(f.constraint_set3_flag)?;
        let constraint_set4_flag = cursor.bit(f.constraint_set4_flag)?;
        let constraint_set5_flag = cursor.bit(f.constraint_set5_flag)?;
        let reserved_zero_2bits = cursor.try_map_bits(f.reserved_zero_2bits, 2, |v| {
            let v = v as u8;
            if v != 0 {
                return Err(H264CodecError::SyntaxError(format!(
                    "reserved_zero_2bits in sps should be 0: {v}"
                )));
            }
            Ok(v)
        })?;
        let level_idc = cursor.u8_bits(
            super::level::field(f.level_idc, profile_idc, constraint_set3_flag),
            8,
        )?;
        let seq_parameter_set_id = ue_u8(cursor, f.seq_parameter_set_id)?;
        let profile_idc_related = if matches!(
            profile_idc,
            profile::HIGH
                | profile::HIGH_10
                | profile::HIGH_422
                | profile::HIGH_444_PREDICTIVE
                | profile::CAVLC_444_INTRA
                | profile::SCALABLE_BASELINE
                | profile::SCALABLE_HIGH
                | profile::MULTIVIEW_HIGH
                | profile::STEREO_HIGH
                | profile::MULTIVIEW_DEPTH_HIGH
                | profile::ENHANCED_MULTIVIEW_DEPTH_HIGH
                | profile::MFC_HIGH
                | profile::MFC_DEPTH_HIGH
        ) {
            Some(cursor.scope(f.profile_idc_related, ProfileIdcRelated::decode_bits_cursor)?)
        } else {
            None
        };
        let log2_max_frame_num_minus4 = cursor.ue(f.log2_max_frame_num_minus4)?;
        let pic_order_cnt_type = cursor.ue(f.pic_order_cnt_type)?;
        let log2_max_pic_order_cnt_lsb_minus4 = if pic_order_cnt_type == 0 {
            Some(cursor.ue(f.log2_max_pic_order_cnt_lsb_minus4)?)
        } else {
            None
        };
        let pic_order_cnt_type_1 = if pic_order_cnt_type == 1 {
            Some(cursor.scope(f.pic_order_cnt_type_1, PicOrderCntType1::decode_bits_cursor)?)
        } else {
            None
        };
        let max_num_ref_frames = cursor.ue(f.max_num_ref_frames)?;
        let gaps_in_frame_num_value_allowed_flag =
            cursor.bit(f.gaps_in_frame_num_value_allowed_flag)?;
        let pic_width_in_mbs_minus1 = cursor.ue(f.pic_width_in_mbs_minus1)?;
        let pic_height_in_map_units_minus1 = cursor.ue(f.pic_height_in_map_units_minus1)?;
        let frame_mbs_only_flag = cursor.bit(f.frame_mbs_only_flag)?;
        let mb_adaptive_frame_field_flag = if !frame_mbs_only_flag {
            Some(cursor.bit(f.mb_adaptive_frame_field_flag)?)
        } else {
            None
        };
        let direct_8x8_inference_flag = cursor.bit(f.direct_8x8_inference_flag)?;
        let frame_cropping_flag = cursor.bit(f.frame_cropping_flag)?;
        let frame_cropping = if frame_cropping_flag {
            Some(cursor.scope(f.frame_cropping, FrameCropping::decode_bits_cursor)?)
        } else {
            None
        };
        let vui_parameters_present_flag = cursor.bit(f.vui_parameters_present_flag)?;
        let vui_parameters = if vui_parameters_present_flag {
            Some(cursor.scope(f.vui_parameters, VuiParameters::decode_bits_cursor)?)
        } else {
            None
        };
        Ok(Self {
            profile_idc,
            constraint_set0_flag,
            constraint_set1_flag,
            constraint_set2_flag,
            constraint_set3_flag,
            constraint_set4_flag,
            constraint_set5_flag,
            reserved_zero_2bits,
            level_idc,
            seq_parameter_set_id,
            profile_idc_related,
            log2_max_frame_num_minus4,
            pic_order_cnt_type,
            log2_max_pic_order_cnt_lsb_minus4,
            pic_order_cnt_type_1,
            max_num_ref_frames,
            gaps_in_frame_num_value_allowed_flag,
            pic_width_in_mbs_minus1,
            pic_height_in_map_units_minus1,
            frame_mbs_only_flag,
            mb_adaptive_frame_field_flag,
            direct_8x8_inference_flag,
            frame_cropping_flag,
            frame_cropping,
            vui_parameters_present_flag,
            vui_parameters,
        })
    }
}

impl WireInspect for Sps {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(Self::F.rbsp, rem, |c| {
            let sps = Self::decode_bits_cursor(c)?;
            codec_h26x::read_optional_rbsp_trailing_bits(c)?;
            Ok(sps)
        })
    }
}

impl BitDecode for ProfileIdcRelated {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecode for PicOrderCntType1 {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecode for FrameCropping {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecode for Sps {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}
