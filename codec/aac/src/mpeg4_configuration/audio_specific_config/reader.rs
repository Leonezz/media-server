use wire_codec::{BitCursor, BitDecode, BitDecodeWith, BitInspectWith, BitRead, BitReadCursor};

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
        tts_specific_config::TTSSpecificConfig, usac_specific_config::UsacConfig,
    },
};

use super::{
    AudioSpecificConfig, EpConfig, ExpectedOutput, HierarchicalExtension, PS_SYNC_EXTENSION_TYPE,
    SYNC_EXTENSION_TYPE, SYNC_MARKER_BITS, SpecificConfig, SyncExtensionAudioObjectType5,
    SyncExtensionAudioObjectType22, audio_object_type::AudioObjectType,
    sampling_frequency_index::SamplingFrequency, usac_frequency, usac_layout,
};

impl AudioObjectType {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfig::F;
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
        let f = &Self::F;
        let mut audio_object_type = AudioObjectType::decode_bits_cursor(cursor)?;
        let sampling_frequency =
            SamplingFrequency::read(cursor, f.sampling_frequency_index, f.sampling_frequency)?;
        let channel_configuration = cursor.bits(f.channel_configuration, 4)? as u8;
        let mut extension_channel_configuration = None;
        let hierarchical_extension = if matches!(
            audio_object_type,
            AudioObjectType::SBR | AudioObjectType::PS
        ) {
            let rate = SamplingFrequency::read(
                cursor,
                f.extension_sampling_frequency_index,
                f.hierarchical_extension,
            )?;
            let extension = if audio_object_type == AudioObjectType::PS {
                HierarchicalExtension::Ps(rate)
            } else {
                HierarchicalExtension::Sbr(rate)
            };
            audio_object_type = AudioObjectType::decode_bits_cursor(cursor)?;
            if audio_object_type == AudioObjectType::USAC {
                return Err(cursor.field_error(
                    f.audio_object_type_ext,
                    AACCodecError::InvalidSyntax("unexpected outer extension for USAC"),
                ));
            }
            if audio_object_type == AudioObjectType::ERBSAC {
                extension_channel_configuration =
                    Some(cursor.bits(f.extension_channel_configuration, 4)? as u8);
            }
            Some(extension)
        } else {
            None
        };
        let specific_config = SpecificConfig::decode_bits_with_cursor(
            cursor,
            (audio_object_type, channel_configuration, sampling_frequency),
        )?;
        let ep_config = if audio_object_type.has_ep_config() {
            Some(cursor.scope(f.ep_config, EpConfig::decode_bits_cursor)?)
        } else {
            None
        };
        let mut sync_extension_type = None;
        let mut sync_extension_audio_object_type = None;
        let mut sync_extension_audio_object_type5 = None;
        let mut sync_extension_audio_object_type22 = None;
        if audio_object_type != AudioObjectType::USAC
            && hierarchical_extension.is_none()
            && cursor.has_bits(16)
        {
            let sync_ext = cursor.bits(f.sync_extension_type, SYNC_MARKER_BITS)? as u16;
            sync_extension_type = Some(sync_ext);
            if sync_ext == SYNC_EXTENSION_TYPE {
                let sync_aot = AudioObjectType::decode_bits_cursor(cursor)?;
                sync_extension_audio_object_type = Some(sync_aot);
                if sync_aot == AudioObjectType::SBR {
                    sync_extension_audio_object_type5 = Some(cursor.scope(
                        f.sync_extension_audio_object_type5,
                        SyncExtensionAudioObjectType5::decode_bits_cursor,
                    )?);
                }
                if sync_aot == AudioObjectType::ERBSAC {
                    sync_extension_audio_object_type22 = Some(cursor.scope(
                        f.sync_extension_audio_object_type22,
                        SyncExtensionAudioObjectType22::decode_bits_cursor,
                    )?);
                }
            }
        }
        Ok(Self {
            audio_object_type,
            sampling_frequency,
            channel_configuration,
            hierarchical_extension,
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
        header: (AudioObjectType, u8, SamplingFrequency),
    ) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfig::F;
        let (audio_object_type, channel_configuration, sampling_frequency) = header;
        if audio_object_type == AudioObjectType::USAC {
            // Diagnose invalid outer codes in their own scope. Only the
            // declared output reaches the nested configuration reader.
            let hz = usac_frequency(sampling_frequency).map_err(|error| {
                let field = match sampling_frequency {
                    SamplingFrequency::Explicit(_) => f.sampling_frequency,
                    _ => f.sampling_frequency_index,
                };
                cursor.field_error(field, error)
            })?;
            let layout = usac_layout(channel_configuration)
                .map_err(|error| cursor.field_error(f.channel_configuration, error))?;
            return cursor.scope(f.specific_config, |b| {
                UsacConfig::read(b, Some(ExpectedOutput { hz, layout })).map(Self::Usac)
            });
        }
        cursor.scope(f.specific_config, |b| Self::decode_payload(b, header))
    }

    fn decode_payload<C: BitCursor>(
        cursor: &mut C,
        header: (AudioObjectType, u8, SamplingFrequency),
    ) -> Result<Self, AACCodecError> {
        let f = &AudioSpecificConfig::F;
        let (audio_object_type, channel_configuration, sampling_frequency) = header;
        let sampling_frequency_index = sampling_frequency.index();
        audio_object_type.check_specific_config()?;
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
            AudioObjectType::ERAACELD => Ok(Self::ELD(ELDSpecificConfig::decode_traced_bits_with(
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
        let f = &Self::F;
        let ep_config = cursor.bits(f.ep_config, 2)? as u8;
        let error_protection_specific_config = if ep_config == 2 || ep_config == 3 {
            Some(cursor.scope(
                f.error_protection_specific_config,
                ErrorProtectionSpecificConfig::decode_bits_cursor,
            )?)
        } else {
            None
        };
        let direct_mapping = if ep_config == 3 {
            Some(cursor.try_map_bit(f.direct_mapping, EpConfig::check_mapping)?)
        } else {
            None
        };
        Ok(Self {
            ep_config,
            error_protection_specific_config,
            direct_mapping,
        })
    }
}

impl SyncExtensionAudioObjectType5 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        if !cursor.bit(f.sbr_present_flag)? {
            return Ok(Self {
                extension_sampling_frequency: None,
                sync_extension_type: None,
                ps_present_flag: None,
            });
        }
        let rate = SamplingFrequency::read(
            cursor,
            f.extension_sampling_frequency_index,
            f.extension_sampling_frequency,
        )?;
        let sync_extension_type = if cursor.has_bits(12) {
            Some(cursor.bits(f.sync_extension_type, SYNC_MARKER_BITS)? as u16)
        } else {
            None
        };
        let ps_present_flag = if sync_extension_type == Some(PS_SYNC_EXTENSION_TYPE) {
            Some(cursor.bit(f.ps_present_flag)?)
        } else {
            None
        };
        Ok(Self {
            extension_sampling_frequency: Some(rate),
            sync_extension_type,
            ps_present_flag,
        })
    }
}

impl SyncExtensionAudioObjectType22 {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let extension_sampling_frequency = if cursor.bit(f.sbr_present_flag)? {
            Some(SamplingFrequency::read(
                cursor,
                f.extension_sampling_frequency_index,
                f.extension_sampling_frequency,
            )?)
        } else {
            None
        };
        let extension_channel_configuration =
            cursor.bits(f.extension_channel_configuration, 4)? as u8;
        Ok(Self {
            extension_sampling_frequency,
            extension_channel_configuration,
        })
    }
}

impl BitDecode for AudioObjectType {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecode for AudioSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecodeWith<(AudioObjectType, u8, SamplingFrequency)> for SpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (AudioObjectType, u8, SamplingFrequency),
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_with_cursor(&mut BitReadCursor::new(reader), header)
    }
}

impl BitDecode for EpConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecode for SyncExtensionAudioObjectType5 {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}

impl BitDecode for SyncExtensionAudioObjectType22 {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}
