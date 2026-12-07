use wire_codec::{BitEncode, BitWrite};

use crate::errors::H264CodecError;

use super::{
    FrameCropping, PicOrderCntType1, ProfileIdcRelated, Sps, chroma_format_idc::ChromaFormatIdc,
};

impl BitEncode for ProfileIdcRelated {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_ue(u8::from(self.chroma_format_idc) as u64)?;
        if let Some(separate_colour_plane_flag) = self.separate_colour_plane_flag {
            writer.write_bit(separate_colour_plane_flag);
        }
        writer.write_ue(self.bit_depth_luma_minus8)?;
        writer.write_ue(self.bit_depth_chroma_minus8)?;
        writer.write_bit(self.qpprime_y_zero_transform_bypass_flag);
        if let Some(seq_scaling_matrix) = &self.seq_scaling_matrix {
            writer.write_bit(true);
            let cnt = if !matches!(self.chroma_format_idc, ChromaFormatIdc::Chroma444) {
                8
            } else {
                12
            };
            for i in 0..cnt {
                let present = seq_scaling_matrix.seq_scaling_list_present_flag[i];
                writer.write_bit(present);
                if present {
                    if i < 6 {
                        seq_scaling_matrix.scaling_list_4x4[i].encode_bits(writer)?;
                    } else {
                        seq_scaling_matrix.scaling_list_8x8[i - 6].encode_bits(writer)?;
                    }
                }
            }
        } else {
            writer.write_bit(false);
        }
        Ok(())
    }
}

impl BitEncode for PicOrderCntType1 {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.delta_pic_order_always_zero_flag);
        writer.write_se(self.offset_for_non_ref_pic)?;
        writer.write_se(self.offset_for_top_to_bottom_field)?;
        writer.write_ue(self.offset_for_ref_frame.len() as u64)?;
        for item in &self.offset_for_ref_frame {
            writer.write_se(*item)?;
        }
        Ok(())
    }
}

impl BitEncode for FrameCropping {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_ue(self.frame_crop_left_offset)?;
        writer.write_ue(self.frame_crop_right_offset)?;
        writer.write_ue(self.frame_crop_top_offset)?;
        writer.write_ue(self.frame_crop_bottom_offset)?;
        Ok(())
    }
}

impl BitEncode for Sps {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(8, self.profile_idc as u64)?;
        writer.write_bit(self.constraint_set0_flag);
        writer.write_bit(self.constraint_set1_flag);
        writer.write_bit(self.constraint_set2_flag);
        writer.write_bit(self.constraint_set3_flag);
        writer.write_bit(self.constraint_set4_flag);
        writer.write_bit(self.constraint_set5_flag);
        writer.write_bits(2, 0)?;
        writer.write_bits(8, self.level_idc as u64)?;
        writer.write_ue(self.seq_parameter_set_id as u64)?;
        if let Some(profile_idc_related) = &self.profile_idc_related {
            profile_idc_related.encode_bits(writer)?;
        }
        writer.write_ue(self.log2_max_frame_num_minus4)?;
        writer.write_ue(self.pic_order_cnt_type)?;
        if let Some(log2_max_pic_order_cnt_lsb_minus4) = self.log2_max_pic_order_cnt_lsb_minus4 {
            writer.write_ue(log2_max_pic_order_cnt_lsb_minus4)?;
        } else if let Some(pic_order_type1) = &self.pic_order_cnt_type_1 {
            pic_order_type1.encode_bits(writer)?;
        }
        writer.write_ue(self.max_num_ref_frames)?;
        writer.write_bit(self.gaps_in_frame_num_value_allowed_flag);
        writer.write_ue(self.pic_width_in_mbs_minus1)?;
        writer.write_ue(self.pic_height_in_map_units_minus1)?;
        if let Some(mb_adaptive_frame_field_flag) = self.mb_adaptive_frame_field_flag {
            writer.write_bit(false);
            writer.write_bit(mb_adaptive_frame_field_flag);
        } else {
            writer.write_bit(true);
        }
        writer.write_bit(self.direct_8x8_inference_flag);
        if let Some(frame_cropping) = &self.frame_cropping {
            writer.write_bit(true);
            frame_cropping.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(vui) = &self.vui_parameters {
            writer.write_bit(true);
            vui.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        Ok(())
    }
}
