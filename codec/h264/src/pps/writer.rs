use wire_codec::{BitEncode, BitWrite};

use crate::errors::H264CodecError;

use super::{
    MoreData, NumSliceGroupsMinus1Positive, Pps, SliceGroupMapType0, SliceGroupMapType2,
    SliceGroupMapType6, SliceGroupMapType345, SliceGroupMapTypeRelated,
};

impl BitEncode for SliceGroupMapType0 {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        for item in &self.run_length_minus1 {
            writer.write_ue(*item)?;
        }
        Ok(())
    }
}

impl BitEncode for SliceGroupMapType2 {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        for item in &self.items {
            writer.write_ue(item.top_left)?;
            writer.write_ue(item.bottom_right)?;
        }
        Ok(())
    }
}

impl BitEncode for SliceGroupMapType345 {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.slice_group_change_direction_flag);
        writer.write_ue(self.slice_group_change_rate_minus1)?;
        Ok(())
    }
}

impl BitEncode for SliceGroupMapType6 {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let count_minus1 = self.slice_group_id.len().saturating_sub(1) as u64;
        writer.write_ue(count_minus1)?;
        if self.bits_cnt > 0 {
            for item in &self.slice_group_id {
                writer.write_bits(self.bits_cnt, *item)?;
            }
        }
        Ok(())
    }
}

impl BitEncode for SliceGroupMapTypeRelated {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Type0(item) => item.encode_bits(writer),
            Self::Type1 => Ok(()),
            Self::Type2(item) => item.encode_bits(writer),
            Self::Type345(item) => item.encode_bits(writer),
            Self::Type6(item) => item.encode_bits(writer),
        }
    }
}

impl BitEncode for NumSliceGroupsMinus1Positive {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_ue(self.slice_group_map_type as u64)?;
        self.slice_group_map_type_related.encode_bits(writer)
    }
}

impl BitEncode for MoreData {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.transform_8x8_flag);
        if let Some(pic_scaling_matrix) = &self.pic_scaling_matrix {
            writer.write_bit(true);
            for (i, present) in pic_scaling_matrix
                .seq_scaling_list_present_flag
                .iter()
                .enumerate()
            {
                writer.write_bit(*present);
                if !*present {
                    continue;
                }
                if i < 6 {
                    pic_scaling_matrix.scaling_list_4x4[i].encode_bits(writer)?;
                } else {
                    pic_scaling_matrix.scaling_list_8x8[i - 6].encode_bits(writer)?;
                }
            }
        } else {
            writer.write_bit(false);
        }
        writer.write_se(self.second_chroma_qp_index_offset)?;
        Ok(())
    }
}

impl BitEncode for Pps {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if !self.valid_groups() {
            return Err(H264CodecError::ParameterField {
                field: "slice_group",
            });
        }
        writer.write_ue(self.pic_parameter_set_id as u64)?;
        writer.write_ue(self.seq_parameter_set_id as u64)?;
        writer.write_bit(self.entropy_coding_mode_flag);
        writer.write_bit(self.bottom_field_pic_order_in_frame_present_flag);
        writer.write_ue(self.num_slice_groups_minus1)?;
        if let Some(pos) = &self.num_slice_groups_minus1_positive {
            pos.encode_bits(writer)?;
        }
        writer.write_ue(self.num_ref_idx_10_default_active_minus1 as u64)?;
        writer.write_ue(self.num_ref_idx_11_default_active_minus1 as u64)?;
        writer.write_bit(self.weighted_pred_flag);
        writer.write_bits(2, self.weighted_bipred_idc as u64)?;
        writer.write_se(self.pic_init_qp_minus26 as i64)?;
        writer.write_se(self.pic_init_qs_minus26 as i64)?;
        writer.write_se(self.chroma_qp_index_offset as i64)?;
        writer.write_bit(self.deblocking_filter_control_present_flag);
        writer.write_bit(self.constrained_intra_pred_flag);
        writer.write_bit(self.redundant_pic_cnt_present_flag);
        if let Some(more_data) = &self.more_data {
            more_data.encode_bits(writer)?;
        }
        Ok(())
    }
}
