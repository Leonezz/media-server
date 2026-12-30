//! @see: Information technology - Coding of audio-visual objects Part 3: Audio

use audio_object_type::AudioObjectType;
use bytes::{Buf, Bytes};
use sampling_frequency_index::{SamplingFrequency, SamplingFrequencyIndex};
use wire_codec::{
    BitDecode, BitEncode, ByteCursor, ByteReader, ByteWriter, InspectValues, MsbBitReader,
    MsbBitWriter, RefRole, StructSchema, ValueInfo, ValueKey, ValueStatus, ValueTable, WireDecode,
    WireEncode, WireInspect, WireSchema,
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
#[cfg(test)]
mod frequency_tests;
pub mod reader;
pub mod sampling_frequency_index;
pub mod writer;

const SYNC_MARKER_BITS: u32 = 11;
const SYNC_EXTENSION_TYPE: u16 = 0x2b7;
const PS_SYNC_EXTENSION_TYPE: u16 = 0x548;

wire_codec::value_table! {
    ExtensionIdentifier, "aac.sync_extension_type", media_standards::ISO_14496_3_2019, "1.6.5",
    [
        (Exact(SYNC_EXTENSION_TYPE as u64), Assigned, "Extension configuration", "An extension audio object type follows."),
    ]
}

wire_codec::value_table! {
    PsExtensionIdentifier, "aac.sbr.sync_extension_type", media_standards::ISO_14496_3_2019, "1.6.6",
    [
        (Exact(PS_SYNC_EXTENSION_TYPE as u64), Assigned, "Parametric stereo", "The parametric stereo presence flag follows."),
    ]
}

/// Hierarchical signalling requires an extension rate before the inner object type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchicalExtension {
    Sbr(SamplingFrequency),
    Ps(SamplingFrequency),
}

impl HierarchicalExtension {
    pub const fn object_type(self) -> AudioObjectType {
        match self {
            Self::Sbr(_) => AudioObjectType::SBR,
            Self::Ps(_) => AudioObjectType::PS,
        }
    }

    pub const fn frequency(self) -> SamplingFrequency {
        match self {
            Self::Sbr(rate) | Self::Ps(rate) => rate,
        }
    }
}

/// MPEG-4 AudioSpecificConfig() decoder initialization record.
#[derive(Debug, Clone, WireSchema)]
#[wire(
    name = "aac_audio_specific_config",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "1.6.2.1",
    semantics = "1.6.3"
)]
#[wire_scope(
    bits,
    local,
    doc = "Bit-level AudioSpecificConfig() syntax carrying the object type and decoder configuration."
)]
#[wire_transient(
    audio_object_type_ext,
    syntax = "Table 1.20",
    semantics = "1.6.3.2",
    values = audio_object_type::AudioObjectTypeExt,
    note = "Present after escape code 31. The effective audio object type is 32 plus this six-bit value.",
    doc = "6-bit extended audio object type offset from GetAudioObjectType()."
)]
#[wire_transient(
    mpeg_extension,
    domain = Flag,
    doc = "Set when the MPEG-1/2 Audio layer configuration signals an extension."
)]
#[wire_transient(
    als_fill_bits,
    domain = Reserved,
    semantics = "1.6.3.15",
    doc = "5-bit fillBits field preceding ALSSpecificConfig() for Audio Lossless Coding (AOT 36)."
)]
#[wire_transient(
    sampling_frequency_index,
    semantics = "1.6.3.4",
    values = SamplingFrequencyIndex,
    doc = "4-bit index selecting the core sampling rate, or 0xF when an explicit 24-bit rate follows."
)]
#[wire_transient(
    extension_sampling_frequency_index,
    semantics = "1.6.3.8",
    clause = "1.6.5",
    values = SamplingFrequencyIndex,
    doc = "4-bit extension output sampling rate index for explicit hierarchical SBR/PS signalling (AOT 5 or 29)."
)]
pub struct AudioSpecificConfig {
    /// Base (or initial extension) MPEG-4 Audio Object Type from GetAudioObjectType().
    #[wire(syntax = "Table 1.20", semantics = "1.6.3.1", values = AudioObjectType)]
    pub audio_object_type: AudioObjectType,
    /// Core sampling frequency. The explicit 24-bit field is present only after index 0xF.
    #[wire(domain = Numeric, unit = "Hz", semantics = "1.6.3.3")]
    pub sampling_frequency: SamplingFrequency,
    /// 4-bit predefined channel layout index (1..=7, 11..=14), or 0 when channels are signalled in specific_config.
    #[wire(values = ChannelConfiguration, semantics = "1.6.3.5", table = "Table 1.23")]
    pub channel_configuration: u8, // 4 bits
    /// Hierarchical SBR/PS output rate. The explicit 24-bit field follows extension index 0xF.
    #[wire(
        domain = Numeric,
        rename = "extension_sampling_frequency",
        unit = "Hz",
        semantics = "1.6.3.9",
        clause = "1.6.5"
    )]
    pub hierarchical_extension: Option<HierarchicalExtension>,
    /// 4-bit channel configuration override when the inner object type after explicit SBR/PS is ER BSAC (AOT 22).
    #[wire(values = ChannelConfiguration, semantics = "1.6.3.16")]
    pub extension_channel_configuration: Option<u8>, // 4 bits
    /// Object-type-specific decoder configuration payload selected by audio_object_type.
    #[wire(domain = Structure)]
    pub specific_config: SpecificConfig,
    /// Error protection configuration present for error-resilient audio object types.
    #[wire(domain = Structure, semantics = "1.6.3.6")]
    pub ep_config: Option<EpConfig>,
    /// Eleven-bit extension identifier. Only 0x2B7 introduces an extension audio object type.
    #[wire(
        values = ExtensionIdentifier,
        hex,
        semantics = "1.6.3.11",
        clause = "1.6.5",
        note = "0x2B7 introduces an explicit backward-compatible extensionAudioObjectType."
    )]
    pub sync_extension_type: Option<u16>, // 11 bits
    #[wire(skip)]
    pub sync_extension_audio_object_type: Option<AudioObjectType>,
    /// Explicit backward-compatible SBR (and optional PS) extension block for extensionAudioObjectType == 5.
    #[wire(domain = Structure, rename = "sync_extension_5", clause = "1.6.5")]
    pub sync_extension_audio_object_type5: Option<SyncExtensionAudioObjectType5>,
    /// Explicit backward-compatible SBR and channel extension block for extensionAudioObjectType == 22 (ER BSAC).
    #[wire(domain = Structure, rename = "sync_extension_22", clause = "1.6.5")]
    pub sync_extension_audio_object_type22: Option<SyncExtensionAudioObjectType22>,
}

// The three-bit ADTS field shares only the first seven assigned layouts.
// Keep the wire labels and the channel counts used by both readers together.
macro_rules! channel_configurations {
    (
        common { $($code:literal => $count:literal, $label:literal, $summary:literal;)+ }
        asc_only { $($ext:literal => $extra_count:literal, $extra_label:literal, $extra_summary:literal;)+ }
    ) => {
        /// An index selects a speaker layout. Zero requires an object-specific configuration.
        pub(crate) const fn indexed_channels(index: u8) -> Option<u8> {
            match index {
                $($code => Some($count),)+
                $($ext => Some($extra_count),)+
                _ => None,
            }
        }

        wire_codec::value_table! {
            ChannelConfiguration, "aac.channel_configuration", media_standards::ISO_14496_3_2019, "Table 1.23",
            [
                (Exact(0), Assigned, "SpecificConfig", "The audio object type's configuration supplies the layout."),
                $((Exact($code), Assigned, $label, $summary),)+
                (Range(8, 10), Reserved, "Reserved", "Reserved MPEG-4 Audio channel configurations."),
                $((Exact($ext), Assigned, $extra_label, $extra_summary),)+
                (Exact(15), Reserved, "Reserved", "Reserved MPEG-4 Audio channel configuration."),
            ]
        }

        wire_codec::value_table! {
            pub(crate) AdtsChannelConfiguration, "aac.adts.channel_configuration", media_standards::ISO_14496_3_2019, "Table 1.23",
            [
                (Exact(0), Assigned, "No header layout", "The header leaves the layout unspecified. A program configuration element can supply it."),
                $((Exact($code), Assigned, $label, $summary),)+
            ]
        }
    };
}

channel_configurations! {
    common {
        1 => 1, "Mono", "Front center.";
        2 => 2, "Stereo", "Front left and right.";
        3 => 3, "3.0", "Front center and a front stereo pair.";
        4 => 4, "4.0", "Three front channels and rear center.";
        5 => 5, "5.0", "Three front channels and two surrounds.";
        6 => 6, "5.1", "Three front channels, two surrounds and LFE.";
        7 => 8, "7.1 Front", "Five front channels, two surrounds and LFE.";
    }
    asc_only {
        11 => 7, "6.1", "Three front channels, two surrounds, rear center and LFE.";
        12 => 8, "7.1 Back", "Three front channels, two surrounds, two rear surrounds and LFE.";
        13 => 24, "22.2", "Ten middle, nine upper and three lower channels plus two LFE channels.";
        14 => 8, "7.1 Top", "Three front channels, two surrounds, LFE and two front height channels.";
    }
}

impl AudioSpecificConfig {
    /// Logical storage owned by this configuration, excluding the inline struct.
    pub fn retained_heap_bytes(&self) -> usize {
        fn pce_bytes(pce: &super::program_config_element::ProgramConfigElement) -> usize {
            size_of_val(pce.front_channel_elements.as_slice())
                + size_of_val(pce.side_channel_elements.as_slice())
                + size_of_val(pce.back_channel_elements.as_slice())
                + size_of_val(pce.lfe_element_tag_select.as_slice())
                + size_of_val(pce.assoc_data_element_tag_select.as_slice())
                + size_of_val(pce.valid_cc_elements.as_slice())
                + pce.comment_field_data.len()
        }
        let specific = match &self.specific_config {
            SpecificConfig::Ga(ga) => ga.program_config_element.as_ref().map_or(0, pce_bytes),
            SpecificConfig::SLS(sls) => sls.program_config_element.as_ref().map_or(0, pce_bytes),
            SpecificConfig::StructuredAudio(sa) => sa.retained_heap_bytes(),
            SpecificConfig::ELD(eld) => {
                size_of_val(eld.eld_ext_data.as_slice())
                    + eld
                        .eld_ext_data
                        .iter()
                        .map(|ext| ext.other_byte.len())
                        .sum::<usize>()
                    + eld.ld_sbr.as_ref().map_or(0, |sbr| {
                        size_of_val(sbr.ld_sbr_header.sbr_headers.as_slice())
                    })
            }
            SpecificConfig::ALS { config, .. } => {
                config
                    .chan_pos
                    .as_ref()
                    .map_or(0, |v| size_of_val(v.as_slice()))
                    + config.orig_header.len()
                    + config.orig_trailer.len()
                    + config
                        .ra_unit_size
                        .as_ref()
                        .map_or(0, |v| size_of_val(v.as_slice()))
                    + config.aux_data.as_ref().map_or(0, |a| a.aux_data.len())
            }
            SpecificConfig::Celp(_)
            | SpecificConfig::Hvxc(_)
            | SpecificConfig::TTS(_)
            | SpecificConfig::ErrorResilientCelp(_)
            | SpecificConfig::ErrorResilientHvxc(_)
            | SpecificConfig::Parametric()
            | SpecificConfig::SSC(_)
            | SpecificConfig::Spatial {}
            | SpecificConfig::Mpeg1_2 { .. }
            | SpecificConfig::DST(_)
            | SpecificConfig::SymbolicMusic()
            | SpecificConfig::Reserved => 0,
        };
        let ep = self
            .ep_config
            .as_ref()
            .and_then(|e| e.error_protection_specific_config.as_ref())
            .map_or(0, |epc| {
                size_of_val(epc.predefined_sets.as_slice())
                    + epc
                        .predefined_sets
                        .iter()
                        .map(|set| {
                            size_of_val(set.class.as_slice())
                                + set.class_output_order.as_ref().map_or(0, Vec::len)
                        })
                        .sum::<usize>()
            });
        specific.saturating_add(ep)
    }

    /// Output clock signalled by the ASC, independent of decoder support.
    /// Implicit extensions cannot be inferred until the media is decoded.
    pub fn output_sample_rate(&self) -> Option<u32> {
        let core = self.sampling_frequency.clock_hz()?;
        let extension = self.sbr_frequency().ok()?;
        if let SpecificConfig::ELD(eld) = &self.specific_config {
            return core.checked_mul(eld.sampling_rate_factor());
        }
        let Some(rate) = extension else {
            return Some(core);
        };
        let output = rate.clock_hz()?;
        (output == core || core.checked_mul(2) == Some(output)).then_some(output)
    }

    // Validate the enclosing selectors before using or emitting a rate. An
    // inconsistent declaration must never silently fall back to the core.
    pub(crate) fn sbr_frequency(&self) -> AACCodecResult<Option<SamplingFrequency>> {
        let hierarchical = self.hierarchical_extension;
        if hierarchical.is_none()
            && matches!(
                self.audio_object_type,
                AudioObjectType::SBR | AudioObjectType::PS
            )
        {
            return Err(AACCodecError::InvalidSyntax(
                "hierarchical object type requires an extension rate and inner object type",
            ));
        }
        let needs_channels =
            hierarchical.is_some() && self.audio_object_type == AudioObjectType::ERBSAC;
        if self.extension_channel_configuration.is_some() != needs_channels
            || self
                .extension_channel_configuration
                .is_some_and(|ch| ch > 0xf)
        {
            return Err(AACCodecError::InvalidSyntax(
                "inconsistent hierarchical ER BSAC channel configuration",
            ));
        }

        let marker = self.sync_extension_type;
        if marker.is_some_and(|m| hierarchical.is_some() || m >= 1 << SYNC_MARKER_BITS)
            || (marker == Some(SYNC_EXTENSION_TYPE))
                != self.sync_extension_audio_object_type.is_some()
        {
            return Err(AACCodecError::InvalidSyntax(
                "inconsistent ASC sync extension marker",
            ));
        }
        match (
            self.sync_extension_audio_object_type,
            &self.sync_extension_audio_object_type5,
            &self.sync_extension_audio_object_type22,
        ) {
            (Some(AudioObjectType::SBR), Some(ext), None) => {
                ext.validate()?;
                Ok(ext.extension_sampling_frequency)
            }
            (Some(AudioObjectType::ERBSAC), None, Some(ext)) => {
                ext.validate()?;
                Ok(ext.extension_sampling_frequency)
            }
            (aot, None, None)
                if !matches!(aot, Some(AudioObjectType::SBR | AudioObjectType::ERBSAC)) =>
            {
                Ok(hierarchical.map(HierarchicalExtension::frequency))
            }
            _ => Err(AACCodecError::InvalidSyntax(
                "sync extension payload does not match object type",
            )),
        }
    }

    pub(crate) fn signals_ps(&self) -> Option<bool> {
        match self.hierarchical_extension {
            Some(HierarchicalExtension::Ps(_)) => Some(true),
            Some(HierarchicalExtension::Sbr(_)) => None,
            None => self
                .sync_extension_audio_object_type5
                .as_ref()
                .and_then(|ext| ext.ps_present_flag),
        }
    }

    /// Channel count after explicitly signalled parametric stereo.
    pub fn output_channels(&self) -> Option<u8> {
        let core = self.core_channels()?;
        if self.signals_ps() == Some(true) {
            return (core == 1 && self.sbr_frequency().ok()?.is_some()).then_some(2);
        }
        Some(core)
    }

    /// Duration of one raw data block in ticks of the declared output clock.
    /// Implicit extensions keep the core clock until the payload is decoded.
    /// Explicit SBR can double the sample count without changing wall time.
    pub fn output_samples_per_frame(&self) -> Option<u32> {
        let low_delay = |short| if short { 480 } else { 512 };
        let samples = match (&self.specific_config, self.audio_object_type) {
            (SpecificConfig::Ga(ga), AudioObjectType::ERAACLD) => low_delay(ga.frame_length_flag),
            (SpecificConfig::ELD(eld), AudioObjectType::ERAACELD) => {
                low_delay(eld.frame_length_flag)
            }
            (SpecificConfig::Ga(ga), aot) if aot.is_aac_core() => ga.aac_core_samples(),
            _ => return None,
        };
        samples.checked_mul(self.output_sample_rate()? / self.sampling_frequency.clock_hz()?)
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

wire_codec::value_table! {
    ErrorProtectionMode, "aac.ep_config", media_standards::ISO_14496_3_2019, "Table 1.24",
    [
        (Exact(0), Assigned, "Grouped", "One access unit groups all error sensitivity instances of the frame."),
        (Exact(1), Assigned, "Separate", "Each error sensitivity instance is carried in a separate access unit."),
        (Exact(2), Assigned, "Application mapping", "Use the error protection decoder with application-defined protection classes."),
        (Exact(3), Assigned, "Signalled mapping", "Use the error protection decoder with the mapping indicated by directMapping."),
    ]
}

struct DirectMapping;

static DIRECT_MAPPING: ValueTable = ValueTable::new(
    "aac.direct_mapping",
    &[media_standards::ISO_14496_3_2019.reference(RefRole::ValueTable, Some("Table 1.25"))],
    &[
        ValueInfo {
            key: ValueKey::Exact(0),
            label: "Reserved",
            summary: None,
            status: ValueStatus::Reserved,
            refs: &[],
        },
        ValueInfo {
            key: ValueKey::Exact(1),
            label: "Direct",
            summary: Some(
                "Each protection class corresponds to one error sensitivity category instance.",
            ),
            status: ValueStatus::Assigned,
            refs: &[],
        },
    ],
);

impl InspectValues for DirectMapping {
    const TABLE: &'static ValueTable = &DIRECT_MAPPING;
}

/// Error protection configuration tail of AudioSpecificConfig() for error-resilient object types.
#[derive(Debug, Clone, WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "1.6.2.1",
    semantics = "1.6.3"
)]
pub struct EpConfig {
    /// 2-bit error protection configuration selector.
    #[wire(
        rename = "ep_config_val",
        values = ErrorProtectionMode,
        semantics = "1.6.3.6",
        table = "Table 1.24",
        note = "Codes 0 and 1 group or separate the frame's error sensitivity instances. Codes 2 and 3 carry ErrorProtectionSpecificConfig()."
    )]
    pub ep_config: u8, // 2 bits
    /// Protection classes, interleaving and frame concatenation for epConfig 2 and 3.
    #[wire(domain = Structure, syntax = "1.8.2.1", semantics = "1.8.3.1")]
    pub error_protection_specific_config: Option<ErrorProtectionSpecificConfig>,
    /// 1-bit directMapping flag present when ep_config equals 3.
    #[wire(
        values = DirectMapping,
        semantics = "1.6.3.7",
        note = "One maps each protection class to one error sensitivity category instance. Zero is reserved."
    )]
    pub direct_mapping: Option<bool>, // 1 bit
}

impl EpConfig {
    fn check_mapping(value: bool) -> Result<bool, AACCodecError> {
        value.then_some(true).ok_or(AACCodecError::InvalidSyntax(
            "reserved directMapping value 0",
        ))
    }

    fn validate(&self) -> Result<(), AACCodecError> {
        match (
            self.ep_config,
            &self.error_protection_specific_config,
            self.direct_mapping,
        ) {
            (0 | 1, None, None) => Ok(()),
            (2, Some(config), None) => config.validate(),
            (3, Some(config), Some(mapping)) => {
                Self::check_mapping(mapping)?;
                config.validate()
            }
            _ => Err(AACCodecError::InvalidSyntax(
                "inconsistent error protection configuration",
            )),
        }
    }
}

/// Explicit backward-compatible SBR and optional PS sync extension (extensionAudioObjectType == 5).
#[derive(Debug, Clone, WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "1.6.2.1",
    semantics = "1.6.5"
)]
#[wire_transient(
    sbr_present_flag,
    domain = Flag,
    semantics = "1.6.3.12",
    doc = "1-bit flag indicating that SBR tool data is present in the stream."
)]
#[wire_transient(
    extension_sampling_frequency_index,
    semantics = "1.6.3.8",
    values = SamplingFrequencyIndex,
    doc = "4-bit SBR output sampling frequency index, present when sbr_present_flag is 1."
)]
pub struct SyncExtensionAudioObjectType5 {
    /// SBR output rate when present. The explicit 24-bit field follows extension index 0xF.
    #[wire(domain = Numeric, unit = "Hz", semantics = "1.6.3.9")]
    pub extension_sampling_frequency: Option<SamplingFrequency>,
    /// Nested extension identifier. Only 0x548 introduces the parametric stereo presence flag.
    #[wire(
        values = PsExtensionIdentifier,
        hex,
        clause = "1.6.6",
        note = "0x548 introduces explicit backward-compatible Parametric Stereo signalling."
    )]
    pub sync_extension_type: Option<u16>, // 11 bits
    /// 1-bit flag indicating that Parametric Stereo data is present when nested syncExtensionType is 0x548.
    #[wire(domain = Flag, semantics = "1.6.3.14", clause = "1.6.6")]
    pub ps_present_flag: Option<bool>, // 1 bit
}

/// Explicit backward-compatible SBR and channel sync extension for ER BSAC (extensionAudioObjectType == 22).
#[derive(Debug, Clone, WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "1.6.2.1",
    semantics = "1.6.5"
)]
#[wire_transient(
    sbr_present_flag,
    domain = Flag,
    semantics = "1.6.3.12",
    doc = "1-bit flag indicating that SBR tool data is present in the stream."
)]
#[wire_transient(
    extension_sampling_frequency_index,
    semantics = "1.6.3.8",
    values = SamplingFrequencyIndex,
    doc = "4-bit SBR output sampling frequency index, present when sbr_present_flag is 1."
)]
pub struct SyncExtensionAudioObjectType22 {
    /// SBR output rate when present. The explicit 24-bit field follows extension index 0xF.
    #[wire(domain = Numeric, unit = "Hz", semantics = "1.6.3.9")]
    pub extension_sampling_frequency: Option<SamplingFrequency>,
    /// 4-bit extended channel configuration for ER BSAC.
    #[wire(values = ChannelConfiguration, semantics = "1.6.3.16")]
    pub extension_channel_configuration: u8, // 4 bits
}

impl SyncExtensionAudioObjectType5 {
    fn validate(&self) -> AACCodecResult<()> {
        if (self.extension_sampling_frequency.is_none() && self.sync_extension_type.is_some())
            || self
                .sync_extension_type
                .is_some_and(|marker| marker >= 1 << SYNC_MARKER_BITS)
            || (self.sync_extension_type == Some(PS_SYNC_EXTENSION_TYPE))
                != self.ps_present_flag.is_some()
        {
            return Err(AACCodecError::InvalidSyntax(
                "inconsistent SBR/PS sync extension",
            ));
        }
        Ok(())
    }
}

impl SyncExtensionAudioObjectType22 {
    fn validate(&self) -> AACCodecResult<()> {
        if self.extension_channel_configuration > 0xf {
            return Err(AACCodecError::InvalidSyntax(
                "ER BSAC extension channel configuration exceeds 4 bits",
            ));
        }
        Ok(())
    }
}
