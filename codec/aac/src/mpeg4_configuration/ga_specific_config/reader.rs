use wire_codec::{BitDecode, BitDecodeWith, BitRead};

use crate::{
    errors::AACCodecError,
    mpeg4_configuration::{
        audio_specific_config::{
            audio_object_type::AudioObjectType, sampling_frequency_index::SamplingFrequencyIndex,
        },
        program_config_element::ProgramConfigElement,
    },
};

use super::{GAExtension, GASpecificConfig};

impl BitDecodeWith<AudioObjectType> for GAExtension {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        audio_object_type: AudioObjectType,
    ) -> Result<Self, Self::Error> {
        let (num_of_sub_frame, layer_length) = if audio_object_type == AudioObjectType::ERBSAC {
            (Some(reader.read_u8(5)?), Some(reader.read_u16(11)?))
        } else {
            (None, None)
        };
        let (
            aac_section_data_resilience_flag,
            aac_scalefactor_data_resilience_flag,
            aac_spectral_data_resilience_flag,
        ) = match audio_object_type {
            AudioObjectType::ERAACLC
            | AudioObjectType::ERAACLTP
            | AudioObjectType::ERAACScalable
            | AudioObjectType::ERAACLD => (
                Some(reader.read_bit()?),
                Some(reader.read_bit()?),
                Some(reader.read_bit()?),
            ),
            _ => (None, None, None),
        };
        let extension_flag3 = reader.read_bit()?;
        if extension_flag3 {
            return Err(AACCodecError::InvalidSyntax(
                "GASpecificConfig extensionFlag3 == true is TBD in ISO/IEC 14496-3",
            ));
        }
        Ok(Self {
            num_of_sub_frame,
            layer_length,
            aac_section_data_resilience_flag,
            aac_scalefactor_data_resilience_flag,
            aac_spectral_data_resilience_flag,
            extension_flag3,
        })
    }
}

impl BitDecodeWith<(AudioObjectType, u8, SamplingFrequencyIndex)> for GASpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (AudioObjectType, u8, SamplingFrequencyIndex),
    ) -> Result<Self, Self::Error> {
        let (audio_object_type, channel_configuration, _sampling_frequency_index) = header;
        let frame_length_flag = reader.read_bit()?;
        let depends_on_core_coder = reader.read_bit()?;
        let core_coder_delay = if depends_on_core_coder {
            Some(reader.read_u16(14)?)
        } else {
            None
        };
        let extension_flag = reader.read_bit()?;
        let program_config_element = if channel_configuration == 0 {
            Some(ProgramConfigElement::decode_bits(reader)?)
        } else {
            None
        };
        let layer_nr = if audio_object_type == AudioObjectType::AACScalable
            || audio_object_type == AudioObjectType::ERAACScalable
        {
            Some(reader.read_u8(3)?)
        } else {
            None
        };
        let extension = if extension_flag {
            Some(GAExtension::decode_bits_with(reader, audio_object_type)?)
        } else {
            None
        };
        Ok(Self {
            frame_length_flag,
            depends_on_core_coder,
            core_coder_delay,
            extension_flag,
            program_config_element,
            layer_nr,
            extension,
        })
    }
}
