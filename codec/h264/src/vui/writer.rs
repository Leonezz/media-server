use wire_codec::{BitEncode, BitWrite};

use crate::errors::H264CodecError;

use super::{
    AspectRatioInfo, AspectRatioInfoExtendedSAR, BitstreamRestriction, ChromaLocInfo,
    ColourDescription, TimingInfo, VideoSignalType, VuiParameters,
    hrd_parameters::{HrdParameters, SchedSel},
};

impl BitEncode for SchedSel {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_ue(self.bit_rate_value_minus1)?;
        writer.write_ue(self.cpb_size_value_minus1)?;
        writer.write_bit(self.cbr_flag);
        Ok(())
    }
}

impl BitEncode for HrdParameters {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if !(1..=32).contains(&self.sched_sels.len()) {
            return Err(H264CodecError::SyntaxError(
                "HRD requires one to 32 CPB schedules".into(),
            ));
        }
        writer.write_ue((self.sched_sels.len() - 1) as u64)?;
        writer.write_bits(4, self.bit_rate_scale as u64)?;
        writer.write_bits(4, self.cpb_size_scale as u64)?;
        for item in &self.sched_sels {
            item.encode_bits(writer)?;
        }
        writer.write_bits(5, self.initial_cpb_removal_delay_length_minus1 as u64)?;
        writer.write_bits(5, self.cpb_removal_delay_length_minus1 as u64)?;
        writer.write_bits(5, self.dpb_output_delay_length_minus1 as u64)?;
        writer.write_bits(5, self.time_offset_length as u64)?;
        Ok(())
    }
}

impl BitEncode for AspectRatioInfoExtendedSAR {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(16, self.sar_width as u64)?;
        writer.write_bits(16, self.sar_height as u64)?;
        Ok(())
    }
}

impl BitEncode for AspectRatioInfo {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let byte: u8 = self.aspect_ratio_idc.into();
        if (byte == u8::from(super::AspectRatioIdc::ExtendedSAR))
            != self.aspect_ratio_info_extended_sar.is_some()
        {
            return Err(H264CodecError::SyntaxError(
                "aspect_ratio_idc and extended SAR disagree".into(),
            ));
        }
        writer.write_bits(8, byte as u64)?;
        if let Some(sar) = &self.aspect_ratio_info_extended_sar {
            sar.encode_bits(writer)?;
        }
        Ok(())
    }
}

impl BitEncode for ColourDescription {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(8, self.colour_primaries as u64)?;
        writer.write_bits(8, self.transfer_characteristics as u64)?;
        writer.write_bits(8, self.matrix_coefficients as u64)?;
        Ok(())
    }
}

impl BitEncode for VideoSignalType {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let byte: u8 = self.video_format.into();
        writer.write_bits(3, byte as u64)?;
        writer.write_bit(self.video_full_range_flag);
        if let Some(desc) = &self.colour_description {
            writer.write_bit(true);
            desc.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        Ok(())
    }
}

impl BitEncode for ChromaLocInfo {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_ue(self.chroma_sample_loc_type_top_field as u64)?;
        writer.write_ue(self.chroma_sample_loc_type_bottom_field as u64)?;
        Ok(())
    }
}

impl BitEncode for TimingInfo {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(32, self.num_units_in_tick as u64)?;
        writer.write_bits(32, self.time_scale as u64)?;
        writer.write_bit(self.fixed_frame_rate_flag);
        Ok(())
    }
}

impl BitEncode for BitstreamRestriction {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.motion_vectors_over_pic_boundaries_flag);
        writer.write_ue(self.max_bytes_per_pic_denom as u64)?;
        writer.write_ue(self.max_bits_per_mb_denom as u64)?;
        writer.write_ue(self.log2_max_mv_length_horizontal as u64)?;
        writer.write_ue(self.log2_max_mv_length_vertical as u64)?;
        writer.write_ue(self.max_num_reorder_frames)?;
        writer.write_ue(self.max_dec_frame_buffering)?;
        Ok(())
    }
}

impl BitEncode for VuiParameters {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let has_hrd = self.nal_hrd_parameters.is_some() || self.vcl_hrd_parameters.is_some();
        if has_hrd != self.low_delay_hrd_flag.is_some() {
            return Err(H264CodecError::SyntaxError(
                "low_delay_hrd_flag requires HRD parameters and must be present with them".into(),
            ));
        }
        if let Some(aspect_ratio_info) = &self.aspect_ratio_info {
            writer.write_bit(true);
            aspect_ratio_info.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(overscan) = self.overscan_appropriate_flag {
            writer.write_bit(true);
            writer.write_bit(overscan);
        } else {
            writer.write_bit(false);
        }
        if let Some(video_signal) = &self.video_signal_type {
            writer.write_bit(true);
            video_signal.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(chroma_loc_info) = &self.chroma_loc_info {
            writer.write_bit(true);
            chroma_loc_info.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(timing_info) = &self.timing_info {
            writer.write_bit(true);
            timing_info.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(nal_hrd) = &self.nal_hrd_parameters {
            writer.write_bit(true);
            nal_hrd.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(vcl_hrd) = &self.vcl_hrd_parameters {
            writer.write_bit(true);
            vcl_hrd.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(low_delay_hrd) = self.low_delay_hrd_flag {
            writer.write_bit(low_delay_hrd);
        }
        writer.write_bit(self.pic_struct_present_flag);
        if let Some(bitstream_restriction) = &self.bitstream_restriction {
            writer.write_bit(true);
            bitstream_restriction.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        Ok(())
    }
}
