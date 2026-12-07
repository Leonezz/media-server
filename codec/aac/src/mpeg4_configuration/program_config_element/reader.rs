use wire_codec::{BitDecode, BitRead};

use crate::{
    errors::AACCodecError,
    mpeg4_configuration::audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex,
};

use super::{ChannelElement, MatrixMixdownIdx, ObjectType, ProgramConfigElement, ValidCCElement};

impl BitDecode for MatrixMixdownIdx {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let matrix_mixdown_idx = reader.read_u8(2)?;
        let pseudo_surround_enable = reader.read_bit()?;
        Ok(Self {
            matrix_mixdown_idx,
            pseudo_surround_enable,
        })
    }
}

impl BitDecode for ChannelElement {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let is_cpe = reader.read_bit()?;
        let tag_select = reader.read_u8(4)?;
        Ok(Self { is_cpe, tag_select })
    }
}

impl BitDecode for ValidCCElement {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let is_ind_sw = reader.read_bit()?;
        let tag_select = reader.read_u8(4)?;
        Ok(Self {
            is_ind_sw,
            tag_select,
        })
    }
}

impl BitDecode for ProgramConfigElement {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let element_instance_tag = reader.read_u8(4)?;
        let object_type: ObjectType = reader.read_u8(2)?.try_into()?;
        let sampling_frequency_index: SamplingFrequencyIndex = reader.read_u8(4)?.try_into()?;
        let num_front_channel_elements = reader.read_u8(4)?;
        let num_side_channel_elements = reader.read_u8(4)?;
        let num_back_channel_elements = reader.read_u8(4)?;
        let num_lfe_channel_elements = reader.read_u8(2)?;
        let num_assoc_data_elements = reader.read_u8(3)?;
        let num_valid_cc_elements = reader.read_u8(4)?;
        let mono_mixdown_present = reader.read_bit()?;
        let mono_mixdown_element_number = if mono_mixdown_present {
            Some(reader.read_u8(4)?)
        } else {
            None
        };
        let stereo_mixdown_present = reader.read_bit()?;
        let stereo_mixdown_element_number = if stereo_mixdown_present {
            Some(reader.read_u8(4)?)
        } else {
            None
        };
        let matrix_mixdown_idx_present = reader.read_bit()?;
        let matrix_mix_down_idx = if matrix_mixdown_idx_present {
            Some(MatrixMixdownIdx::decode_bits(reader)?)
        } else {
            None
        };

        let mut front_channel_elements = Vec::with_capacity(num_front_channel_elements as usize);
        for _ in 0..num_front_channel_elements {
            front_channel_elements.push(ChannelElement::decode_bits(reader)?);
        }
        let mut side_channel_elements = Vec::with_capacity(num_side_channel_elements as usize);
        for _ in 0..num_side_channel_elements {
            side_channel_elements.push(ChannelElement::decode_bits(reader)?);
        }
        let mut back_channel_elements = Vec::with_capacity(num_back_channel_elements as usize);
        for _ in 0..num_back_channel_elements {
            back_channel_elements.push(ChannelElement::decode_bits(reader)?);
        }

        let mut lfe_element_tag_select = Vec::with_capacity(num_lfe_channel_elements as usize);
        for _ in 0..num_lfe_channel_elements {
            lfe_element_tag_select.push(reader.read_u8(4)?);
        }
        let mut assoc_data_element_tag_select =
            Vec::with_capacity(num_assoc_data_elements as usize);
        for _ in 0..num_assoc_data_elements {
            assoc_data_element_tag_select.push(reader.read_u8(4)?);
        }

        let mut valid_cc_elements = Vec::with_capacity(num_valid_cc_elements as usize);
        for _ in 0..num_valid_cc_elements {
            valid_cc_elements.push(ValidCCElement::decode_bits(reader)?);
        }

        reader.byte_align();
        let comment_field_bytes = reader.read_u8(8)?;
        let comment_field_data = reader.read_bytes_vec(comment_field_bytes as usize)?;
        Ok(Self {
            element_instance_tag,
            object_type,
            sampling_frequency_index,
            num_front_channel_elements,
            num_side_channel_elements,
            num_back_channel_elements,
            num_lfe_channel_elements,
            num_assoc_data_elements,
            num_valid_cc_elements,
            mono_mixdown_present,
            mono_mixdown_element_number,
            stereo_mixdown_present,
            stereo_mixdown_element_number,
            matrix_mixdown_idx_present,
            matrix_mix_down_idx,
            front_channel_elements,
            side_channel_elements,
            back_channel_elements,
            lfe_element_tag_select,
            assoc_data_element_tag_select,
            valid_cc_elements,
            comment_field_bytes,
            comment_field_data,
        })
    }
}
