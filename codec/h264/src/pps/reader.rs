use wire_codec::{
    BitCursor, BitDecode, BitDecodeWith, BitRead, ByteCursor, FieldSpec, RbspBitCursor,
    RbspBitReader, StructSchema, WireInspectWith, WireSchema,
};

use crate::{
    errors::H264CodecError,
    scaling_list::{ScalingListRaw, SeqScalingMatrix},
    sps::chroma_format_idc::ChromaFormatIdc,
};

use super::{
    MoreData, NumSliceGroupsMinus1Positive, Pps, SliceGroupMapType0, SliceGroupMapType2,
    SliceGroupMapType6, SliceGroupMapType345, SliceGroupMapTypeRelated, SliceGroupMaptype2Item,
};

#[derive(WireSchema)]
#[wire(name = "h264_pps")]
#[wire_transient(rbsp)]
#[wire_transient(pic_parameter_set_id)]
#[wire_transient(seq_parameter_set_id)]
#[wire_transient(entropy_coding_mode_flag)]
#[wire_transient(bottom_field_pic_order_in_frame_present_flag)]
#[wire_transient(num_slice_groups_minus1)]
#[wire_scope(slice_group)]
#[wire_transient(slice_group_map_type)]
#[wire_transient(run_length_minus1)]
#[wire_transient(top_left)]
#[wire_transient(bottom_right)]
#[wire_transient(slice_group_change_direction_flag)]
#[wire_transient(slice_group_change_rate_minus1)]
#[wire_transient(pic_size_in_map_units_minus1)]
#[wire_transient(slice_group_id)]
#[wire_transient(num_ref_idx_l0_default_active_minus1)]
#[wire_transient(num_ref_idx_l1_default_active_minus1)]
#[wire_transient(weighted_pred_flag)]
#[wire_transient(weighted_bipred_idc)]
#[wire_transient(pic_init_qp_minus26)]
#[wire_transient(pic_init_qs_minus26)]
#[wire_transient(chroma_qp_index_offset)]
#[wire_transient(deblocking_filter_control_present_flag)]
#[wire_transient(constrained_intra_pred_flag)]
#[wire_transient(redundant_pic_cnt_present_flag)]
#[wire_scope(more_data)]
#[wire_transient(transform_8x8_flag)]
#[wire_transient(pic_scaling_matrix_present_flag)]
#[wire_transient(pic_scaling_list_present_flag)]
#[wire_transient(delta_scale)]
#[wire_transient(second_chroma_qp_index_offset)]
struct PpsSchema;

fn ue_u8_cursor<C: BitCursor>(
    cursor: &mut C,
    field: FieldSpec,
    name: &'static str,
) -> Result<u8, H264CodecError> {
    u8::try_from(cursor.ue(field)?)
        .map_err(|_| H264CodecError::SyntaxError(format!("{name} exceeds u8::MAX")))
}

fn se_i8_cursor<C: BitCursor>(
    cursor: &mut C,
    field: FieldSpec,
    name: &'static str,
) -> Result<i8, H264CodecError> {
    i8::try_from(cursor.se(field)?)
        .map_err(|_| H264CodecError::SyntaxError(format!("{name} out of i8 range")))
}

impl SliceGroupMapType0 {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        let mut run_length_minus1 = Vec::with_capacity(num_slice_groups_minus1);
        for _ in 0..num_slice_groups_minus1 {
            run_length_minus1.push(cursor.ue(f.run_length_minus1)?);
        }
        Ok(Self { run_length_minus1 })
    }
}

impl SliceGroupMapType2 {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        let mut items = Vec::with_capacity(num_slice_groups_minus1);
        for _ in 0..num_slice_groups_minus1 {
            items.push(SliceGroupMaptype2Item {
                top_left: cursor.ue(f.top_left)?,
                bottom_right: cursor.ue(f.bottom_right)?,
            });
        }
        Ok(Self { items })
    }
}

impl SliceGroupMapType345 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        Ok(Self {
            slice_group_change_direction_flag: cursor.bit(f.slice_group_change_direction_flag)?,
            slice_group_change_rate_minus1: cursor.ue(f.slice_group_change_rate_minus1)?,
        })
    }
}

impl SliceGroupMapType6 {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        let pic_size_in_map_units_minus1 = cursor.ue(f.pic_size_in_map_units_minus1)?;
        let count = usize::try_from(pic_size_in_map_units_minus1.saturating_add(1))
            .map_err(|_| H264CodecError::SyntaxError("pic_size_in_map_units overflow".into()))?;
        if count > 1_048_576 {
            return Err(H264CodecError::SyntaxError(format!(
                "unreasonable pic_size_in_map_units: {count}"
            )));
        }
        let groups = (num_slice_groups_minus1 as u64).saturating_add(1);
        let bits_cnt = u64::BITS - groups.saturating_sub(1).leading_zeros();
        let mut slice_group_id = Vec::with_capacity(count);
        for _ in 0..count {
            slice_group_id.push(cursor.bits(f.slice_group_id, bits_cnt)?);
        }
        Ok(Self {
            pic_size_in_map_units_minus1,
            bits_cnt,
            slice_group_id,
        })
    }
}

impl SliceGroupMapTypeRelated {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        (num_slice_groups_minus1, slice_group_map_type): (usize, u8),
    ) -> Result<Self, H264CodecError> {
        match slice_group_map_type {
            0 => Ok(Self::Type0(SliceGroupMapType0::decode_bits_with_cursor(
                cursor,
                num_slice_groups_minus1,
            )?)),
            1 => Ok(Self::Type0(SliceGroupMapType0 {
                run_length_minus1: Vec::new(),
            })),
            2 => Ok(Self::Type2(SliceGroupMapType2::decode_bits_with_cursor(
                cursor,
                num_slice_groups_minus1,
            )?)),
            3..=5 => Ok(Self::Type345(SliceGroupMapType345::decode_bits_cursor(
                cursor,
            )?)),
            6 => Ok(Self::Type6(SliceGroupMapType6::decode_bits_with_cursor(
                cursor,
                num_slice_groups_minus1,
            )?)),
            other => Err(H264CodecError::SyntaxError(format!(
                "invalid slice_group_map_type {other} (expected 0..=6)"
            ))),
        }
    }
}

impl NumSliceGroupsMinus1Positive {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        let slice_group_map_type =
            ue_u8_cursor(cursor, f.slice_group_map_type, "slice_group_map_type")?;
        let slice_group_map_type_related = SliceGroupMapTypeRelated::decode_bits_with_cursor(
            cursor,
            (num_slice_groups_minus1, slice_group_map_type),
        )?;
        Ok(Self {
            slice_group_map_type,
            slice_group_map_type_related,
        })
    }
}

impl MoreData {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        chroma_format_idc: ChromaFormatIdc,
    ) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        let transform_8x8_flag = cursor.bit(f.transform_8x8_flag)?;
        let pic_scaling_matrix_present_flag = cursor.bit(f.pic_scaling_matrix_present_flag)?;
        let pic_scaling_matrix = if pic_scaling_matrix_present_flag {
            let extra = if transform_8x8_flag {
                if !matches!(chroma_format_idc, ChromaFormatIdc::Chroma444) {
                    2usize
                } else {
                    6usize
                }
            } else {
                0usize
            };
            let cnt = 6 + extra;
            let mut seq_scaling_list_present_flag = [false; 12];
            let mut use_default_scaling_matrix_4x4_flag = [false; 6];
            let mut scaling_list_4x4 = [ScalingListRaw::<16>::default(); 6];
            let mut use_default_scaling_matrix_8x8_flag = [false; 6];
            let mut scaling_list_8x8 = [ScalingListRaw::<64>::default(); 6];
            for i in 0..cnt {
                seq_scaling_list_present_flag[i] = cursor.bit(f.pic_scaling_list_present_flag)?;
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
        let second_chroma_qp_index_offset = cursor.se(f.second_chroma_qp_index_offset)?;
        Ok(Self {
            transform_8x8_flag,
            pic_scaling_matrix_present_flag,
            pic_scaling_matrix,
            second_chroma_qp_index_offset,
        })
    }
}

impl Pps {
    pub fn decode_bits_with_cursor<C: BitCursor + RbspBitCursor>(
        chroma_format_idc: ChromaFormatIdc,
        cursor: &mut C,
    ) -> Result<Self, H264CodecError> {
        let f = &PpsSchema::F;
        let pic_parameter_set_id =
            ue_u8_cursor(cursor, f.pic_parameter_set_id, "pic_parameter_set_id")?;
        let seq_parameter_set_id =
            ue_u8_cursor(cursor, f.seq_parameter_set_id, "seq_parameter_set_id")?;
        let entropy_coding_mode_flag = cursor.bit(f.entropy_coding_mode_flag)?;
        let bottom_field_pic_order_in_frame_present_flag =
            cursor.bit(f.bottom_field_pic_order_in_frame_present_flag)?;
        let num_slice_groups_minus1 = cursor.ue(f.num_slice_groups_minus1)?;
        if num_slice_groups_minus1 > 7 {
            return Err(H264CodecError::SyntaxError(format!(
                "num_slice_groups_minus1 out of range [0, 7]: {num_slice_groups_minus1}"
            )));
        }
        let num_slice_groups_minus1_positive = if num_slice_groups_minus1 > 0 {
            Some(cursor.scope(f.slice_group, |c| {
                NumSliceGroupsMinus1Positive::decode_bits_with_cursor(
                    c,
                    num_slice_groups_minus1 as usize,
                )
            })?)
        } else {
            None
        };
        let num_ref_idx_10_default_active_minus1 = ue_u8_cursor(
            cursor,
            f.num_ref_idx_l0_default_active_minus1,
            "num_ref_idx_l0_default_active_minus1",
        )?;
        let num_ref_idx_11_default_active_minus1 = ue_u8_cursor(
            cursor,
            f.num_ref_idx_l1_default_active_minus1,
            "num_ref_idx_l1_default_active_minus1",
        )?;
        let weighted_pred_flag = cursor.bit(f.weighted_pred_flag)?;
        let weighted_bipred_idc = cursor.bits(f.weighted_bipred_idc, 2)? as u8;
        let pic_init_qp_minus26 =
            se_i8_cursor(cursor, f.pic_init_qp_minus26, "pic_init_qp_minus26")?;
        let pic_init_qs_minus26 =
            se_i8_cursor(cursor, f.pic_init_qs_minus26, "pic_init_qs_minus26")?;
        let chroma_qp_index_offset =
            se_i8_cursor(cursor, f.chroma_qp_index_offset, "chroma_qp_index_offset")?;
        let deblocking_filter_control_present_flag =
            cursor.bit(f.deblocking_filter_control_present_flag)?;
        let constrained_intra_pred_flag = cursor.bit(f.constrained_intra_pred_flag)?;
        let redundant_pic_cnt_present_flag = cursor.bit(f.redundant_pic_cnt_present_flag)?;
        let more_data = if cursor.more_rbsp_data() {
            Some(cursor.scope(f.more_data, |c| {
                MoreData::decode_bits_with_cursor(c, chroma_format_idc)
            })?)
        } else {
            None
        };
        Ok(Self {
            pic_parameter_set_id,
            seq_parameter_set_id,
            entropy_coding_mode_flag,
            bottom_field_pic_order_in_frame_present_flag,
            num_slice_groups_minus1,
            num_slice_groups_minus1_positive,
            num_ref_idx_10_default_active_minus1,
            num_ref_idx_11_default_active_minus1,
            weighted_pred_flag,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present_flag,
            constrained_intra_pred_flag,
            redundant_pic_cnt_present_flag,
            more_data,
        })
    }
}

impl WireInspectWith<ChromaFormatIdc> for Pps {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &PpsSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        chroma_format_idc: ChromaFormatIdc,
    ) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(PpsSchema::F.rbsp, rem, |c| {
            Self::decode_bits_with_cursor(chroma_format_idc, c)
        })
    }
}

fn ue_u8<R: BitRead + ?Sized>(reader: &mut R, field: &'static str) -> Result<u8, H264CodecError> {
    u8::try_from(reader.read_ue()?)
        .map_err(|_| H264CodecError::SyntaxError(format!("{field} exceeds u8::MAX")))
}

fn se_i8<R: BitRead + ?Sized>(reader: &mut R, field: &'static str) -> Result<i8, H264CodecError> {
    i8::try_from(reader.read_se()?)
        .map_err(|_| H264CodecError::SyntaxError(format!("{field} out of i8 range")))
}

impl BitDecodeWith<usize> for SliceGroupMapType0 {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        let mut run_length_minus1 = Vec::with_capacity(num_slice_groups_minus1);
        for _ in 0..num_slice_groups_minus1 {
            run_length_minus1.push(reader.read_ue()?);
        }
        Ok(Self { run_length_minus1 })
    }
}

impl BitDecodeWith<usize> for SliceGroupMapType2 {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        let mut items = Vec::with_capacity(num_slice_groups_minus1);
        for _ in 0..num_slice_groups_minus1 {
            items.push(SliceGroupMaptype2Item {
                top_left: reader.read_ue()?,
                bottom_right: reader.read_ue()?,
            });
        }
        Ok(Self { items })
    }
}

impl BitDecode for SliceGroupMapType345 {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self {
            slice_group_change_direction_flag: reader.read_bit()?,
            slice_group_change_rate_minus1: reader.read_ue()?,
        })
    }
}

impl BitDecodeWith<usize> for SliceGroupMapType6 {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        let pic_size_in_map_units_minus1 = reader.read_ue()?;
        let count = usize::try_from(pic_size_in_map_units_minus1.saturating_add(1))
            .map_err(|_| H264CodecError::SyntaxError("pic_size_in_map_units overflow".into()))?;
        if count > 1_048_576 {
            return Err(H264CodecError::SyntaxError(format!(
                "unreasonable pic_size_in_map_units: {count}"
            )));
        }
        let groups = (num_slice_groups_minus1 as u64).saturating_add(1);
        let bits_cnt = u64::BITS - groups.saturating_sub(1).leading_zeros();
        let mut slice_group_id = Vec::with_capacity(count);
        for _ in 0..count {
            slice_group_id.push(reader.read_bits(bits_cnt)?);
        }
        Ok(Self {
            pic_size_in_map_units_minus1,
            bits_cnt,
            slice_group_id,
        })
    }
}

impl BitDecodeWith<(usize, u8)> for SliceGroupMapTypeRelated {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        (num_slice_groups_minus1, slice_group_map_type): (usize, u8),
    ) -> Result<Self, Self::Error> {
        match slice_group_map_type {
            0 => Ok(Self::Type0(SliceGroupMapType0::decode_bits_with(
                reader,
                num_slice_groups_minus1,
            )?)),
            1 => {
                // Dispersed slice group map type 1 carries zero additional syntax bits
                Ok(Self::Type0(SliceGroupMapType0 {
                    run_length_minus1: Vec::new(),
                }))
            }
            2 => Ok(Self::Type2(SliceGroupMapType2::decode_bits_with(
                reader,
                num_slice_groups_minus1,
            )?)),
            3..=5 => Ok(Self::Type345(SliceGroupMapType345::decode_bits(reader)?)),
            6 => Ok(Self::Type6(SliceGroupMapType6::decode_bits_with(
                reader,
                num_slice_groups_minus1,
            )?)),
            other => Err(H264CodecError::SyntaxError(format!(
                "invalid slice_group_map_type {other} (expected 0..=6)"
            ))),
        }
    }
}

impl BitDecodeWith<usize> for NumSliceGroupsMinus1Positive {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        let slice_group_map_type = ue_u8(reader, "slice_group_map_type")?;
        let slice_group_map_type_related = SliceGroupMapTypeRelated::decode_bits_with(
            reader,
            (num_slice_groups_minus1, slice_group_map_type),
        )?;
        Ok(Self {
            slice_group_map_type,
            slice_group_map_type_related,
        })
    }
}

impl BitDecodeWith<ChromaFormatIdc> for MoreData {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        chroma_format_idc: ChromaFormatIdc,
    ) -> Result<Self, Self::Error> {
        let transform_8x8_flag = reader.read_bit()?;
        let pic_scaling_matrix_present_flag = reader.read_bit()?;
        let pic_scaling_matrix = if pic_scaling_matrix_present_flag {
            let extra = if transform_8x8_flag {
                if !matches!(chroma_format_idc, ChromaFormatIdc::Chroma444) {
                    2usize
                } else {
                    6usize
                }
            } else {
                0usize
            };
            let cnt = 6 + extra;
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
        let second_chroma_qp_index_offset = reader.read_se()?;
        Ok(Self {
            transform_8x8_flag,
            pic_scaling_matrix_present_flag,
            pic_scaling_matrix,
            second_chroma_qp_index_offset,
        })
    }
}

impl Pps {
    pub fn decode_rbsp(
        chroma_format_idc: ChromaFormatIdc,
        reader: &mut RbspBitReader<'_>,
    ) -> Result<Self, H264CodecError> {
        let pic_parameter_set_id = ue_u8(reader, "pic_parameter_set_id")?;
        let seq_parameter_set_id = ue_u8(reader, "seq_parameter_set_id")?;
        let entropy_coding_mode_flag = reader.read_bit()?;
        let bottom_field_pic_order_in_frame_present_flag = reader.read_bit()?;
        let num_slice_groups_minus1 = reader.read_ue()?;
        if num_slice_groups_minus1 > 7 {
            return Err(H264CodecError::SyntaxError(format!(
                "num_slice_groups_minus1 out of range [0, 7]: {num_slice_groups_minus1}"
            )));
        }
        let num_slice_groups_minus1_positive = if num_slice_groups_minus1 > 0 {
            Some(NumSliceGroupsMinus1Positive::decode_bits_with(
                reader,
                num_slice_groups_minus1 as usize,
            )?)
        } else {
            None
        };
        let num_ref_idx_10_default_active_minus1 =
            ue_u8(reader, "num_ref_idx_l0_default_active_minus1")?;
        let num_ref_idx_11_default_active_minus1 =
            ue_u8(reader, "num_ref_idx_l1_default_active_minus1")?;
        let weighted_pred_flag = reader.read_bit()?;
        let weighted_bipred_idc = reader.read_u8(2)?;
        let pic_init_qp_minus26 = se_i8(reader, "pic_init_qp_minus26")?;
        let pic_init_qs_minus26 = se_i8(reader, "pic_init_qs_minus26")?;
        let chroma_qp_index_offset = se_i8(reader, "chroma_qp_index_offset")?;
        let deblocking_filter_control_present_flag = reader.read_bit()?;
        let constrained_intra_pred_flag = reader.read_bit()?;
        let redundant_pic_cnt_present_flag = reader.read_bit()?;
        let more_data = if reader.more_rbsp_data() {
            Some(MoreData::decode_bits_with(reader, chroma_format_idc)?)
        } else {
            None
        };
        Ok(Self {
            pic_parameter_set_id,
            seq_parameter_set_id,
            entropy_coding_mode_flag,
            bottom_field_pic_order_in_frame_present_flag,
            num_slice_groups_minus1,
            num_slice_groups_minus1_positive,
            num_ref_idx_10_default_active_minus1,
            num_ref_idx_11_default_active_minus1,
            weighted_pred_flag,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present_flag,
            constrained_intra_pred_flag,
            redundant_pic_cnt_present_flag,
            more_data,
        })
    }
}
