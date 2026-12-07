use wire_codec::{BitDecode, BitDecodeWith, BitRead};

use crate::{
    errors::AACCodecError,
    mpeg4_configuration::{
        audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex,
        celp_header::{CelpBWSenhHeader, ExcitationMode, MPEExciationMode},
    },
};

use super::{ErScCelpHeader, ErrorResilientCelpSpecificConfig};

impl BitDecodeWith<SamplingFrequencyIndex> for ErScCelpHeader {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        sampling_frequency_index: SamplingFrequencyIndex,
    ) -> Result<Self, Self::Error> {
        let excitation_mode: ExcitationMode = reader.read_bit()?.into();
        let sample_rate_mode = reader.read_bit()?;
        let fine_rate_control = reader.read_bit()?;
        let silence_compression = reader.read_bit()?;
        let rpe_configuration = if excitation_mode == ExcitationMode::RPE {
            Some(reader.read_u8(3)?)
        } else {
            None
        };
        let excitation_mode_mpe = if excitation_mode == ExcitationMode::MPE {
            Some(MPEExciationMode::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            excitation_mode,
            sample_rate_mode: sample_rate_mode.into(),
            fine_rate_control: fine_rate_control.into(),
            silence_compression,
            rpe_configuration,
            excitation_mode_mpe,
            sampling_frequency_index,
        })
    }
}

impl BitDecodeWith<SamplingFrequencyIndex> for ErrorResilientCelpSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        sampling_frequency_index: SamplingFrequencyIndex,
    ) -> Result<Self, Self::Error> {
        let is_base_layer = reader.read_bit()?;
        let er_sc_celp_header = if is_base_layer {
            Some(ErScCelpHeader::decode_bits_with(
                reader,
                sampling_frequency_index,
            )?)
        } else {
            None
        };
        let is_bws_layer = if !is_base_layer {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let celp_bw_senh_header = if is_bws_layer == Some(true) {
            Some(CelpBWSenhHeader::decode_bits(reader)?)
        } else {
            None
        };
        let celp_brs_id = if is_bws_layer == Some(false) {
            Some(reader.read_u8(2)?)
        } else {
            None
        };
        Ok(Self {
            is_base_layer,
            er_sc_celp_header,
            is_bws_layer,
            celp_bw_senh_header,
            celp_brs_id,
        })
    }
}
