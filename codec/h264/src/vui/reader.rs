use wire_codec::{
    BitCursor, BitDecode, BitRead, ByteCursor, FieldSpec, StructSchema, WireInspect, WireSchema,
};

use crate::errors::H264CodecError;

use super::{
    AspectRatioIdc, AspectRatioInfo, AspectRatioInfoExtendedSAR, BitstreamRestriction,
    ChromaLocInfo, ColourDescription, TimingInfo, VideoFormat, VideoSignalType, VuiParameters,
    hrd_parameters::{HrdParameters, SchedSel},
};

#[derive(WireSchema)]
#[wire(name = "h264_vui_parameters")]
#[wire_transient(rbsp)]
#[wire_transient(aspect_ratio_info_present_flag)]
#[wire_scope(aspect_ratio_info)]
#[wire_transient(aspect_ratio_idc)]
#[wire_scope(extended_sar)]
#[wire_transient(sar_width)]
#[wire_transient(sar_height)]
#[wire_transient(overscan_info_present_flag)]
#[wire_transient(overscan_appropriate_flag)]
#[wire_transient(video_signal_type_present_flag)]
#[wire_scope(video_signal_type)]
#[wire_transient(video_format)]
#[wire_transient(video_full_range_flag)]
#[wire_transient(colour_description_present_flag)]
#[wire_scope(colour_description)]
#[wire_transient(colour_primaries)]
#[wire_transient(transfer_characteristics)]
#[wire_transient(matrix_coefficients)]
#[wire_transient(chroma_loc_info_present_flag)]
#[wire_scope(chroma_loc_info)]
#[wire_transient(chroma_sample_loc_type_top_field)]
#[wire_transient(chroma_sample_loc_type_bottom_field)]
#[wire_transient(timing_info_present_flag)]
#[wire_scope(timing_info)]
#[wire_transient(num_units_in_tick)]
#[wire_transient(time_scale)]
#[wire_transient(fixed_frame_rate_flag)]
#[wire_transient(nal_hrd_parameters_present_flag)]
#[wire_scope(nal_hrd_parameters)]
#[wire_transient(vcl_hrd_parameters_present_flag)]
#[wire_scope(vcl_hrd_parameters)]
#[wire_transient(low_delay_hrd_flag)]
#[wire_transient(pic_struct_present_flag)]
#[wire_transient(bitstream_restriction_flag)]
#[wire_scope(bitstream_restriction)]
#[wire_transient(motion_vectors_over_pic_boundaries_flag)]
#[wire_transient(max_bytes_per_pic_denom)]
#[wire_transient(max_bits_per_mb_denom)]
#[wire_transient(log2_max_mv_length_horizontal)]
#[wire_transient(log2_max_mv_length_vertical)]
#[wire_transient(max_num_reorder_frames)]
#[wire_transient(max_dec_frame_buffering)]
struct VuiParametersSchema;

#[derive(WireSchema)]
#[wire(name = "h264_hrd_parameters")]
#[wire_transient(rbsp)]
#[wire_transient(cpb_cnt_minus1)]
#[wire_transient(bit_rate_scale)]
#[wire_transient(cpb_size_scale)]
#[wire_scope(sched_sel)]
#[wire_transient(bit_rate_value_minus1)]
#[wire_transient(cpb_size_value_minus1)]
#[wire_transient(cbr_flag)]
#[wire_transient(initial_cpb_removal_delay_length_minus1)]
#[wire_transient(cpb_removal_delay_length_minus1)]
#[wire_transient(dpb_output_delay_length_minus1)]
#[wire_transient(time_offset_length)]
struct HrdParametersSchema;

fn ue_u8_cursor<C: BitCursor>(
    cursor: &mut C,
    field: FieldSpec,
    name: &'static str,
) -> Result<u8, H264CodecError> {
    u8::try_from(cursor.ue(field)?)
        .map_err(|_| H264CodecError::SyntaxError(format!("{name} exceeds u8::MAX")))
}

impl SchedSel {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &HrdParametersSchema::F;
        let bit_rate_value_minus1 = cursor.ue(f.bit_rate_value_minus1)?;
        let cpb_size_value_minus1 = cursor.ue(f.cpb_size_value_minus1)?;
        let cbr_flag = cursor.bit(f.cbr_flag)?;
        Ok(Self {
            bit_rate_value_minus1,
            cpb_size_value_minus1,
            cbr_flag,
        })
    }
}

impl HrdParameters {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &HrdParametersSchema::F;
        let cpb_cnt_minus1 = ue_u8_cursor(cursor, f.cpb_cnt_minus1, "cpb_cnt_minus1")?;
        if cpb_cnt_minus1 > 31 {
            return Err(H264CodecError::SyntaxError(format!(
                "cpb_cnt_minus1 out of range [0, 31]: {cpb_cnt_minus1}"
            )));
        }
        let bit_rate_scale = cursor.bits(f.bit_rate_scale, 4)? as u8;
        let cpb_size_scale = cursor.bits(f.cpb_size_scale, 4)? as u8;
        let mut sched_sels = Vec::with_capacity((cpb_cnt_minus1 as usize) + 1);
        for i in 0..=cpb_cnt_minus1 {
            sched_sels.push(cursor.scope_indexed(
                f.sched_sel,
                i as u32,
                SchedSel::decode_bits_cursor,
            )?);
        }
        let initial_cpb_removal_delay_length_minus1 =
            cursor.bits(f.initial_cpb_removal_delay_length_minus1, 5)? as u8;
        let cpb_removal_delay_length_minus1 =
            cursor.bits(f.cpb_removal_delay_length_minus1, 5)? as u8;
        let dpb_output_delay_length_minus1 =
            cursor.bits(f.dpb_output_delay_length_minus1, 5)? as u8;
        let time_offset_length = cursor.bits(f.time_offset_length, 5)? as u8;
        Ok(Self {
            cpb_cnt_minus1,
            bit_rate_scale,
            cpb_size_scale,
            sched_sels,
            initial_cpb_removal_delay_length_minus1,
            cpb_removal_delay_length_minus1,
            dpb_output_delay_length_minus1,
            time_offset_length,
        })
    }
}

impl WireInspect for HrdParameters {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &HrdParametersSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(HrdParametersSchema::F.rbsp, rem, Self::decode_bits_cursor)
    }
}

impl AspectRatioInfoExtendedSAR {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        let sar_width = cursor.bits(f.sar_width, 16)? as u16;
        let sar_height = cursor.bits(f.sar_height, 16)? as u16;
        Ok(Self {
            sar_width,
            sar_height,
        })
    }
}

impl AspectRatioInfo {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        let aspect_ratio_idc = AspectRatioIdc::from(cursor.bits(f.aspect_ratio_idc, 8)? as u8);
        let aspect_ratio_info_extended_sar =
            if matches!(aspect_ratio_idc, AspectRatioIdc::ExtendedSAR) {
                Some(cursor.scope(
                    f.extended_sar,
                    AspectRatioInfoExtendedSAR::decode_bits_cursor,
                )?)
            } else {
                None
            };
        Ok(Self {
            aspect_ratio_idc,
            aspect_ratio_info_extended_sar,
        })
    }
}

impl ColourDescription {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        Ok(Self {
            colour_primaries: cursor.bits(f.colour_primaries, 8)? as u8,
            transfer_characteristics: cursor.bits(f.transfer_characteristics, 8)? as u8,
            matrix_coefficients: cursor.bits(f.matrix_coefficients, 8)? as u8,
        })
    }
}

impl VideoSignalType {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        let video_format: VideoFormat = (cursor.bits(f.video_format, 3)? as u8).try_into()?;
        let video_full_range_flag = cursor.bit(f.video_full_range_flag)?;
        let colour_description_present_flag = cursor.bit(f.colour_description_present_flag)?;
        let colour_description = if colour_description_present_flag {
            Some(cursor.scope(f.colour_description, ColourDescription::decode_bits_cursor)?)
        } else {
            None
        };
        Ok(Self {
            video_format,
            video_full_range_flag,
            colour_description_present_flag,
            colour_description,
        })
    }
}

impl ChromaLocInfo {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        Ok(Self {
            chroma_sample_loc_type_top_field: ue_u8_cursor(
                cursor,
                f.chroma_sample_loc_type_top_field,
                "chroma_sample_loc_type_top_field",
            )?,
            chroma_sample_loc_type_bottom_field: ue_u8_cursor(
                cursor,
                f.chroma_sample_loc_type_bottom_field,
                "chroma_sample_loc_type_bottom_field",
            )?,
        })
    }
}

impl TimingInfo {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        Ok(Self {
            num_units_in_tick: cursor.bits(f.num_units_in_tick, 32)? as u32,
            time_scale: cursor.bits(f.time_scale, 32)? as u32,
            fixed_frame_rate_flag: cursor.bit(f.fixed_frame_rate_flag)?,
        })
    }
}

impl BitstreamRestriction {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        Ok(Self {
            motion_vectors_over_pic_boundaries_flag: cursor
                .bit(f.motion_vectors_over_pic_boundaries_flag)?,
            max_bytes_per_pic_denom: ue_u8_cursor(
                cursor,
                f.max_bytes_per_pic_denom,
                "max_bytes_per_pic_denom",
            )?,
            max_bits_per_mb_denom: ue_u8_cursor(
                cursor,
                f.max_bits_per_mb_denom,
                "max_bits_per_mb_denom",
            )?,
            log2_max_mv_length_horizontal: ue_u8_cursor(
                cursor,
                f.log2_max_mv_length_horizontal,
                "log2_max_mv_length_horizontal",
            )?,
            log2_max_mv_length_vertical: ue_u8_cursor(
                cursor,
                f.log2_max_mv_length_vertical,
                "log2_max_mv_length_vertical",
            )?,
            max_num_reorder_frames: cursor.ue(f.max_num_reorder_frames)?,
            max_dec_frame_buffering: cursor.ue(f.max_dec_frame_buffering)?,
        })
    }
}

impl VuiParameters {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &VuiParametersSchema::F;
        let aspect_ratio_info_present_flag = cursor.bit(f.aspect_ratio_info_present_flag)?;
        let aspect_ratio_info = if aspect_ratio_info_present_flag {
            Some(cursor.scope(f.aspect_ratio_info, AspectRatioInfo::decode_bits_cursor)?)
        } else {
            None
        };
        let overscan_info_present_flag = cursor.bit(f.overscan_info_present_flag)?;
        let overscan_appropriate_flag = if overscan_info_present_flag {
            Some(cursor.bit(f.overscan_appropriate_flag)?)
        } else {
            None
        };
        let video_signal_type_present_flag = cursor.bit(f.video_signal_type_present_flag)?;
        let video_signal_type = if video_signal_type_present_flag {
            Some(cursor.scope(f.video_signal_type, VideoSignalType::decode_bits_cursor)?)
        } else {
            None
        };
        let chroma_loc_info_present_flag = cursor.bit(f.chroma_loc_info_present_flag)?;
        let chroma_loc_info = if chroma_loc_info_present_flag {
            Some(cursor.scope(f.chroma_loc_info, ChromaLocInfo::decode_bits_cursor)?)
        } else {
            None
        };
        let timing_info_present_flag = cursor.bit(f.timing_info_present_flag)?;
        let timing_info = if timing_info_present_flag {
            Some(cursor.scope(f.timing_info, TimingInfo::decode_bits_cursor)?)
        } else {
            None
        };
        let nal_hrd_parameters_present_flag = cursor.bit(f.nal_hrd_parameters_present_flag)?;
        let nal_hrd_parameters = if nal_hrd_parameters_present_flag {
            Some(cursor.scope(f.nal_hrd_parameters, HrdParameters::decode_bits_cursor)?)
        } else {
            None
        };
        let vcl_hrd_parameters_present_flag = cursor.bit(f.vcl_hrd_parameters_present_flag)?;
        let vcl_hrd_parameters = if vcl_hrd_parameters_present_flag {
            Some(cursor.scope(f.vcl_hrd_parameters, HrdParameters::decode_bits_cursor)?)
        } else {
            None
        };
        let low_delay_hrd_flag =
            if nal_hrd_parameters_present_flag || vcl_hrd_parameters_present_flag {
                Some(cursor.bit(f.low_delay_hrd_flag)?)
            } else {
                None
            };
        let pic_struct_present_flag = cursor.bit(f.pic_struct_present_flag)?;
        let bitstream_restriction_flag = cursor.bit(f.bitstream_restriction_flag)?;
        let bitstream_restriction = if bitstream_restriction_flag {
            Some(cursor.scope(
                f.bitstream_restriction,
                BitstreamRestriction::decode_bits_cursor,
            )?)
        } else {
            None
        };
        Ok(Self {
            aspect_ratio_info_present_flag,
            aspect_ratio_info,
            overscan_info_present_flag,
            overscan_appropriate_flag,
            video_signal_type_present_flag,
            video_signal_type,
            chroma_loc_info_present_flag,
            chroma_loc_info,
            timing_info_present_flag,
            timing_info,
            nal_hrd_parameters_present_flag,
            nal_hrd_parameters,
            vcl_hrd_parameters_present_flag,
            vcl_hrd_parameters,
            low_delay_hrd_flag,
            pic_struct_present_flag,
            bitstream_restriction_flag,
            bitstream_restriction,
        })
    }
}

impl WireInspect for VuiParameters {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &VuiParametersSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(VuiParametersSchema::F.rbsp, rem, Self::decode_bits_cursor)
    }
}

fn ue_u8<R: BitRead + ?Sized>(reader: &mut R, field: &'static str) -> Result<u8, H264CodecError> {
    u8::try_from(reader.read_ue()?)
        .map_err(|_| H264CodecError::SyntaxError(format!("{field} exceeds u8::MAX")))
}

impl BitDecode for SchedSel {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let bit_rate_value_minus1 = reader.read_ue()?;
        let cpb_size_value_minus1 = reader.read_ue()?;
        let cbr_flag = reader.read_bit()?;
        Ok(Self {
            bit_rate_value_minus1,
            cpb_size_value_minus1,
            cbr_flag,
        })
    }
}

impl BitDecode for HrdParameters {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let cpb_cnt_minus1 = ue_u8(reader, "cpb_cnt_minus1")?;
        if cpb_cnt_minus1 > 31 {
            return Err(H264CodecError::SyntaxError(format!(
                "cpb_cnt_minus1 out of range [0, 31]: {cpb_cnt_minus1}"
            )));
        }
        let bit_rate_scale = reader.read_u8(4)?;
        let cpb_size_scale = reader.read_u8(4)?;
        let mut sched_sels = Vec::with_capacity((cpb_cnt_minus1 as usize) + 1);
        for _ in 0..=cpb_cnt_minus1 {
            sched_sels.push(SchedSel::decode_bits(reader)?);
        }
        let initial_cpb_removal_delay_length_minus1 = reader.read_u8(5)?;
        let cpb_removal_delay_length_minus1 = reader.read_u8(5)?;
        let dpb_output_delay_length_minus1 = reader.read_u8(5)?;
        let time_offset_length = reader.read_u8(5)?;
        Ok(Self {
            cpb_cnt_minus1,
            bit_rate_scale,
            cpb_size_scale,
            sched_sels,
            initial_cpb_removal_delay_length_minus1,
            cpb_removal_delay_length_minus1,
            dpb_output_delay_length_minus1,
            time_offset_length,
        })
    }
}

impl BitDecode for AspectRatioInfoExtendedSAR {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let sar_width = reader.read_u16(16)?;
        let sar_height = reader.read_u16(16)?;
        Ok(Self {
            sar_width,
            sar_height,
        })
    }
}

impl BitDecode for AspectRatioInfo {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let aspect_ratio_idc = AspectRatioIdc::from(reader.read_u8(8)?);
        let aspect_ratio_info_extended_sar =
            if matches!(aspect_ratio_idc, AspectRatioIdc::ExtendedSAR) {
                Some(AspectRatioInfoExtendedSAR::decode_bits(reader)?)
            } else {
                None
            };
        Ok(Self {
            aspect_ratio_idc,
            aspect_ratio_info_extended_sar,
        })
    }
}

impl BitDecode for ColourDescription {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self {
            colour_primaries: reader.read_u8(8)?,
            transfer_characteristics: reader.read_u8(8)?,
            matrix_coefficients: reader.read_u8(8)?,
        })
    }
}

impl BitDecode for VideoSignalType {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let video_format: VideoFormat = reader.read_u8(3)?.try_into()?;
        let video_full_range_flag = reader.read_bit()?;
        let colour_description_present_flag = reader.read_bit()?;
        let colour_description = if colour_description_present_flag {
            Some(ColourDescription::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            video_format,
            video_full_range_flag,
            colour_description_present_flag,
            colour_description,
        })
    }
}

impl BitDecode for ChromaLocInfo {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self {
            chroma_sample_loc_type_top_field: ue_u8(reader, "chroma_sample_loc_type_top_field")?,
            chroma_sample_loc_type_bottom_field: ue_u8(
                reader,
                "chroma_sample_loc_type_bottom_field",
            )?,
        })
    }
}

impl BitDecode for TimingInfo {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self {
            num_units_in_tick: reader.read_u32(32)?,
            time_scale: reader.read_u32(32)?,
            fixed_frame_rate_flag: reader.read_bit()?,
        })
    }
}

impl BitDecode for BitstreamRestriction {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self {
            motion_vectors_over_pic_boundaries_flag: reader.read_bit()?,
            max_bytes_per_pic_denom: ue_u8(reader, "max_bytes_per_pic_denom")?,
            max_bits_per_mb_denom: ue_u8(reader, "max_bits_per_mb_denom")?,
            log2_max_mv_length_horizontal: ue_u8(reader, "log2_max_mv_length_horizontal")?,
            log2_max_mv_length_vertical: ue_u8(reader, "log2_max_mv_length_vertical")?,
            max_num_reorder_frames: reader.read_ue()?,
            max_dec_frame_buffering: reader.read_ue()?,
        })
    }
}

impl BitDecode for VuiParameters {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let aspect_ratio_info_present_flag = reader.read_bit()?;
        let aspect_ratio_info = if aspect_ratio_info_present_flag {
            Some(AspectRatioInfo::decode_bits(reader)?)
        } else {
            None
        };
        let overscan_info_present_flag = reader.read_bit()?;
        let overscan_appropriate_flag = if overscan_info_present_flag {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let video_signal_type_present_flag = reader.read_bit()?;
        let video_signal_type = if video_signal_type_present_flag {
            Some(VideoSignalType::decode_bits(reader)?)
        } else {
            None
        };
        let chroma_loc_info_present_flag = reader.read_bit()?;
        let chroma_loc_info = if chroma_loc_info_present_flag {
            Some(ChromaLocInfo::decode_bits(reader)?)
        } else {
            None
        };
        let timing_info_present_flag = reader.read_bit()?;
        let timing_info = if timing_info_present_flag {
            Some(TimingInfo::decode_bits(reader)?)
        } else {
            None
        };
        let nal_hrd_parameters_present_flag = reader.read_bit()?;
        let nal_hrd_parameters = if nal_hrd_parameters_present_flag {
            Some(HrdParameters::decode_bits(reader)?)
        } else {
            None
        };
        let vcl_hrd_parameters_present_flag = reader.read_bit()?;
        let vcl_hrd_parameters = if vcl_hrd_parameters_present_flag {
            Some(HrdParameters::decode_bits(reader)?)
        } else {
            None
        };
        let low_delay_hrd_flag =
            if nal_hrd_parameters_present_flag || vcl_hrd_parameters_present_flag {
                Some(reader.read_bit()?)
            } else {
                None
            };
        let pic_struct_present_flag = reader.read_bit()?;
        let bitstream_restriction_flag = reader.read_bit()?;
        let bitstream_restriction = if bitstream_restriction_flag {
            Some(BitstreamRestriction::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            aspect_ratio_info_present_flag,
            aspect_ratio_info,
            overscan_info_present_flag,
            overscan_appropriate_flag,
            video_signal_type_present_flag,
            video_signal_type,
            chroma_loc_info_present_flag,
            chroma_loc_info,
            timing_info_present_flag,
            timing_info,
            nal_hrd_parameters_present_flag,
            nal_hrd_parameters,
            vcl_hrd_parameters_present_flag,
            vcl_hrd_parameters,
            low_delay_hrd_flag,
            pic_struct_present_flag,
            bitstream_restriction_flag,
            bitstream_restriction,
        })
    }
}
