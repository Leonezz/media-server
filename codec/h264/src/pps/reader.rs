use wire_codec::{
    BitCursor, BitDecode, BitDecodeWith, BitRead, BitReadCursor, ByteCursor, RbspBitCursor,
    RbspBitReader, StructSchema, WireInspectWith,
};

use crate::{
    errors::H264CodecError,
    reader::{se_i8, ue_u8},
    scaling_list::{ScalingListRaw, SeqScalingMatrix},
    sps::chroma_format_idc::ChromaFormatIdc,
};

use super::{
    MoreData, NumSliceGroupsMinus1Positive, Pps, SliceGroupMapType0, SliceGroupMapType2,
    SliceGroupMapType6, SliceGroupMapType345, SliceGroupMapTypeRelated, SliceGroupMaptype2Item,
};

impl SliceGroupMapType0 {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        // H.264 §7.3.2.2: type 0 signals a run for every group, including
        // the last. Type 2 below instead leaves the final group implicit.
        if num_slice_groups_minus1 > 7 {
            return Err(H264CodecError::SyntaxError("too many slice groups".into()));
        }
        let mut run_length_minus1 = Vec::with_capacity(num_slice_groups_minus1 + 1);
        for i in 0..=num_slice_groups_minus1 {
            run_length_minus1
                .push(cursor.scope_indexed(f.run, i as u32, |c| c.ue(f.run_length_minus1))?);
        }
        Ok(Self { run_length_minus1 })
    }
}

impl SliceGroupMapType2 {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, H264CodecError> {
        let f = &SliceGroupMaptype2Item::F;
        let mut items = Vec::with_capacity(num_slice_groups_minus1);
        for i in 0..num_slice_groups_minus1 {
            items.push(cursor.scope_indexed(Self::F.rectangle, i as u32, |c| {
                let top_left = c.ue(f.top_left)?;
                let bottom_right = c.try_map_ue(f.bottom_right, |b| {
                    (b >= top_left)
                        .then_some(b)
                        .ok_or(H264CodecError::ParameterField {
                            field: "bottom_right",
                        })
                })?;
                Ok::<_, H264CodecError>(SliceGroupMaptype2Item {
                    top_left,
                    bottom_right,
                })
            })?);
        }
        Ok(Self { items })
    }
}

impl SliceGroupMapType345 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &Self::F;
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
        let f = &Self::F;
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
        for i in 0..count {
            slice_group_id.push(cursor.scope_indexed(f.map_unit, i as u32, |c| {
                c.try_map_bits(f.slice_group_id, bits_cnt, |id| {
                    (id < groups)
                        .then_some(id)
                        .ok_or(H264CodecError::ParameterField {
                            field: "slice_group_id",
                        })
                })
            })?);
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
            1 => Ok(Self::Type1),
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
        let f = &Self::F;
        let slice_group_map_type =
            crate::reader::map_ue_u8(cursor, f.slice_group_map_type, |ty| {
                if ty > 6 || (matches!(ty, 3..=5) && num_slice_groups_minus1 != 1) {
                    return Err(H264CodecError::ParameterField {
                        field: "slice_group_map_type",
                    });
                }
                Ok(ty)
            })?;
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
        Self::read_optional_chroma(cursor, Some(chroma_format_idc))
    }

    fn read_optional_chroma<C: BitCursor>(
        cursor: &mut C,
        chroma_format_idc: Option<ChromaFormatIdc>,
    ) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let transform_8x8_flag = cursor.bit(f.transform_8x8_flag)?;
        let pic_scaling_matrix_present_flag = cursor.bit(f.pic_scaling_matrix_present_flag)?;
        let pic_scaling_matrix = if pic_scaling_matrix_present_flag {
            let extra = if transform_8x8_flag {
                let chroma_format_idc = chroma_format_idc.ok_or_else(|| {
                    H264CodecError::SyntaxError(
                        "missing SPS chroma format for PPS scaling lists".into(),
                    )
                })?;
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
        Self::read_optional_chroma(Some(chroma_format_idc), cursor)
    }

    fn read_optional_chroma<C: BitCursor + RbspBitCursor>(
        chroma_format_idc: Option<ChromaFormatIdc>,
        cursor: &mut C,
    ) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let pic_parameter_set_id = ue_u8(cursor, f.pic_parameter_set_id)?;
        let seq_parameter_set_id = ue_u8(cursor, f.seq_parameter_set_id)?;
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
            Some(cursor.scope(f.num_slice_groups_minus1_positive, |c| {
                NumSliceGroupsMinus1Positive::decode_bits_with_cursor(
                    c,
                    num_slice_groups_minus1 as usize,
                )
            })?)
        } else {
            None
        };
        let num_ref_idx_10_default_active_minus1 =
            ue_u8(cursor, f.num_ref_idx_10_default_active_minus1)?;
        let num_ref_idx_11_default_active_minus1 =
            ue_u8(cursor, f.num_ref_idx_11_default_active_minus1)?;
        let weighted_pred_flag = cursor.bit(f.weighted_pred_flag)?;
        let weighted_bipred_idc = cursor.bits(f.weighted_bipred_idc, 2)? as u8;
        let pic_init_qp_minus26 = se_i8(cursor, f.pic_init_qp_minus26)?;
        let pic_init_qs_minus26 = se_i8(cursor, f.pic_init_qs_minus26)?;
        let chroma_qp_index_offset = se_i8(cursor, f.chroma_qp_index_offset)?;
        let deblocking_filter_control_present_flag =
            cursor.bit(f.deblocking_filter_control_present_flag)?;
        let constrained_intra_pred_flag = cursor.bit(f.constrained_intra_pred_flag)?;
        let redundant_pic_cnt_present_flag = cursor.bit(f.redundant_pic_cnt_present_flag)?;
        let more_data = if cursor.more_rbsp_data() {
            Some(cursor.scope(f.more_data, |c| {
                MoreData::read_optional_chroma(c, chroma_format_idc)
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
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        chroma_format_idc: ChromaFormatIdc,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(cursor, Some(chroma_format_idc))
    }
}

impl WireInspectWith<Option<ChromaFormatIdc>> for Pps {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        chroma_format_idc: Option<ChromaFormatIdc>,
    ) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(Self::F.rbsp, rem, |c| {
            let pps = Self::read_optional_chroma(chroma_format_idc, c)?;
            codec_h26x::read_optional_rbsp_trailing_bits(c)?;
            Ok(pps)
        })
    }
}

impl BitDecodeWith<usize> for SliceGroupMapType0 {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), num_slice_groups_minus1)
    }
}

impl BitDecodeWith<usize> for SliceGroupMapType2 {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), num_slice_groups_minus1)
    }
}

impl BitDecode for SliceGroupMapType345 {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecodeWith<usize> for SliceGroupMapType6 {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), num_slice_groups_minus1)
    }
}

impl BitDecodeWith<(usize, u8)> for SliceGroupMapTypeRelated {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        ctx: (usize, u8),
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), ctx)
    }
}

impl BitDecodeWith<usize> for NumSliceGroupsMinus1Positive {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        num_slice_groups_minus1: usize,
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), num_slice_groups_minus1)
    }
}

impl BitDecodeWith<ChromaFormatIdc> for MoreData {
    type Error = H264CodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        chroma_format_idc: ChromaFormatIdc,
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), chroma_format_idc)
    }
}

impl Pps {
    #[inline]
    pub fn decode_rbsp(
        chroma_format_idc: ChromaFormatIdc,
        reader: &mut RbspBitReader<'_>,
    ) -> Result<Self, H264CodecError> {
        Self::decode_bits_with_cursor(chroma_format_idc, reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nalu::NalUnit;

    #[test]
    fn fmo_foreground_rectangles_use_the_active_picture_width() {
        use crate::slice::AvcParameterSets;
        use bytes::Bytes;
        use wire_codec::WireDecode;

        // At six columns the second rectangle starts at 7 (column 1)
        // and ends at 12 (column 0). The endpoints alone fit the picture.
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(&[0x67, 0x42, 0, 0x1e, 0xf6, 0x33, 0xc8])));
        let pps = NalUnit::decode_exact(Bytes::from_static(&[
            0x68, 0xc6, 0xe2, 0x44, 0x0d, 0x48, 0x79,
        ]))
        .unwrap();
        assert!(matches!(
            sets.try_observe(&pps),
            Err(H264CodecError::ParameterField { field: "pps" })
        ));
        assert!(sets.decoder_ebsp(0).is_none());
    }

    #[test]
    fn interleaved_fmo_reads_the_last_run_before_reference_counts() {
        // Three groups, map type 0, run_length_minus1 = [0, 1, 4]. The
        // following L0 count starts at bit 17, immediately after the last run.
        let bytes = [0xc7, 0xa2, 0xbc, 0x3f, 0x20];
        let report = Pps::inspect_slice_with(&bytes, ChromaFormatIdc::Chroma420);
        let pps = report.parsed.unwrap();
        let groups = pps.num_slice_groups_minus1_positive.as_ref().unwrap();
        let SliceGroupMapTypeRelated::Type0(runs) = &groups.slice_group_map_type_related else {
            panic!("expected interleaved slice groups");
        };
        assert_eq!(runs.run_length_minus1, [0, 1, 4]);
        let l0 = report
            .tree
            .find_by_path("num_ref_idx_l0_default_active_minus1")
            .unwrap();
        assert_eq!(l0.span.start.to_wire_bits(), 17);
        assert_eq!(pps.num_ref_idx_10_default_active_minus1, 2);
        assert_eq!(pps.pic_init_qp_minus26, -3);
        assert!(pps.deblocking_filter_control_present_flag);
        assert_eq!(NalUnit::from(&pps).body.as_ref(), &bytes);
    }
}
