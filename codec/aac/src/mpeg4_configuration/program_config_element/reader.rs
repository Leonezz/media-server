use wire_codec::{BitCursor, BitDecode, BitRead, BitReadCursor};

use crate::{
    errors::AACCodecError, mpeg4_configuration::AacVersion,
    mpeg4_configuration::audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex,
};

use super::{ChannelElement, MatrixMixdownIdx, ObjectType, ProgramConfigElement, ValidCCElement};

impl BitDecode for MatrixMixdownIdx {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl MatrixMixdownIdx {
    pub(crate) fn decode_bits_cursor(b: &mut impl BitCursor) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let matrix_mixdown_idx = b.u8_bits(f.matrix_mixdown_idx, 2)?;
        let pseudo_surround_enable = b.bit(f.pseudo_surround_enable)?;
        Ok(Self {
            matrix_mixdown_idx,
            pseudo_surround_enable,
        })
    }
}

impl BitDecode for ChannelElement {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl ChannelElement {
    pub(crate) fn decode_bits_cursor(b: &mut impl BitCursor) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let is_cpe = b.bit(f.is_cpe)?;
        let tag_select = b.u8_bits(f.tag_select, 4)?;
        Ok(Self { is_cpe, tag_select })
    }
}

impl BitDecode for ValidCCElement {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader), None)
    }
}

impl ValidCCElement {
    fn decode_bits_cursor(
        b: &mut impl BitCursor,
        profile: Option<ObjectType>,
    ) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let is_ind_sw = b.bit(f.is_ind_sw)?;
        if let Some(profile) = profile {
            profile
                .check_coupling(is_ind_sw)
                .map_err(|e| b.field_error(f.is_ind_sw, e))?;
        }
        let tag_select = b.u8_bits(f.tag_select, 4)?;
        Ok(Self {
            is_ind_sw,
            tag_select,
        })
    }
}

impl BitDecode for ProgramConfigElement {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl ProgramConfigElement {
    pub(crate) fn decode_bits_cursor(b: &mut impl BitCursor) -> Result<Self, AACCodecError> {
        Self::decode_for(b, AacVersion::Mpeg4)
    }

    pub(crate) fn decode_for(
        b: &mut impl BitCursor,
        version: AacVersion,
    ) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let element_instance_tag = b.u8_bits(f.element_instance_tag, 4)?;
        let object_type = b.try_map_bits(f.object_type, 2, |code| {
            ObjectType::from_profile(code as u8, version)
        })?;
        let sampling_frequency_index: SamplingFrequencyIndex =
            b.u8_bits(f.sampling_frequency_index, 4)?.try_into()?;
        let num_front_channel_elements = b.u8_bits(f.num_front_channel_elements, 4)?;
        let num_side_channel_elements = b.u8_bits(f.num_side_channel_elements, 4)?;
        let num_back_channel_elements = b.u8_bits(f.num_back_channel_elements, 4)?;
        let num_lfe_channel_elements = b.u8_bits(f.num_lfe_channel_elements, 2)?;
        let num_assoc_data_elements = b.u8_bits(f.num_assoc_data_elements, 3)?;
        let num_valid_cc_elements = b.u8_bits(f.num_valid_cc_elements, 4)?;
        // ISO/IEC 13818-7 §7.1.3. Check each declaration while the
        // cursor still points at the field, before reading its payload.
        let restricted = version == AacVersion::Mpeg2 && object_type == ObjectType::AACSSR;
        if restricted && num_valid_cc_elements != 0 {
            return Err(b.field_error(
                f.num_valid_cc_elements,
                AACCodecError::InvalidSyntax("coupling channels in MPEG-2 AAC SSR"),
            ));
        }
        let mono_mixdown_present = b.bit(f.mono_mixdown_present)?;
        if restricted && mono_mixdown_present {
            return Err(b.field_error(
                f.mono_mixdown_present,
                AACCodecError::InvalidSyntax("mono mixdown in MPEG-2 AAC SSR"),
            ));
        }
        let mono_mixdown_element_number = if mono_mixdown_present {
            Some(b.u8_bits(f.mono_mixdown_element_number, 4)?)
        } else {
            None
        };
        let stereo_mixdown_present = b.bit(f.stereo_mixdown_present)?;
        if restricted && stereo_mixdown_present {
            return Err(b.field_error(
                f.stereo_mixdown_present,
                AACCodecError::InvalidSyntax("stereo mixdown in MPEG-2 AAC SSR"),
            ));
        }
        let stereo_mixdown_element_number = if stereo_mixdown_present {
            Some(b.u8_bits(f.stereo_mixdown_element_number, 4)?)
        } else {
            None
        };
        let matrix_mixdown_idx_present = b.bit(f.matrix_mixdown_idx_present)?;
        let matrix_mix_down_idx = if matrix_mixdown_idx_present {
            Some(b.scope(f.matrix_mix_down_idx, MatrixMixdownIdx::decode_bits_cursor)?)
        } else {
            None
        };

        let front_channel_elements = (0..u32::from(num_front_channel_elements))
            .map(|i| {
                b.scope_indexed(
                    f.front_channel_elements,
                    i,
                    ChannelElement::decode_bits_cursor,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let side_channel_elements = (0..u32::from(num_side_channel_elements))
            .map(|i| {
                b.scope_indexed(
                    f.side_channel_elements,
                    i,
                    ChannelElement::decode_bits_cursor,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let back_channel_elements = (0..u32::from(num_back_channel_elements))
            .map(|i| {
                b.scope_indexed(
                    f.back_channel_elements,
                    i,
                    ChannelElement::decode_bits_cursor,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let lfe_element_tag_select = (0..u32::from(num_lfe_channel_elements))
            .map(|i| b.scope_indexed(f.lfe_element_tag_select, i, |b| b.u8_bits(f.tag_select, 4)))
            .collect::<Result<Vec<_>, _>>()?;
        let assoc_data_element_tag_select = (0..u32::from(num_assoc_data_elements))
            .map(|i| {
                b.scope_indexed(f.assoc_data_element_tag_select, i, |b| {
                    b.u8_bits(f.tag_select, 4)
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let valid_cc_elements = (0..u32::from(num_valid_cc_elements))
            .map(|i| {
                b.scope_indexed(f.valid_cc_elements, i, |b| {
                    ValidCCElement::decode_bits_cursor(b, Some(object_type))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        b.align_byte(f.byte_alignment);
        let comment_field_bytes = b.u8_bits(f.comment_field_bytes, 8)?;
        let comment_field_data = (0..u32::from(comment_field_bytes))
            .map(|i| b.scope_indexed(f.comment_field_data, i, |b| b.u8_bits(f.comment_byte, 8)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            element_instance_tag,
            object_type,
            sampling_frequency_index,
            mono_mixdown_element_number,
            stereo_mixdown_element_number,
            matrix_mix_down_idx,
            front_channel_elements,
            side_channel_elements,
            back_channel_elements,
            lfe_element_tag_select,
            assoc_data_element_tag_select,
            valid_cc_elements,
            comment_field_data,
        })
    }
}
