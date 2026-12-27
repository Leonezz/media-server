use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{
    AudioSpecificConfig, EpConfig, SpecificConfig, SyncExtensionAudioObjectType5,
    SyncExtensionAudioObjectType22, audio_object_type::AudioObjectType,
};

impl BitEncode for AudioObjectType {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let value: u8 = (*self).into();
        if value == 31 || Self::try_from(value)? != *self {
            return Err(AACCodecError::InvalidSyntax(
                "invalid standalone audio object type",
            ));
        }
        if value < 31 {
            writer.write_bits(5, value as u64)?;
            return Ok(());
        }
        writer.write_bits(5, 31)?;
        writer.write_bits(6, (value - 32) as u64)?;
        Ok(())
    }
}

impl BitEncode for AudioSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.audio_object_type.check_specific_config()?;
        match (&self.specific_config, self.audio_object_type) {
            (SpecificConfig::ELD(config), AudioObjectType::ERAACELD) => {
                config.validate_layout(self.channel_configuration)?;
            }
            (SpecificConfig::ELD(_), _) | (_, AudioObjectType::ERAACELD) => {
                return Err(AACCodecError::InvalidSyntax("mismatched ELD configuration"));
            }
            _ => {}
        }
        if self.ep_config.is_some() != self.audio_object_type.has_ep_config() {
            return Err(AACCodecError::InvalidSyntax(
                "epConfig presence does not match audioObjectType",
            ));
        }
        if let Some(ep) = &self.ep_config {
            ep.validate()?;
        }
        if self.extension_audio_object_type == AudioObjectType::SBR {
            let outer_aot = if self.ps_present_flag == 1 {
                AudioObjectType::PS
            } else {
                AudioObjectType::SBR
            };
            outer_aot.encode_bits(writer)?;
        } else {
            self.audio_object_type.encode_bits(writer)?;
        }
        let sfi: u8 = self.sampling_frequency_index.into();
        writer.write_bits(4, sfi as u64)?;
        if let Some(frequency) = self.sampling_frequency {
            writer.write_bits(24, frequency as u64)?;
        }
        writer.write_bits(4, self.channel_configuration as u64)?;
        if let Some(index) = self.extension_sampling_frequency_index {
            let ext_sfi: u8 = index.into();
            writer.write_bits(4, ext_sfi as u64)?;
        }
        if let Some(frequency) = self.extension_sampling_frequency {
            writer.write_bits(24, frequency as u64)?;
        }
        if self.extension_audio_object_type == AudioObjectType::SBR {
            self.audio_object_type.encode_bits(writer)?;
        }
        if let Some(configuration) = self.extension_channel_configuration {
            writer.write_bits(4, configuration as u64)?;
        }
        self.specific_config.encode_bits(writer)?;
        if let Some(ep_config) = self.ep_config.as_ref() {
            ep_config.write_validated(writer)?;
        }
        if let Some(sync_extension_type) = self.sync_extension_type {
            writer.write_bits(11, sync_extension_type as u64)?;
        }
        if let Some(sync_extension_audio_object_type) = self.sync_extension_audio_object_type {
            sync_extension_audio_object_type.encode_bits(writer)?;
        }
        if let Some(sync_type5) = self.sync_extension_audio_object_type5.as_ref() {
            sync_type5.encode_bits(writer)?;
        }
        if let Some(sync_type22) = self.sync_extension_audio_object_type22.as_ref() {
            sync_type22.encode_bits(writer)?;
        }
        Ok(())
    }
}

impl BitEncode for EpConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.validate()?;
        self.write_validated(writer)
    }
}

impl EpConfig {
    fn write_validated<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), AACCodecError> {
        writer.write_bits(2, self.ep_config as u64)?;
        if let Some(config) = self.error_protection_specific_config.as_ref() {
            config.write_validated(writer)?;
        }
        if let Some(mapping) = self.direct_mapping {
            writer.write_bit(mapping);
        }
        Ok(())
    }
}

impl BitEncode for SyncExtensionAudioObjectType5 {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.sbr_present_flag);
        if let Some(index) = self.extension_sampling_frequency_index {
            let sfi: u8 = index.into();
            writer.write_bits(4, sfi as u64)?;
        }
        if let Some(freq) = self.extension_sampling_frequency {
            writer.write_bits(24, freq as u64)?;
        }
        if let Some(sync_ext_type) = self.sync_extension_type {
            writer.write_bits(11, sync_ext_type as u64)?;
        }
        if let Some(ps) = self.ps_present_flag {
            writer.write_bit(ps);
        }
        Ok(())
    }
}

impl BitEncode for SyncExtensionAudioObjectType22 {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.sbr_present_flag);
        if let Some(index) = self.extension_sampling_frequency_index {
            let sfi: u8 = index.into();
            writer.write_bits(4, sfi as u64)?;
        }
        if let Some(freq) = self.extension_sampling_frequency {
            writer.write_bits(24, freq as u64)?;
        }
        writer.write_bits(4, self.extension_channel_configuration as u64)?;
        Ok(())
    }
}

impl BitEncode for SpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Ga(ga) => ga.encode_bits(writer),
            Self::Celp(celp) => celp.encode_bits(writer),
            Self::Hvxc(hvxc) => hvxc.encode_bits(writer),
            Self::TTS(tts) => tts.encode_bits(writer),
            Self::StructuredAudio(structured_audio) => structured_audio.encode_bits(writer),
            Self::ErrorResilientCelp(error_celp) => error_celp.encode_bits(writer),
            Self::ErrorResilientHvxc(error_hvxc) => error_hvxc.encode_bits(writer),
            Self::Parametric() => Err(AACCodecError::InvalidSyntax(
                "Parametric specific config unsupported",
            )),
            Self::SSC(ssc) => ssc.encode_bits(writer),
            Self::Spatial {} => Err(AACCodecError::InvalidSyntax(
                "Spatial specific config unsupported",
            )),
            Self::Mpeg1_2 { extension } => {
                writer.write_bit(*extension);
                Ok(())
            }
            Self::DST(dst) => dst.encode_bits(writer),
            Self::ALS { fill_bits, config } => {
                writer.write_bits(5, *fill_bits as u64)?;
                config.encode_bits(writer)
            }
            Self::SLS(sls) => sls.encode_bits(writer),
            Self::ELD(eld) => eld.encode_bits(writer),
            Self::SymbolicMusic() => Err(AACCodecError::InvalidSyntax(
                "SymbolicMusic specific config unsupported",
            )),
            Self::Reserved => Ok(()),
        }
    }
}
