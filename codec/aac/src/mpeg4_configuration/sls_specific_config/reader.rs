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

use super::SLSSpecificConfig;

impl BitDecodeWith<(AudioObjectType, u8, SamplingFrequencyIndex)> for SLSSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (AudioObjectType, u8, SamplingFrequencyIndex),
    ) -> Result<Self, Self::Error> {
        let (_audio_object_type, channel_configuration, _sampling_frequency_index) = header;
        let pcm_word_length = reader.read_u8(3)?;
        let aac_core_present = reader.read_bit()?;
        let lle_main_stream = reader.read_bit()?;
        let reserved_bit = reader.read_bit()?;
        let frame_length = reader.read_u8(3)?;
        let program_config_element = if channel_configuration == 0 {
            Some(ProgramConfigElement::decode_bits(reader)?)
        } else {
            None
        };
        Ok(SLSSpecificConfig {
            pcm_word_length,
            aac_core_present,
            lle_main_stream,
            reserved_bit,
            frame_length,
            program_config_element,
        })
    }
}
