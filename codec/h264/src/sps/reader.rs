use wire_codec::{
    BitCursor, BitDecode, BitRead, ByteCursor, StructSchema, WireInspect, WireSchema,
};

use crate::{
    errors::H264CodecError,
    scaling_list::{ScalingListRaw, SeqScalingMatrix},
    vui::VuiParameters,
};

use super::{
    FrameCropping, PicOrderCntType1, ProfileIdcRelated, Sps, chroma_format_idc::ChromaFormatIdc,
};

#[derive(WireSchema)]
#[wire(name = "h264_sps")]
#[wire_transient(rbsp)]
#[wire_transient(profile_idc)]
#[wire_transient(constraint_set0_flag)]
#[wire_transient(constraint_set1_flag)]
#[wire_transient(constraint_set2_flag)]
#[wire_transient(constraint_set3_flag)]
#[wire_transient(constraint_set4_flag)]
#[wire_transient(constraint_set5_flag)]
#[wire_transient(reserved_zero_2bits)]
#[wire_transient(level_idc)]
#[wire_transient(seq_parameter_set_id)]
#[wire_scope(profile_idc_related)]
#[wire_transient(chroma_format_idc)]
#[wire_transient(separate_colour_plane_flag)]
#[wire_transient(bit_depth_luma_minus8)]
#[wire_transient(bit_depth_chroma_minus8)]
#[wire_transient(qpprime_y_zero_transform_bypass_flag)]
#[wire_transient(seq_scaling_matrix_present_flag)]
#[wire_transient(seq_scaling_list_present_flag)]
#[wire_transient(delta_scale)]
#[wire_transient(log2_max_frame_num_minus4)]
#[wire_transient(pic_order_cnt_type)]
#[wire_transient(log2_max_pic_order_cnt_lsb_minus4)]
#[wire_scope(pic_order_cnt_type_1)]
#[wire_transient(delta_pic_order_always_zero_flag)]
#[wire_transient(offset_for_non_ref_pic)]
#[wire_transient(offset_for_top_to_bottom_field)]
#[wire_transient(num_ref_frames_in_pic_order_cnt_cycle)]
#[wire_transient(offset_for_ref_frame)]
#[wire_transient(max_num_ref_frames)]
#[wire_transient(gaps_in_frame_num_value_allowed_flag)]
#[wire_transient(pic_width_in_mbs_minus1)]
#[wire_transient(pic_height_in_map_units_minus1)]
#[wire_transient(frame_mbs_only_flag)]
#[wire_transient(mb_adaptive_frame_field_flag)]
#[wire_transient(direct_8x8_inference_flag)]
#[wire_transient(frame_cropping_flag)]
#[wire_scope(frame_cropping)]
#[wire_transient(frame_crop_left_offset)]
#[wire_transient(frame_crop_right_offset)]
#[wire_transient(frame_crop_top_offset)]
#[wire_transient(frame_crop_bottom_offset)]
#[wire_transient(vui_parameters_present_flag)]
#[wire_scope(vui_parameters)]
struct SpsSchema;

impl ProfileIdcRelated {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &SpsSchema::F;
        let chroma_raw = u8::try_from(cursor.ue(f.chroma_format_idc)?)
            .map_err(|_| H264CodecError::UnknownChromaFormatIdc(u8::MAX))?;
        let chroma_format_idc: ChromaFormatIdc = chroma_raw.try_into()?;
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
                seq_scaling_list_present_flag[i] = cursor.bit(f.seq_scaling_list_present_flag)?;
                if seq_scaling_list_present_flag[i] {
                    if i < 6 {
                        scaling_list_4x4[i] = ScalingListRaw::<16>::new_cursor(
                            cursor,
                            f.delta_scale,
                            &mut use_default_scaling_matrix_4x4_flag[i],
                        )?;
                    } else {
                        scaling_list_8x8[i - 6] = ScalingListRaw::<64>::new_cursor(
                            cursor,
                            f.delta_scale,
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
        let f = &SpsSchema::F;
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
        let f = &SpsSchema::F;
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
        let f = &SpsSchema::F;
        let profile_idc = cursor.bits(f.profile_idc, 8)? as u8;
        let constraint_set0_flag = cursor.bit(f.constraint_set0_flag)?;
        let constraint_set1_flag = cursor.bit(f.constraint_set1_flag)?;
        let constraint_set2_flag = cursor.bit(f.constraint_set2_flag)?;
        let constraint_set3_flag = cursor.bit(f.constraint_set3_flag)?;
        let constraint_set4_flag = cursor.bit(f.constraint_set4_flag)?;
        let constraint_set5_flag = cursor.bit(f.constraint_set5_flag)?;
        let reserved_zero_2bits = cursor.bits(f.reserved_zero_2bits, 2)? as u8;
        if reserved_zero_2bits != 0 {
            return Err(H264CodecError::SyntaxError(format!(
                "reserved_zero_2bits in sps should be 0: {reserved_zero_2bits}"
            )));
        }
        let level_idc = cursor.bits(f.level_idc, 8)? as u8;
        let seq_parameter_set_id = u8::try_from(cursor.ue(f.seq_parameter_set_id)?)
            .map_err(|_| H264CodecError::SyntaxError("seq_parameter_set_id exceeds u8".into()))?;
        let profile_idc_related = if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135]
            .contains(&profile_idc)
        {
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
    const SCHEMA: &'static StructSchema = &SpsSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(SpsSchema::F.rbsp, rem, Self::decode_bits_cursor)
    }
}

impl BitDecode for ProfileIdcRelated {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let chroma_raw = u8::try_from(reader.read_ue()?)
            .map_err(|_| H264CodecError::UnknownChromaFormatIdc(u8::MAX))?;
        let chroma_format_idc: ChromaFormatIdc = chroma_raw.try_into()?;
        let separate_colour_plane_flag = if matches!(chroma_format_idc, ChromaFormatIdc::Chroma444)
        {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let bit_depth_luma_minus8 = reader.read_ue()?;
        let bit_depth_chroma_minus8 = reader.read_ue()?;
        let qpprime_y_zero_transform_bypass_flag = reader.read_bit()?;
        let seq_scaling_matrix_present_flag = reader.read_bit()?;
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
                seq_scaling_list_present_flag[i] = reader.read_bit()?;
                if seq_scaling_list_present_flag[i] {
                    if i < 6 {
                        scaling_list_4x4[i] = ScalingListRaw::<16>::new(
                            reader,
                            &mut use_default_scaling_matrix_4x4_flag[i],
                        )?;
                    } else {
                        scaling_list_8x8[i - 6] = ScalingListRaw::<64>::new(
                            reader,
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

impl BitDecode for PicOrderCntType1 {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let delta_pic_order_always_zero_flag = reader.read_bit()?;
        let offset_for_non_ref_pic = reader.read_se()?;
        let offset_for_top_to_bottom_field = reader.read_se()?;
        let num_ref_frames_in_pic_order_cnt_cycle = reader.read_ue()?;
        if num_ref_frames_in_pic_order_cnt_cycle > 255 {
            return Err(H264CodecError::SyntaxError(format!(
                "num_ref_frames_in_pic_order_cnt_cycle out of range [0, 255]: {num_ref_frames_in_pic_order_cnt_cycle}"
            )));
        }
        let mut offset_for_ref_frame =
            Vec::with_capacity(num_ref_frames_in_pic_order_cnt_cycle as usize);
        for _ in 0..num_ref_frames_in_pic_order_cnt_cycle {
            offset_for_ref_frame.push(reader.read_se()?);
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

impl BitDecode for FrameCropping {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self {
            frame_crop_left_offset: reader.read_ue()?,
            frame_crop_right_offset: reader.read_ue()?,
            frame_crop_top_offset: reader.read_ue()?,
            frame_crop_bottom_offset: reader.read_ue()?,
        })
    }
}

impl BitDecode for Sps {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let profile_idc = reader.read_u8(8)?;
        let constraint_set0_flag = reader.read_bit()?;
        let constraint_set1_flag = reader.read_bit()?;
        let constraint_set2_flag = reader.read_bit()?;
        let constraint_set3_flag = reader.read_bit()?;
        let constraint_set4_flag = reader.read_bit()?;
        let constraint_set5_flag = reader.read_bit()?;
        let reserved_zero_2bits = reader.read_u8(2)?;
        if reserved_zero_2bits != 0 {
            return Err(H264CodecError::SyntaxError(format!(
                "reserved_zero_2bits in sps should be 0: {reserved_zero_2bits}"
            )));
        }
        let level_idc = reader.read_u8(8)?;
        let seq_parameter_set_id = u8::try_from(reader.read_ue()?)
            .map_err(|_| H264CodecError::SyntaxError("seq_parameter_set_id exceeds u8".into()))?;
        let profile_idc_related = if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135]
            .contains(&profile_idc)
        {
            Some(ProfileIdcRelated::decode_bits(reader)?)
        } else {
            None
        };
        let log2_max_frame_num_minus4 = reader.read_ue()?;
        let pic_order_cnt_type = reader.read_ue()?;
        let log2_max_pic_order_cnt_lsb_minus4 = if pic_order_cnt_type == 0 {
            Some(reader.read_ue()?)
        } else {
            None
        };
        let pic_order_cnt_type_1 = if pic_order_cnt_type == 1 {
            Some(PicOrderCntType1::decode_bits(reader)?)
        } else {
            None
        };
        let max_num_ref_frames = reader.read_ue()?;
        let gaps_in_frame_num_value_allowed_flag = reader.read_bit()?;
        let pic_width_in_mbs_minus1 = reader.read_ue()?;
        let pic_height_in_map_units_minus1 = reader.read_ue()?;
        let frame_mbs_only_flag = reader.read_bit()?;
        let mb_adaptive_frame_field_flag = if !frame_mbs_only_flag {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let direct_8x8_inference_flag = reader.read_bit()?;
        let frame_cropping_flag = reader.read_bit()?;
        let frame_cropping = if frame_cropping_flag {
            Some(FrameCropping::decode_bits(reader)?)
        } else {
            None
        };
        let vui_parameters_present_flag = reader.read_bit()?;
        let vui_parameters = if vui_parameters_present_flag {
            Some(VuiParameters::decode_bits(reader)?)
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
