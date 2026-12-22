//! @see: Information technology - Coding of audio-visual objects Part 3: Audio

use audio_object_type::AudioObjectType;
use sampling_frequency_index::SamplingFrequencyIndex;
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    BitDecode, BitEncode, ByteCursor, ByteReader, ByteWriter, MsbBitReader, MsbBitWriter,
    StructSchema, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::errors::{AACCodecError, AACCodecResult};

use super::{
    als_specific_config::ALSSpecificConfig, celp_specific_config::CelpSpecificConfig,
    dst_specific_config::DSTSpecificConfig, eld_specific_config::ELDSpecificConfig,
    error_protection_specific_config::ErrorProtectionSpecificConfig,
    error_resilient_celp_specific_config::ErrorResilientCelpSpecificConfig,
    error_resilient_hvxc_specific_config::ErrorResilientHvxcSpecificConfig,
    ga_specific_config::GASpecificConfig, hvxc_specific_config::HvxcSpecificConfig,
    sls_specific_config::SLSSpecificConfig, ssc_specific_config::SSCSpecificConfig,
    structured_audio_specific_config::StructuredAudioSpecificConfig,
    tts_specific_config::TTSSpecificConfig,
};

pub mod audio_object_type;
pub mod reader;
pub mod sampling_frequency_index;
pub mod writer;

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_audio_specific_config")]
#[wire_scope(bits)]
#[wire_transient(audio_object_type_ext)]
#[wire_transient(mpeg_extension)]
#[wire_transient(als_fill_bits)]
pub struct AudioSpecificConfig {
    pub audio_object_type: AudioObjectType,
    pub sampling_frequency_index: SamplingFrequencyIndex, // 4 bits
    pub sampling_frequency: Option<u32>,                  // 24 bits
    pub channel_configuration: u8,                        // 4 bits
    #[wire(skip)]
    pub sbr_present_flag: i32,
    #[wire(skip)]
    pub ps_present_flag: i32,
    #[wire(skip)]
    pub extension_audio_object_type: AudioObjectType,
    pub extension_sampling_frequency_index: Option<SamplingFrequencyIndex>, // 4 bits
    pub extension_sampling_frequency: Option<u32>,                          // 24 bits
    pub extension_channel_configuration: Option<u8>,                        // 4 bits
    pub specific_config: SpecificConfig,
    pub ep_config: Option<EpConfig>,
    #[wire(hex)]
    pub sync_extension_type: Option<u16>, // 11 bits
    #[wire(skip)]
    pub sync_extension_audio_object_type: Option<AudioObjectType>,
    #[wire(rename = "sync_extension_5")]
    pub sync_extension_audio_object_type5: Option<SyncExtensionAudioObjectType5>,
    #[wire(rename = "sync_extension_22")]
    pub sync_extension_audio_object_type22: Option<SyncExtensionAudioObjectType22>,
}

/// MPEG-4 Audio channelConfiguration is an index, not the channel count.
/// Zero needs a program configuration or an object-specific declaration.
pub(crate) const fn indexed_channels(index: u8) -> Option<u8> {
    match index {
        1..=6 => Some(index),
        7 | 12 | 14 => Some(8),
        11 => Some(7),
        13 => Some(24),
        _ => None,
    }
}

impl AudioSpecificConfig {
    /// Duration of one raw data block in ticks of the declared output clock.
    /// Implicit extensions keep the core clock until the payload is decoded.
    /// Explicit SBR can double the sample count without changing wall time.
    pub fn output_samples_per_frame(&self) -> Option<u32> {
        let SpecificConfig::Ga(ga) = &self.specific_config else {
            return None;
        };
        if !matches!(
            self.audio_object_type,
            AudioObjectType::AACMain
                | AudioObjectType::AACLC
                | AudioObjectType::AACSSR
                | AudioObjectType::AACLTP
                | AudioObjectType::AACScalable
                | AudioObjectType::ERAACLC
                | AudioObjectType::ERAACLTP
                | AudioObjectType::ERAACScalable
        ) {
            return None;
        }
        Some(match crate::raw_data_block::LcConfig::try_from(self) {
            Ok(config) => config.output_samples_per_frame() as u32,
            Err(_) => ga.aac_core_samples(),
        })
    }

    /// Coded channels before extensions such as parametric stereo. Returns
    /// None when the raw configuration cannot establish a representable count.
    pub fn core_channels(&self) -> Option<u8> {
        if self.channel_configuration != 0 {
            return indexed_channels(self.channel_configuration);
        }
        match &self.specific_config {
            SpecificConfig::Ga(config) => config.program_config_element.as_ref()?.channels(),
            SpecificConfig::SLS(config) => config.program_config_element.as_ref()?.channels(),
            SpecificConfig::ALS { config, .. } => {
                u8::try_from(config.channels.checked_add(1)?).ok()
            }
            _ => None,
        }
    }

    pub fn parse(raw: &[u8]) -> AACCodecResult<Self> {
        let mut reader = MsbBitReader::new(raw);
        Self::decode_bits(&mut reader)
    }

    pub fn to_bytes(&self) -> AACCodecResult<Bytes> {
        let mut writer = MsbBitWriter::with_capacity(8);
        self.encode_bits(&mut writer)?;
        Ok(writer.into_bytes())
    }
}

impl WireInspect for AudioSpecificConfig {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.msb_bits(Self::F.bits, rem, Self::decode_bits_cursor)
    }
}

impl WireDecode for AudioSpecificConfig {
    type Error = AACCodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for AudioSpecificConfig {
    type Error = AACCodecError;

    fn encoded_size_hint(&self) -> usize {
        4
    }

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let bytes = self.to_bytes()?;
        writer.write_slice(&bytes);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum SpecificConfig {
    Ga(GASpecificConfig),
    Celp(CelpSpecificConfig),
    Hvxc(HvxcSpecificConfig),
    TTS(TTSSpecificConfig),
    StructuredAudio(StructuredAudioSpecificConfig),
    ErrorResilientCelp(ErrorResilientCelpSpecificConfig),
    ErrorResilientHvxc(ErrorResilientHvxcSpecificConfig),
    Parametric(),
    SSC(SSCSpecificConfig),
    Spatial {},
    Mpeg1_2 {
        extension: bool, // 1 bit
    },
    DST(DSTSpecificConfig),
    ALS {
        fill_bits: u8, // 5 bits
        config: ALSSpecificConfig,
    },
    SLS(SLSSpecificConfig),
    ELD(ELDSpecificConfig),
    SymbolicMusic(),
    Reserved,
}

#[derive(Debug, Clone, WireSchema)]
pub struct EpConfig {
    #[wire(rename = "ep_config_val")]
    pub ep_config: u8, // 2 bits
    // if ep_config == 2 || ep_config == 3 {
    #[wire(skip)]
    pub error_protection_specific_config: Option<ErrorProtectionSpecificConfig>,
    // }
    // if ep_config == 3 {
    pub direct_mapping: Option<bool>, // 1 bit
                                      //   if direct_mapping {
                                      //      TBD
                                      //   }
                                      // }
}

#[derive(Debug, Clone, WireSchema)]
pub struct SyncExtensionAudioObjectType5 {
    pub sbr_present_flag: bool, // 1 bit
    pub extension_sampling_frequency_index: Option<SamplingFrequencyIndex>, // 4 bits
    pub extension_sampling_frequency: Option<u32>, // 24 bits
    #[wire(hex)]
    pub sync_extension_type: Option<u16>, // 11 bits
    pub ps_present_flag: Option<bool>, // 1 bit
}

#[derive(Debug, Clone, WireSchema)]
pub struct SyncExtensionAudioObjectType22 {
    pub sbr_present_flag: bool, // 1 bit
    pub extension_sampling_frequency_index: Option<SamplingFrequencyIndex>, // 4 bits
    pub extension_sampling_frequency: Option<u32>, // 24 bits
    pub extension_channel_configuration: u8, // 4 bits
}
