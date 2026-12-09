use wire_codec::{BitCursor, BitDecode, BitDecodeWith, BitRead, StructSchema, WireSchema};

use crate::{
    errors::AACCodecError,
    mpeg4_configuration::{
        als_specific_config::ALSSpecificConfig, celp_specific_config::CelpSpecificConfig,
        dst_specific_config::DSTSpecificConfig, eld_specific_config::ELDSpecificConfig,
        error_protection_specific_config::ErrorProtectionSpecificConfig,
        error_resilient_celp_specific_config::ErrorResilientCelpSpecificConfig,
        error_resilient_hvxc_specific_config::ErrorResilientHvxcSpecificConfig,
        ga_specific_config::GASpecificConfig, hvxc_specific_config::HvxcSpecificConfig,
        sls_specific_config::SLSSpecificConfig, ssc_specific_config::SSCSpecificConfig,
        structured_audio_specific_config::StructuredAudioSpecificConfig,
        tts_specific_config::TTSSpecificConfig,
    },
};

use super::{
    AudioSpecificConfig, EpConfig, SpecificConfig, SyncExtensionAudioObjectType5,
    SyncExtensionAudioObjectType22, audio_object_type::AudioObjectType,
    sampling_frequency_index::SamplingFrequencyIndex,
};

#[derive(WireSchema)]
#[wire(name = "aac_audio_specific_config")]
#[wire_transient(bits)]
#[wire_transient(audio_object_type)]
#[wire_transient(audio_object_type_ext)]
#[wire_transient(sampling_frequency_index)]
#[wire_transient(sampling_frequency)]
#[wire_transient(channel_configuration)]
#[wire_transient(extension_sampling_frequency_index)]
#[wire_transient(extension_sampling_frequency)]
#[wire_transient(extension_channel_configuration)]
#[wire_scope(specific_config)]
#[wire_scope(ep_config)]
#[wire_transient(ep_config_val)]
#[wire_transient(direct_mapping)]
#[wire_transient(sync_extension_type, hex)]
#[wire_transient(sync_extension_audio_object_type)]
#[wire_scope(sync_extension_5)]
#[wire_transient(sbr_present_flag)]
#[wire_transient(ps_present_flag)]
#[wire_scope(sync_extension_22)]
#[wire_transient(mpeg_extension)]
#[wire_transient(als_fill_bits)]
pub(crate) struct AudioSpecificConfigSchema;

impl AudioSpecificConfigSchema {
    pub(crate) const fn schema() -> &'static StructSchema {
        &Self::SCHEMA
    }

    pub(crate) const fn bits_field() -> wire_codec::FieldSpec {
        Self::F.bits
    }
}

impl AudioObjectType {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfigSchema::F;
        let mut audio_object_type = cursor.bits(f.audio_object_type, 5)? as u8;
        if audio_object_type == 31 {
            let audio_object_type_ext = cursor.bits(f.audio_object_type_ext, 6)? as u8;
            audio_object_type = 32 + audio_object_type_ext;
        }
        audio_object_type.try_into()
    }
}

impl AudioSpecificConfig {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfigSchema::F;
        let mut audio_object_type = AudioObjectType::decode_bits_cursor(cursor)?;
        let sampling_frequency_index: SamplingFrequencyIndex =
            (cursor.bits(f.sampling_frequency_index, 4)? as u8).try_into()?;
        let sampling_frequency = if sampling_frequency_index == SamplingFrequencyIndex::Escape {
            Some(cursor.bits(f.sampling_frequency, 24)? as u32)
        } else {
            None
        };
        let channel_configuration = cursor.bits(f.channel_configuration, 4)? as u8;
        let mut sbr_present_flag = -1;
        let mut ps_present_flag = -1;
        let mut extension_audio_object_type = AudioObjectType::NULL;
        let mut extension_sampling_frequency_index = None;
        let mut extension_sampling_frequency = None;
        let mut extension_channel_configuration = None;
        if audio_object_type == AudioObjectType::SBR || audio_object_type == AudioObjectType::PS {
            extension_audio_object_type = AudioObjectType::SBR;
            sbr_present_flag = 1;
            if audio_object_type == AudioObjectType::PS {
                ps_present_flag = 1;
            }
            let ext_idx = SamplingFrequencyIndex::try_from(
                cursor.bits(f.extension_sampling_frequency_index, 4)? as u8,
            )?;
            extension_sampling_frequency_index = Some(ext_idx);
            if ext_idx == SamplingFrequencyIndex::Escape {
                extension_sampling_frequency =
                    Some(cursor.bits(f.extension_sampling_frequency, 24)? as u32);
            }
            audio_object_type = AudioObjectType::decode_bits_cursor(cursor)?;
            if audio_object_type == AudioObjectType::ERBSAC {
                extension_channel_configuration =
                    Some(cursor.bits(f.extension_channel_configuration, 4)? as u8);
            }
        }
        let specific_config = cursor.scope(f.specific_config, |c| {
            SpecificConfig::decode_bits_with_cursor(
                c,
                (
                    audio_object_type,
                    channel_configuration,
                    sampling_frequency_index,
                ),
            )
        })?;
        let ep_config = match audio_object_type {
            AudioObjectType::ERAACLC
            | AudioObjectType::ERAACLTP
            | AudioObjectType::ERAACScalable
            | AudioObjectType::ERTwinVQ
            | AudioObjectType::ERBSAC
            | AudioObjectType::ERAACLD
            | AudioObjectType::ERCELP
            | AudioObjectType::ERHVXC
            | AudioObjectType::ERHILN
            | AudioObjectType::ERParametric
            | AudioObjectType::ERAACELD => {
                Some(cursor.scope(f.ep_config, EpConfig::decode_bits_cursor)?)
            }
            _ => None,
        };
        let mut sync_extension_type = None;
        let mut sync_extension_audio_object_type = None;
        let mut sync_extension_audio_object_type5 = None;
        let mut sync_extension_audio_object_type22 = None;
        if extension_audio_object_type != AudioObjectType::SBR && cursor.has_bits(16) {
            let sync_ext = cursor.bits(f.sync_extension_type, 11)? as u16;
            sync_extension_type = Some(sync_ext);
            if sync_ext == 0x2b7 {
                let sync_aot = AudioObjectType::decode_bits_cursor(cursor)?;
                sync_extension_audio_object_type = Some(sync_aot);
                if sync_aot == AudioObjectType::SBR {
                    sync_extension_audio_object_type5 = Some(cursor.scope(
                        f.sync_extension_5,
                        SyncExtensionAudioObjectType5::decode_bits_cursor,
                    )?);
                }
                if sync_aot == AudioObjectType::ERBSAC {
                    sync_extension_audio_object_type22 = Some(cursor.scope(
                        f.sync_extension_22,
                        SyncExtensionAudioObjectType22::decode_bits_cursor,
                    )?);
                }
            }
        }
        Ok(Self {
            audio_object_type,
            sampling_frequency_index,
            sampling_frequency,
            channel_configuration,
            sbr_present_flag,
            ps_present_flag,
            extension_audio_object_type,
            extension_sampling_frequency_index,
            extension_sampling_frequency,
            extension_channel_configuration,
            specific_config,
            ep_config,
            sync_extension_type,
            sync_extension_audio_object_type,
            sync_extension_audio_object_type5,
            sync_extension_audio_object_type22,
        })
    }
}

impl SpecificConfig {
    pub fn decode_bits_with_cursor<C: BitCursor>(
        cursor: &mut C,
        header: (AudioObjectType, u8, SamplingFrequencyIndex),
    ) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfigSchema::F;
        let (audio_object_type, channel_configuration, sampling_frequency_index) = header;
        match audio_object_type {
            AudioObjectType::AACMain
            | AudioObjectType::AACLC
            | AudioObjectType::AACSSR
            | AudioObjectType::AACLTP
            | AudioObjectType::AACScalable
            | AudioObjectType::TwinVQ
            | AudioObjectType::ERAACLC
            | AudioObjectType::ERAACLTP
            | AudioObjectType::ERAACScalable
            | AudioObjectType::ERTwinVQ
            | AudioObjectType::ERBSAC
            | AudioObjectType::ERAACLD => Ok(Self::Ga(GASpecificConfig::decode_bits_with_cursor(
                cursor,
                (
                    audio_object_type,
                    channel_configuration,
                    sampling_frequency_index,
                ),
            )?)),
            AudioObjectType::CELP => Ok(Self::Celp(CelpSpecificConfig::decode_bits(cursor)?)),
            AudioObjectType::HVXC => Ok(Self::Hvxc(HvxcSpecificConfig::decode_bits(cursor)?)),
            AudioObjectType::TTSI => Ok(Self::TTS(TTSSpecificConfig::decode_bits(cursor)?)),
            AudioObjectType::MainSynthetic
            | AudioObjectType::WavetableSynthesis
            | AudioObjectType::GeneralMIDI
            | AudioObjectType::AlgorithmicSynthesisAndAudioFX => Ok(Self::StructuredAudio(
                StructuredAudioSpecificConfig::decode_bits(cursor)?,
            )),
            AudioObjectType::ERCELP => Ok(Self::ErrorResilientCelp(
                ErrorResilientCelpSpecificConfig::decode_bits_with(
                    cursor,
                    sampling_frequency_index,
                )?,
            )),
            AudioObjectType::ERHVXC => Ok(Self::ErrorResilientHvxc(
                ErrorResilientHvxcSpecificConfig::decode_bits(cursor)?,
            )),
            AudioObjectType::ERHILN | AudioObjectType::ERParametric => Err(
                AACCodecError::InvalidSyntax("ERHILN / ERParametric specific config unsupported"),
            ),
            AudioObjectType::SSC => Ok(Self::SSC(SSCSpecificConfig::decode_bits_with(
                cursor,
                channel_configuration,
            )?)),
            AudioObjectType::MPEGSurround => Err(AACCodecError::InvalidSyntax(
                "MPEG Surround specific config unsupported",
            )),
            AudioObjectType::Layer1 | AudioObjectType::Layer2 | AudioObjectType::Layer3 => {
                Ok(Self::Mpeg1_2 {
                    extension: cursor.bit(f.mpeg_extension)?,
                })
            }
            AudioObjectType::DST => Ok(Self::DST(DSTSpecificConfig::decode_bits(cursor)?)),
            AudioObjectType::ALS => Ok(Self::ALS {
                fill_bits: cursor.bits(f.als_fill_bits, 5)? as u8,
                config: ALSSpecificConfig::decode_bits(cursor)?,
            }),
            AudioObjectType::SLS | AudioObjectType::SLSNonCore => {
                Ok(Self::SLS(SLSSpecificConfig::decode_bits_with(
                    cursor,
                    (
                        audio_object_type,
                        channel_configuration,
                        sampling_frequency_index,
                    ),
                )?))
            }
            AudioObjectType::ERAACELD => Ok(Self::ELD(ELDSpecificConfig::decode_bits_with(
                cursor,
                channel_configuration,
            )?)),
            AudioObjectType::SMRSimple | AudioObjectType::SMRMain => Err(
                AACCodecError::InvalidSyntax("SMR specific config unsupported"),
            ),
            _ => Ok(Self::Reserved),
        }
    }
}

impl EpConfig {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfigSchema::F;
        let ep_config = cursor.bits(f.ep_config_val, 2)? as u8;
        let error_protection_specific_config = if ep_config == 2 || ep_config == 3 {
            Some(ErrorProtectionSpecificConfig::decode_bits(cursor)?)
        } else {
            None
        };
        let direct_mapping = if ep_config == 3 {
            Some(cursor.bit(f.direct_mapping)?)
        } else {
            None
        };
        if direct_mapping == Some(true) {
            return Err(AACCodecError::InvalidSyntax(
                "ep_config == 3 direct_mapping == true is TBD in ISO/IEC 14496-3",
            ));
        }
        Ok(Self {
            ep_config,
            error_protection_specific_config,
            direct_mapping,
        })
    }
}

impl SyncExtensionAudioObjectType5 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfigSchema::F;
        let sbr_present_flag = cursor.bit(f.sbr_present_flag)?;
        if !sbr_present_flag {
            return Ok(Self {
                sbr_present_flag,
                extension_sampling_frequency_index: None,
                extension_sampling_frequency: None,
                sync_extension_type: None,
                ps_present_flag: None,
            });
        }
        let extension_sampling_frequency_index = SamplingFrequencyIndex::try_from(
            cursor.bits(f.extension_sampling_frequency_index, 4)? as u8,
        )?;
        let extension_sampling_frequency =
            if extension_sampling_frequency_index == SamplingFrequencyIndex::Escape {
                Some(cursor.bits(f.extension_sampling_frequency, 24)? as u32)
            } else {
                None
            };
        let sync_extension_type = if cursor.has_bits(12) {
            Some(cursor.bits(f.sync_extension_type, 11)? as u16)
        } else {
            None
        };
        let ps_present_flag = if sync_extension_type == Some(0x548) {
            Some(cursor.bit(f.ps_present_flag)?)
        } else {
            None
        };
        Ok(Self {
            sbr_present_flag,
            extension_sampling_frequency_index: Some(extension_sampling_frequency_index),
            extension_sampling_frequency,
            sync_extension_type,
            ps_present_flag,
        })
    }
}

impl SyncExtensionAudioObjectType22 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfigSchema::F;
        let sbr_present_flag = cursor.bit(f.sbr_present_flag)?;
        let extension_sampling_frequency_index = if sbr_present_flag {
            Some(SamplingFrequencyIndex::try_from(
                cursor.bits(f.extension_sampling_frequency_index, 4)? as u8,
            )?)
        } else {
            None
        };
        let extension_sampling_frequency =
            if extension_sampling_frequency_index == Some(SamplingFrequencyIndex::Escape) {
                Some(cursor.bits(f.extension_sampling_frequency, 24)? as u32)
            } else {
                None
            };
        let extension_channel_configuration =
            cursor.bits(f.extension_channel_configuration, 4)? as u8;
        Ok(Self {
            sbr_present_flag,
            extension_sampling_frequency_index,
            extension_sampling_frequency,
            extension_channel_configuration,
        })
    }
}

impl BitDecode for AudioObjectType {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let mut audio_object_type = reader.read_u8(5)?;
        if audio_object_type == 31 {
            let audio_object_type_ext = reader.read_u8(6)?;
            audio_object_type = 32 + audio_object_type_ext;
        }
        audio_object_type.try_into()
    }
}

impl BitDecode for AudioSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let mut audio_object_type = AudioObjectType::decode_bits(reader)?;
        let sampling_frequency_index: SamplingFrequencyIndex = reader.read_u8(4)?.try_into()?;
        let sampling_frequency = if sampling_frequency_index == SamplingFrequencyIndex::Escape {
            Some(reader.read_u32(24)?)
        } else {
            None
        };
        let channel_configuration = reader.read_u8(4)?;
        let mut sbr_present_flag = -1;
        let mut ps_present_flag = -1;
        let mut extension_audio_object_type = AudioObjectType::NULL;
        let mut extension_sampling_frequency_index = None;
        let mut extension_sampling_frequency = None;
        let mut extension_channel_configuration = None;
        if audio_object_type == AudioObjectType::SBR || audio_object_type == AudioObjectType::PS {
            extension_audio_object_type = AudioObjectType::SBR;
            sbr_present_flag = 1;
            if audio_object_type == AudioObjectType::PS {
                ps_present_flag = 1;
            }
            let ext_idx = SamplingFrequencyIndex::try_from(reader.read_u8(4)?)?;
            extension_sampling_frequency_index = Some(ext_idx);
            if ext_idx == SamplingFrequencyIndex::Escape {
                extension_sampling_frequency = Some(reader.read_u32(24)?);
            }
            audio_object_type = AudioObjectType::decode_bits(reader)?;
            if audio_object_type == AudioObjectType::ERBSAC {
                extension_channel_configuration = Some(reader.read_u8(4)?);
            }
        }
        let specific_config = SpecificConfig::decode_bits_with(
            reader,
            (
                audio_object_type,
                channel_configuration,
                sampling_frequency_index,
            ),
        )?;
        let ep_config = match audio_object_type {
            AudioObjectType::ERAACLC
            | AudioObjectType::ERAACLTP
            | AudioObjectType::ERAACScalable
            | AudioObjectType::ERTwinVQ
            | AudioObjectType::ERBSAC
            | AudioObjectType::ERAACLD
            | AudioObjectType::ERCELP
            | AudioObjectType::ERHVXC
            | AudioObjectType::ERHILN
            | AudioObjectType::ERParametric
            | AudioObjectType::ERAACELD => Some(EpConfig::decode_bits(reader)?),
            _ => None,
        };
        let mut sync_extension_type = None;
        let mut sync_extension_audio_object_type = None;
        let mut sync_extension_audio_object_type5 = None;
        let mut sync_extension_audio_object_type22 = None;
        if extension_audio_object_type != AudioObjectType::SBR && reader.has_bits(16) {
            let sync_ext = reader.read_u16(11)?;
            sync_extension_type = Some(sync_ext);
            if sync_ext == 0x2b7 {
                let sync_aot = AudioObjectType::decode_bits(reader)?;
                sync_extension_audio_object_type = Some(sync_aot);
                if sync_aot == AudioObjectType::SBR {
                    sync_extension_audio_object_type5 =
                        Some(SyncExtensionAudioObjectType5::decode_bits(reader)?);
                }
                if sync_aot == AudioObjectType::ERBSAC {
                    sync_extension_audio_object_type22 =
                        Some(SyncExtensionAudioObjectType22::decode_bits(reader)?);
                }
            }
        }
        Ok(Self {
            audio_object_type,
            sampling_frequency_index,
            sampling_frequency,
            channel_configuration,
            sbr_present_flag,
            ps_present_flag,
            extension_audio_object_type,
            extension_sampling_frequency_index,
            extension_sampling_frequency,
            extension_channel_configuration,
            specific_config,
            ep_config,
            sync_extension_type,
            sync_extension_audio_object_type,
            sync_extension_audio_object_type5,
            sync_extension_audio_object_type22,
        })
    }
}

impl BitDecodeWith<(AudioObjectType, u8, SamplingFrequencyIndex)> for SpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (AudioObjectType, u8, SamplingFrequencyIndex),
    ) -> Result<Self, Self::Error> {
        let (audio_object_type, channel_configuration, sampling_frequency_index) = header;
        match audio_object_type {
            AudioObjectType::AACMain
            | AudioObjectType::AACLC
            | AudioObjectType::AACSSR
            | AudioObjectType::AACLTP
            | AudioObjectType::AACScalable
            | AudioObjectType::TwinVQ
            | AudioObjectType::ERAACLC
            | AudioObjectType::ERAACLTP
            | AudioObjectType::ERAACScalable
            | AudioObjectType::ERTwinVQ
            | AudioObjectType::ERBSAC
            | AudioObjectType::ERAACLD => Ok(Self::Ga(GASpecificConfig::decode_bits_with(
                reader,
                (
                    audio_object_type,
                    channel_configuration,
                    sampling_frequency_index,
                ),
            )?)),
            AudioObjectType::CELP => Ok(Self::Celp(CelpSpecificConfig::decode_bits(reader)?)),
            AudioObjectType::HVXC => Ok(Self::Hvxc(HvxcSpecificConfig::decode_bits(reader)?)),
            AudioObjectType::TTSI => Ok(Self::TTS(TTSSpecificConfig::decode_bits(reader)?)),
            AudioObjectType::MainSynthetic
            | AudioObjectType::WavetableSynthesis
            | AudioObjectType::GeneralMIDI
            | AudioObjectType::AlgorithmicSynthesisAndAudioFX => Ok(Self::StructuredAudio(
                StructuredAudioSpecificConfig::decode_bits(reader)?,
            )),
            AudioObjectType::ERCELP => Ok(Self::ErrorResilientCelp(
                ErrorResilientCelpSpecificConfig::decode_bits_with(
                    reader,
                    sampling_frequency_index,
                )?,
            )),
            AudioObjectType::ERHVXC => Ok(Self::ErrorResilientHvxc(
                ErrorResilientHvxcSpecificConfig::decode_bits(reader)?,
            )),
            AudioObjectType::ERHILN | AudioObjectType::ERParametric => Err(
                AACCodecError::InvalidSyntax("ERHILN / ERParametric specific config unsupported"),
            ),
            AudioObjectType::SSC => Ok(Self::SSC(SSCSpecificConfig::decode_bits_with(
                reader,
                channel_configuration,
            )?)),
            AudioObjectType::MPEGSurround => Err(AACCodecError::InvalidSyntax(
                "MPEG Surround specific config unsupported",
            )),
            AudioObjectType::Layer1 | AudioObjectType::Layer2 | AudioObjectType::Layer3 => {
                Ok(Self::Mpeg1_2 {
                    extension: reader.read_bit()?,
                })
            }
            AudioObjectType::DST => Ok(Self::DST(DSTSpecificConfig::decode_bits(reader)?)),
            AudioObjectType::ALS => Ok(Self::ALS {
                fill_bits: reader.read_u8(5)?,
                config: ALSSpecificConfig::decode_bits(reader)?,
            }),
            AudioObjectType::SLS | AudioObjectType::SLSNonCore => {
                Ok(Self::SLS(SLSSpecificConfig::decode_bits_with(
                    reader,
                    (
                        audio_object_type,
                        channel_configuration,
                        sampling_frequency_index,
                    ),
                )?))
            }
            AudioObjectType::ERAACELD => Ok(Self::ELD(ELDSpecificConfig::decode_bits_with(
                reader,
                channel_configuration,
            )?)),
            AudioObjectType::SMRSimple | AudioObjectType::SMRMain => Err(
                AACCodecError::InvalidSyntax("SMR specific config unsupported"),
            ),
            _ => Ok(Self::Reserved),
        }
    }
}

impl BitDecode for EpConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let ep_config = reader.read_u8(2)?;
        let error_protection_specific_config = if ep_config == 2 || ep_config == 3 {
            Some(ErrorProtectionSpecificConfig::decode_bits(reader)?)
        } else {
            None
        };
        let direct_mapping = if ep_config == 3 {
            Some(reader.read_bit()?)
        } else {
            None
        };
        if direct_mapping == Some(true) {
            return Err(AACCodecError::InvalidSyntax(
                "ep_config == 3 direct_mapping == true is TBD in ISO/IEC 14496-3",
            ));
        }
        Ok(Self {
            ep_config,
            error_protection_specific_config,
            direct_mapping,
        })
    }
}

impl BitDecode for SyncExtensionAudioObjectType5 {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let sbr_present_flag = reader.read_bit()?;
        if !sbr_present_flag {
            return Ok(Self {
                sbr_present_flag,
                extension_sampling_frequency_index: None,
                extension_sampling_frequency: None,
                sync_extension_type: None,
                ps_present_flag: None,
            });
        }
        let extension_sampling_frequency_index =
            SamplingFrequencyIndex::try_from(reader.read_u8(4)?)?;
        let extension_sampling_frequency =
            if extension_sampling_frequency_index == SamplingFrequencyIndex::Escape {
                Some(reader.read_u32(24)?)
            } else {
                None
            };
        let sync_extension_type = if reader.has_bits(12) {
            Some(reader.read_u16(11)?)
        } else {
            None
        };
        let ps_present_flag = if sync_extension_type == Some(0x548) {
            Some(reader.read_bit()?)
        } else {
            None
        };
        Ok(Self {
            sbr_present_flag,
            extension_sampling_frequency_index: Some(extension_sampling_frequency_index),
            extension_sampling_frequency,
            sync_extension_type,
            ps_present_flag,
        })
    }
}

impl BitDecode for SyncExtensionAudioObjectType22 {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let sbr_present_flag = reader.read_bit()?;
        let extension_sampling_frequency_index = if sbr_present_flag {
            Some(SamplingFrequencyIndex::try_from(reader.read_u8(4)?)?)
        } else {
            None
        };
        let extension_sampling_frequency =
            if extension_sampling_frequency_index == Some(SamplingFrequencyIndex::Escape) {
                Some(reader.read_u32(24)?)
            } else {
                None
            };
        let extension_channel_configuration = reader.read_u8(4)?;
        Ok(Self {
            sbr_present_flag,
            extension_sampling_frequency_index,
            extension_sampling_frequency,
            extension_channel_configuration,
        })
    }
}
