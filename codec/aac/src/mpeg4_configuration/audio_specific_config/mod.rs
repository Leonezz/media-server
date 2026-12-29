//! @see: Information technology - Coding of audio-visual objects Part 3: Audio

use audio_object_type::AudioObjectType;
use bytes::{Buf, Bytes};
use sampling_frequency_index::{SamplingFrequency, SamplingFrequencyIndex};
use wire_codec::{
    BitCursor, BitEncode, ByteCursor, ByteReader, ByteWriter, InspectValues, MsbBitReader,
    MsbBitWriter, RefRole, StructSchema, ValueInfo, ValueKey, ValueStatus, ValueTable,
    WireCodecError, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::errors::{AACCodecError, AACCodecResult};

use super::{
    als_specific_config::ALSSpecificConfig,
    celp_specific_config::CelpSpecificConfig,
    dst_specific_config::DSTSpecificConfig,
    eld_specific_config::ELDSpecificConfig,
    error_protection_specific_config::ErrorProtectionSpecificConfig,
    error_resilient_celp_specific_config::ErrorResilientCelpSpecificConfig,
    error_resilient_hvxc_specific_config::ErrorResilientHvxcSpecificConfig,
    ga_specific_config::GASpecificConfig,
    hvxc_specific_config::HvxcSpecificConfig,
    sls_specific_config::SLSSpecificConfig,
    ssc_specific_config::SSCSpecificConfig,
    structured_audio_specific_config::StructuredAudioSpecificConfig,
    tts_specific_config::TTSSpecificConfig,
    usac_specific_config::{ExpectedLayout, ExpectedOutput, LayoutIndex, Speaker, UsacConfig},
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
    byte_alignment,
    doc = "Alignment at the end of an octet-bounded USAC AudioSpecificConfig."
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
    doc = "1-bit extension flag from MPEG_1_2_SpecificConfig() for Layer-1/2/3 object types."
)]
#[wire_transient(
    als_fill_bits,
    semantics = "1.6.3.15",
    doc = "5-bit fillBits field preceding ALSSpecificConfig() for Audio Lossless Coding (AOT 36)."
)]
#[wire_transient(
    sampling_frequency_index,
    semantics = "1.6.3.4",
    values = SamplingFrequencyIndex,
    doc = "4-bit index selecting the ASC rate, or 0xF when an explicit 24-bit rate follows."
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
    /// The output clock for USAC and the core clock for AAC. Only index 0xF carries an explicit rate.
    #[wire(unit = "Hz", semantics = "1.6.3.3")]
    pub sampling_frequency: SamplingFrequency,
    /// 4-bit predefined channel layout index (1..=7, 11..=14), or 0 when channels are signalled in specific_config.
    #[wire(semantics = "1.6.3.5", table = "Table 1.23")]
    pub channel_configuration: u8, // 4 bits
    /// Hierarchical SBR/PS output rate. The explicit 24-bit field follows extension index 0xF.
    #[wire(
        rename = "extension_sampling_frequency",
        unit = "Hz",
        semantics = "1.6.3.9",
        clause = "1.6.5"
    )]
    pub hierarchical_extension: Option<HierarchicalExtension>,
    /// 4-bit channel configuration override when the inner object type after explicit SBR/PS is ER BSAC (AOT 22).
    #[wire(semantics = "1.6.3.16")]
    pub extension_channel_configuration: Option<u8>, // 4 bits
    /// Object-type-specific decoder configuration payload selected by audio_object_type.
    pub specific_config: SpecificConfig,
    /// Error protection configuration present for error-resilient audio object types.
    #[wire(semantics = "1.6.3.6")]
    pub ep_config: Option<EpConfig>,
    /// 11-bit syncExtensionType marker for explicit backward-compatible extension signalling.
    #[wire(
        hex,
        semantics = "1.6.3.11",
        clause = "1.6.5",
        note = "0x2B7 introduces an explicit backward-compatible extensionAudioObjectType."
    )]
    pub sync_extension_type: Option<u16>, // 11 bits
    #[wire(skip)]
    pub sync_extension_audio_object_type: Option<AudioObjectType>,
    /// Explicit backward-compatible SBR (and optional PS) extension block for extensionAudioObjectType == 5.
    #[wire(rename = "sync_extension_5", clause = "1.6.5")]
    pub sync_extension_audio_object_type5: Option<SyncExtensionAudioObjectType5>,
    /// Explicit backward-compatible SBR and channel extension block for extensionAudioObjectType == 22 (ER BSAC).
    #[wire(rename = "sync_extension_22", clause = "1.6.5")]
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

fn usac_frequency(frequency: SamplingFrequency) -> AACCodecResult<u32> {
    frequency.clock_hz().ok_or(AACCodecError::InvalidSyntax(
        "invalid outer USAC sampling frequency",
    ))
}

// ISO/IEC 14496-3 Table 1.23 shares its assigned layouts with USAC
// Table 73 except 7.1 Top, which requires an explicit USAC speaker map.
fn usac_layout(channels: u8) -> AACCodecResult<ExpectedLayout> {
    use Speaker::*;
    Ok(match channels {
        0 => ExpectedLayout::FromConfig,
        14 => ExpectedLayout::Speakers(&[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SurroundLeft,
            SurroundRight,
            Lfe,
            TopFrontLeft,
            TopFrontRight,
        ]),
        index if indexed_channels(index).is_some() => {
            ExpectedLayout::Indexed(LayoutIndex::try_from(index)?)
        }
        _ => {
            return Err(AACCodecError::InvalidSyntax(
                "reserved outer USAC channel configuration",
            ));
        }
    })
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
            SpecificConfig::ELD(eld) => eld.retained_heap_bytes(),
            SpecificConfig::Usac(config) => config.retained_heap_bytes(),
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

    /// Typed callers may modify an ASC after parsing. Validate before
    /// exposing output properties, binding a raw reader or writing the first bit.
    pub(crate) fn check_ssr(&self) -> AACCodecResult<()> {
        if self.audio_object_type == AudioObjectType::AACSSR {
            let SpecificConfig::Ga(ga) = &self.specific_config else {
                return Err(AACCodecError::InvalidSyntax("mismatched SSR configuration"));
            };
            GASpecificConfig::check_frame_length(self.audio_object_type, ga.frame_length_flag)?;
        }
        Ok(())
    }

    /// Project and write only the ELD grammar selected by this ASC.
    fn checked_eld(&self) -> AACCodecResult<Option<&ELDSpecificConfig>> {
        match (&self.specific_config, self.audio_object_type) {
            (SpecificConfig::ELD(config), AudioObjectType::ERAACELD) => {
                config.validate_layout(self.channel_configuration)?;
                config.validate_extensions()?;
                Ok(Some(config))
            }
            (SpecificConfig::ELD(_), _) | (_, AudioObjectType::ERAACELD) => {
                Err(AACCodecError::InvalidSyntax("mismatched ELD configuration"))
            }
            _ => Ok(None),
        }
    }

    /// USAC carries its own SBR and spatial parameters. The enclosing
    /// ASC declares the output clock, never a second upsampling stage.
    fn checked_usac(&self) -> AACCodecResult<Option<&UsacConfig>> {
        match (&self.specific_config, self.audio_object_type) {
            (SpecificConfig::Usac(config), AudioObjectType::USAC) => {
                if self.hierarchical_extension.is_some()
                    || self.extension_channel_configuration.is_some()
                    || self.ep_config.is_some()
                    || self.sync_extension_type.is_some()
                    || self.sync_extension_audio_object_type.is_some()
                    || self.sync_extension_audio_object_type5.is_some()
                    || self.sync_extension_audio_object_type22.is_some()
                {
                    return Err(AACCodecError::InvalidSyntax(
                        "unexpected outer extension for USAC",
                    ));
                }
                ExpectedOutput {
                    hz: usac_frequency(self.sampling_frequency)?,
                    layout: usac_layout(self.channel_configuration)?,
                }
                .check(config)?;
                Ok(Some(config))
            }
            (SpecificConfig::Usac(_), _) | (_, AudioObjectType::USAC) => Err(
                AACCodecError::InvalidSyntax("mismatched USAC configuration"),
            ),
            _ => Ok(None),
        }
    }

    /// Output clock signalled by the ASC, independent of decoder support.
    /// Implicit extensions cannot be inferred until the media is decoded.
    pub fn output_sample_rate(&self) -> Option<u32> {
        self.check_ssr().ok()?;
        if let Some(usac) = self.checked_usac().ok()? {
            return Some(usac.frequency().hz());
        }
        let core = self.sampling_frequency.clock_hz()?;
        if let Some(eld) = self.checked_eld().ok()? {
            if self.signals_outer_extension() {
                return None;
            }
            return eld.output_rate(core);
        }
        let Some(rate) = self.sbr_frequency().ok()? else {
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

    /// Hierarchical and sync extensions of the general audio syntax
    /// cannot be applied to a low-delay core.
    pub(crate) fn signals_outer_extension(&self) -> bool {
        !matches!(self.sbr_frequency(), Ok(None)) || self.signals_ps() == Some(true)
    }

    /// Signalled output channels, including spatial decoding. USAC can
    /// carry additional channels without a speaker assignment.
    pub fn output_channels(&self) -> Option<u8> {
        self.check_ssr().ok()?;
        if let Some(usac) = self.checked_usac().ok()? {
            let count = usac.layout().channels();
            return (count != 0).then_some(count);
        }
        let core = self.core_channels()?;
        if let Some(eld) = self.checked_eld().ok()? {
            if self.signals_outer_extension() {
                return None;
            }
            let Some(spatial) = eld.spatial() else {
                return Some(core);
            };
            let (downmix, output) = spatial.tree().channels()?;
            return (downmix == core && spatial.sample_rate()? == self.output_sample_rate()?)
                .then_some(output);
        }
        if self.signals_ps() == Some(true) {
            return (core == 1 && self.sbr_frequency().ok()?.is_some()).then_some(2);
        }
        Some(core)
    }

    /// Transform length at the core clock, before replication or downscaling.
    pub(crate) fn core_samples_per_frame(&self) -> Option<u32> {
        self.check_ssr().ok()?;
        if let Some(usac) = self.checked_usac().ok()? {
            return Some(usac.frame_length().core_samples());
        }
        let low_delay = |short| if short { 480 } else { 512 };
        Some(match (&self.specific_config, self.audio_object_type) {
            (SpecificConfig::Ga(ga), AudioObjectType::ERAACLD) => low_delay(ga.frame_length_flag),
            (SpecificConfig::ELD(eld), AudioObjectType::ERAACELD) => {
                low_delay(eld.frame_length_flag)
            }
            (SpecificConfig::Ga(ga), aot) if aot.is_aac_core() => ga.aac_core_samples(),
            _ => return None,
        })
    }

    /// Duration of one raw data block in ticks of the declared output clock.
    /// Implicit extensions keep the core clock until the payload is decoded.
    /// Explicit SBR can double the sample count without changing wall time.
    pub fn output_samples_per_frame(&self) -> Option<u32> {
        if let Some(usac) = self.checked_usac().ok()? {
            return Some(usac.frame_length().output_samples());
        }
        let samples = self.core_samples_per_frame()?;
        // ELD downscaling can reduce the sample count. Divide only
        // after multiplying to preserve an exact fractional clock ratio.
        let ticks = u64::from(samples) * u64::from(self.output_sample_rate()?);
        let core = u64::from(self.sampling_frequency.clock_hz()?);
        if !ticks.is_multiple_of(core) {
            return None;
        }
        u32::try_from(ticks / core).ok()
    }

    /// Coded channels before extensions such as parametric stereo. Returns
    /// None when the raw configuration cannot establish a representable count.
    pub fn core_channels(&self) -> Option<u8> {
        if let Some(usac) = self.checked_usac().ok()? {
            return u8::try_from(usac.core_channels()).ok();
        }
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

    // A complete ASC owns the final alignment. Embedded readers must
    // leave the first bit of the following syntax untouched.
    fn decode_record(b: &mut impl BitCursor, size: usize) -> AACCodecResult<Self> {
        let asc = Self::decode_bits_cursor(b)?;
        if asc.audio_object_type == AudioObjectType::USAC {
            b.align_byte(Self::F.byte_alignment);
            if b.has_bits(8) {
                let trailing = b.available_bits_up_to(size.saturating_mul(8)) / 8;
                return Err(WireCodecError::TrailingBytes(trailing).into());
            }
        }
        Ok(asc)
    }

    pub fn parse(raw: &[u8]) -> AACCodecResult<Self> {
        Self::decode_record(&mut MsbBitReader::new(raw), raw.len())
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
        cursor.msb_bits(Self::F.bits, rem, |b| Self::decode_record(b, rem))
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
    Usac(UsacConfig),
    SymbolicMusic(),
    Reserved,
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
        semantics = "1.6.3.6",
        table = "Table 1.24",
        note = "Codes 0 and 1 group or separate the frame's error sensitivity instances. Codes 2 and 3 carry ErrorProtectionSpecificConfig()."
    )]
    pub ep_config: u8, // 2 bits
    /// Protection classes, interleaving and frame concatenation for epConfig 2 and 3.
    #[wire(syntax = "1.8.2.1", semantics = "1.8.3.1")]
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
    #[wire(unit = "Hz", semantics = "1.6.3.9")]
    pub extension_sampling_frequency: Option<SamplingFrequency>,
    /// Optional 11-bit nested syncExtensionType following SBR extension fields.
    #[wire(
        hex,
        clause = "1.6.6",
        note = "0x548 introduces explicit backward-compatible Parametric Stereo signalling."
    )]
    pub sync_extension_type: Option<u16>, // 11 bits
    /// 1-bit flag indicating that Parametric Stereo data is present when nested syncExtensionType is 0x548.
    #[wire(semantics = "1.6.3.14", clause = "1.6.6")]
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
    #[wire(unit = "Hz", semantics = "1.6.3.9")]
    pub extension_sampling_frequency: Option<SamplingFrequency>,
    /// 4-bit extended channel configuration for ER BSAC.
    #[wire(semantics = "1.6.3.16")]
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
