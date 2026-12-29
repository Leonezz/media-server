//! Leading syntax of an externally delimited AAC raw_data_block().
//! ISO/IEC 13818-7 §8.2.1. Remaining elements require entropy decoding.
pub mod low_delay;
mod routing;

use routing::Routing;
pub use routing::Speaker;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, SyntaxNode, WireDecode, WireInspect,
    WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::mpeg4_configuration::program_config_element::ObjectType;
use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, SpecificConfig, audio_object_type::AudioObjectType,
        sampling_frequency_index::KnownFrequencyIndex,
    },
};

/// A checked synthesis configuration, available without linking the decoder.
/// Low-delay streams can carry SBR headers in the ASC. Ordered cores use
/// the channel configuration to determine the order of syntactic elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacCoreConfig {
    sample_rate: u32,
    layout: u8,
    routing: Routing,
    samples_per_frame: usize,
    profile: CoreProfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoreProfile {
    Main,
    Ssr,
    Ltp,
    Lc {
        output_rate: Option<u32>,
        ps: Option<bool>,
    },
    Ld,
    Eld {
        sbr: Option<low_delay::Replication>,
        spatial: Option<low_delay::Spatial>,
    },
}

impl CoreProfile {
    /// Program configurations and MPEG-4 ADTS use the same two-bit code.
    const fn program_type(self) -> Option<ObjectType> {
        match self {
            Self::Main => Some(ObjectType::AACMain),
            Self::Lc { .. } => Some(ObjectType::AACLC),
            Self::Ssr => Some(ObjectType::AACSSR),
            Self::Ltp => Some(ObjectType::AACLTP),
            Self::Ld | Self::Eld { .. } => None,
        }
    }
}

/// Low-delay streams have ordered elements and distinct syntax and synthesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowDelayProfile {
    Ld,
    Eld,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AacCoreConfigError {
    #[error("unsupported AAC core or extension signalling")]
    Profile,
    #[error("unsupported AAC channel configuration {0}")]
    Channels(u8),
    #[error("no AAC scalefactor band layout for the configured sample rate")]
    SampleRate,
    #[error("AAC stream depends on another core coder")]
    CoreCoder,
    #[error("unsupported AAC error protection or resilience tools")]
    ErrorProtection,
    #[error("unsupported AAC-ELD low-delay SBR configuration")]
    LowDelaySbr,
    #[error("unsupported AAC-ELD low-delay MPEG Surround")]
    LowDelaySurround,
    #[error("unsupported AAC-ELD configuration extension")]
    EldExtension,
}

impl Diagnostic for AacCoreConfigError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            // Preserve the public reason keys used by existing probe clients.
            Self::Profile => reason!("aac.lc_profile"),
            Self::Channels(index) => reason!("aac.lc_channels", index),
            Self::SampleRate => reason!("aac.lc_sample_rate"),
            Self::CoreCoder => reason!("aac.lc_core_coder"),
            Self::ErrorProtection => reason!("aac.error_protection"),
            Self::LowDelaySbr => reason!("aac.eld_ld_sbr"),
            Self::LowDelaySurround => reason!("aac.eld_ld_mps"),
            Self::EldExtension => reason!("aac.eld_extension"),
        })
    }
}

impl TryFrom<&AudioSpecificConfig> for AacCoreConfig {
    type Error = AacCoreConfigError;

    fn try_from(asc: &AudioSpecificConfig) -> Result<Self, Self::Error> {
        // The gain controls can be inspected without an SSR filterbank.
        if asc.audio_object_type == AudioObjectType::AACSSR {
            return Err(AacCoreConfigError::Profile);
        }
        let core = Self::grammar(asc)?;
        if let Some(spatial) = core.spatial() {
            spatial.check_render(core)?;
        }
        Ok(core)
    }
}

impl AacCoreConfig {
    /// Shared entry for the syntax reader and the synthesis capability check.
    pub(crate) fn grammar(asc: &AudioSpecificConfig) -> Result<Self, AacCoreConfigError> {
        let kind = asc.audio_object_type;
        if !RawDataBlockPrefix::matches_config(asc) {
            return Self::ordered(low_delay::layout(asc)?);
        }
        let SpecificConfig::Ga(ga) = &asc.specific_config else {
            return Err(AacCoreConfigError::Profile);
        };
        asc.check_ssr().map_err(|_| AacCoreConfigError::Profile)?;
        if ga.depends_on_core_coder {
            return Err(AacCoreConfigError::CoreCoder);
        }
        let sample_rate = Self::indexed_core_rate(asc)?;
        let layout = asc.channel_configuration;
        let profile = match kind {
            AudioObjectType::AACLC => Self::lc_profile(asc, sample_rate)?,
            _ if asc.signals_outer_extension() || asc.ep_config.is_some() => {
                return Err(AacCoreConfigError::Profile);
            }
            AudioObjectType::AACMain => CoreProfile::Main,
            AudioObjectType::AACSSR => CoreProfile::Ssr,
            AudioObjectType::AACLTP => CoreProfile::Ltp,
            _ => return Err(AacCoreConfigError::Profile),
        };
        let routing = if layout == 0 {
            let pce = ga
                .program_config_element
                .as_ref()
                .ok_or(AacCoreConfigError::Channels(0))?;
            Routing::from_pce(pce, sample_rate, profile)?
        } else {
            Routing::indexed(layout)?
        };
        let config = Self {
            sample_rate,
            layout,
            routing,
            samples_per_frame: ga.aac_core_samples() as usize,
            profile,
        };
        if config.has_ps() && (!config.has_sbr() || !config.has_mono_core()) {
            return Err(AacCoreConfigError::Profile);
        }
        Ok(config)
    }

    fn lc_profile(
        asc: &AudioSpecificConfig,
        sample_rate: u32,
    ) -> Result<CoreProfile, AacCoreConfigError> {
        let ps = asc.signals_ps();
        let sbr = asc
            .sbr_frequency()
            .map_err(|_| AacCoreConfigError::SampleRate)?
            .is_some();
        let output_rate = if sbr {
            // The decoder needs a band table at twice the core rate. This
            // implementation limit does not change the clock in the ASC.
            if KnownFrequencyIndex::from_hz(sample_rate * 2).is_none() {
                return Err(AacCoreConfigError::SampleRate);
            }
            Some(
                asc.output_sample_rate()
                    .ok_or(AacCoreConfigError::SampleRate)?,
            )
        } else {
            None
        };
        Ok(CoreProfile::Lc { output_rate, ps })
    }

    /// AAC Main updates its frequency predictors even when a mask is absent.
    pub const fn is_main(self) -> bool {
        matches!(self.profile, CoreProfile::Main)
    }

    /// SSR uses four PQF subbands and a separate gain control syntax.
    #[cfg(feature = "decode")]
    pub(crate) const fn is_ssr(self) -> bool {
        matches!(self.profile, CoreProfile::Ssr)
    }

    /// AAC LTP uses an independent time-domain history per channel.
    pub const fn is_ltp(self) -> bool {
        matches!(self.profile, CoreProfile::Ltp)
    }

    #[cfg(feature = "decode")]
    pub(crate) const fn program_type(self) -> Option<ObjectType> {
        self.profile.program_type()
    }

    // Every accepted clock must identify a band table exactly.
    fn indexed_core_rate(asc: &AudioSpecificConfig) -> Result<u32, AacCoreConfigError> {
        asc.sampling_frequency
            .as_indexed()
            .map(KnownFrequencyIndex::hz)
            .ok_or(AacCoreConfigError::SampleRate)
    }

    /// Syntax inspection also accepts spatial layouts whose parameters
    /// are known but whose output cannot yet be synthesized.
    fn ordered(framing: low_delay::Layout<'_>) -> Result<Self, AacCoreConfigError> {
        let asc = framing.asc;
        let layout = asc.channel_configuration;
        let sample_rate = Self::indexed_core_rate(asc)?;
        let routing = Routing::indexed(layout)?;
        let profile = match &asc.specific_config {
            SpecificConfig::ELD(eld) => {
                let sbr = if let Some(sbr) = &eld.ld_sbr {
                    // Diagnose malformed headers at their owner before
                    // deriving an output clock from the whole configuration.
                    let elements = low_delay::sbr_elements(sbr, &routing, sample_rate)?;
                    Some(low_delay::Replication {
                        elements,
                        output_rate: asc
                            .output_sample_rate()
                            .ok_or(AacCoreConfigError::SampleRate)?,
                    })
                } else {
                    None
                };
                CoreProfile::Eld {
                    sbr,
                    spatial: framing.spatial,
                }
            }
            _ => CoreProfile::Ld,
        };
        Ok(Self {
            sample_rate,
            layout,
            routing,
            samples_per_frame: asc
                .core_samples_per_frame()
                .ok_or(AacCoreConfigError::SampleRate)? as usize,
            profile,
        })
    }

    pub const fn low_delay(self) -> Option<LowDelayProfile> {
        match self.profile {
            CoreProfile::Ld => Some(LowDelayProfile::Ld),
            CoreProfile::Eld { .. } => Some(LowDelayProfile::Eld),
            CoreProfile::Main | CoreProfile::Ssr | CoreProfile::Ltp | CoreProfile::Lc { .. } => {
                None
            }
        }
    }

    #[cfg(feature = "decode")]
    pub(crate) fn ld_sbr_elements(&self) -> impl Iterator<Item = &low_delay::SbrElement> {
        let all: &[Option<_>] = match &self.profile {
            CoreProfile::Eld { sbr: Some(sbr), .. } => &sbr.elements,
            _ => &[],
        };
        all.iter().flatten()
    }

    /// Filterbank warm-up only. A core with ordered replay can also need
    /// older predictors. LC and LD first restore the window shape, then the overlap.
    pub const fn core_preroll(self) -> usize {
        match self.low_delay() {
            Some(LowDelayProfile::Eld) => 3,
            _ => 2,
        }
    }

    #[cfg(feature = "decode")]
    pub(crate) fn ordered_element(&self, index: usize) -> Option<ElementKind> {
        self.routing.element(index)
    }

    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    pub const fn channels(self) -> usize {
        self.routing.channels()
    }

    // Both explicit and in-band PS operate on a single front SCE. A PCE
    // may describe that same core without using channelConfiguration 1.
    pub(crate) fn has_mono_core(&self) -> bool {
        self.speakers() == [Speaker::FrontCenter]
    }

    /// Core speakers in output PCM order, before parametric stereo.
    pub fn speakers(&self) -> &[Speaker] {
        self.routing.speakers()
    }

    /// Original channelConfiguration index. Zero denotes a PCE, whose
    /// actual positions are available through `speakers()`.
    pub const fn layout(self) -> u8 {
        self.layout
    }

    #[cfg(feature = "decode")]
    pub(crate) fn channel(&self, index: usize, id: ElementKind, tag: Option<u8>) -> Option<u8> {
        self.routing.channel(index, id, tag)
    }

    #[cfg(feature = "decode")]
    pub(crate) fn accepts_coupling(&self, tag: u8, independent: bool) -> bool {
        self.layout != 0 || self.routing.declares_coupling(tag, independent)
    }

    #[cfg(feature = "decode")]
    pub(crate) fn validate_program(
        &self,
        pce: &crate::mpeg4_configuration::program_config_element::ProgramConfigElement,
    ) -> Result<(), AacCoreConfigError> {
        let program = Routing::from_pce(pce, self.sample_rate, self.profile)?;
        if program.speakers() != self.speakers() || (self.layout == 0 && program != self.routing) {
            return Err(AacCoreConfigError::Channels(self.layout));
        }
        Ok(())
    }

    pub const fn samples_per_frame(self) -> usize {
        self.samples_per_frame
    }

    /// Explicit ASC signalling. In-band extensions can additionally be
    /// discovered when a decoder processes the first access units.
    pub const fn has_sbr(self) -> bool {
        matches!(
            self.profile,
            CoreProfile::Lc {
                output_rate: Some(_),
                ..
            } | CoreProfile::Eld { sbr: Some(_), .. }
        )
    }

    /// ELD has a starting header for every full-range element in the ASC.
    /// An in-band replacement remains active across later headerless blocks.
    pub const fn has_ld_sbr(self) -> bool {
        matches!(self.profile, CoreProfile::Eld { sbr: Some(_), .. })
    }

    /// Both prediction tools need a continuous synthesis history. Reading
    /// their raw controls alone does not depend on earlier blocks.
    #[cfg(feature = "decode")]
    pub fn needs_ordered_replay(&self) -> bool {
        self.is_main() || self.is_ltp() || self.needs_ordered_syntax()
    }

    /// LD-SBR can replace an ASC grid in-band. In multi-element HE-AAC,
    /// distinct elements can receive their frequency headers in different
    /// blocks. LD-MPS also predicts across blocks without SBR. None of
    /// these cases can be primed from one candidate in isolation.
    #[cfg(feature = "decode")]
    pub(crate) fn needs_ordered_syntax(&self) -> bool {
        self.has_ld_mps()
            || self.has_ld_sbr()
            || (self.has_sbr() && self.ordered_element(1).is_some())
    }

    pub(crate) const fn spatial(self) -> Option<low_delay::Spatial> {
        match self.profile {
            CoreProfile::Eld { spatial, .. } => spatial,
            _ => None,
        }
    }

    /// The front single-channel element is a downmix for two outputs.
    pub const fn has_ld_mps(self) -> bool {
        self.spatial().is_some()
    }

    /// Number of spatial slots in one checked low-delay block.
    pub fn ld_mps_slots(self) -> Option<usize> {
        self.spatial().map(|spatial| usize::from(spatial.slots))
    }

    /// Translate an MP4 edit into PCM coordinates at the native output
    /// clock. LD-SBR supplies the subbands directly, including for 2-1-2.
    /// Without replication the downmix passes through both spatial banks.
    pub fn ld_synthesis_delay(self) -> Option<u32> {
        if self.has_ld_sbr() {
            const CORE_SLOT: u32 = 32;
            Some(CORE_SLOT * (self.output_sample_rate() / self.sample_rate()))
        } else if self.has_ld_mps() {
            const FILTER_DELAY_SLOTS: u32 = 4;
            Some(FILTER_DELAY_SLOTS * low_delay::Spatial::bands(self.output_sample_rate()) as u32)
        } else {
            None
        }
    }

    pub const fn has_ps(self) -> bool {
        matches!(self.profile, CoreProfile::Lc { ps: Some(true), .. })
    }

    #[cfg(feature = "decode")]
    pub(crate) fn allows_ps(&self) -> bool {
        matches!(
            self.profile,
            CoreProfile::Lc {
                ps: None | Some(true),
                ..
            }
        ) && self.has_mono_core()
    }

    pub const fn output_sample_rate(self) -> u32 {
        match self.profile {
            CoreProfile::Lc {
                output_rate: Some(rate),
                ..
            } => rate,
            CoreProfile::Eld { sbr: Some(sbr), .. } => sbr.output_rate,
            _ => self.sample_rate,
        }
    }

    pub const fn output_channels(self) -> usize {
        if self.has_ps() || self.has_ld_mps() {
            2
        } else {
            self.channels()
        }
    }

    pub const fn output_samples_per_frame(self) -> usize {
        self.samples_per_frame * (self.output_sample_rate() / self.sample_rate) as usize
    }
}

/// 3-bit syntactic element identifier (id_syn_ele) in raw_data_block().
#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    table = "aac.id_syn_ele",
    spec = media_standards::ISO_14496_3_2019,
    clause = "4.4.2.1"
)]
pub(crate) enum ElementKind {
    /// Single channel element (ID_SCE).
    #[inspect(value = 0, label = "SCE")]
    Single,
    /// Channel pair element (ID_CPE).
    #[inspect(value = 1, label = "CPE")]
    Pair,
    /// Coupling channel element (ID_CCE).
    #[inspect(value = 2, label = "CCE")]
    Coupling,
    /// Low-frequency enhancement channel element (ID_LFE).
    #[inspect(value = 3, label = "LFE")]
    LowFrequency,
    /// Data stream element (ID_DSE).
    #[inspect(value = 4, label = "DSE")]
    Data,
    /// Program config element (ID_PCE).
    #[inspect(value = 5, label = "PCE")]
    ProgramConfig,
    /// Fill element (ID_FIL).
    #[inspect(value = 6, label = "FIL")]
    Fill,
    /// Raw data block terminator (ID_END).
    #[inspect(value = 7, label = "END")]
    End,
}

use ElementKind::{LowFrequency, Pair, Single};

impl ElementKind {
    pub(crate) const ALL: [Self; 8] = [
        Single,
        Pair,
        Self::Coupling,
        LowFrequency,
        Self::Data,
        Self::ProgramConfig,
        Self::Fill,
        Self::End,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Single => "SCE",
            Pair => "CPE",
            LowFrequency => "LFE",
            Self::Coupling => "CCE",
            Self::Data => "DSE",
            Self::ProgramConfig => "PCE",
            Self::Fill => "FIL",
            Self::End => "END",
        }
    }
}

/// Externally delimited AAC raw_data_block() unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "aac_raw_data_block",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.1",
    semantics = "4.5.2.1",
    reference(spec = media_standards::ISO_13818_7_2004, clause = "8.2.1", role = syntax)
)]
#[wire_scope(
    elements,
    doc = "Stable container scope covering the syntactic elements of one raw_data_block(), replaceable with full decoded AAC syntax."
)]
pub struct RawDataBlockUnit(#[wire(skip)] pub RawDataBlockPrefix);

impl RawDataBlockUnit {
    pub fn is_contextual(node: &SyntaxNode) -> bool {
        node.desc == Self::F.elements.descriptor()
    }
}

impl WireInspect for RawDataBlockUnit {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> AACCodecResult<Self> {
        c.scope(Self::F.elements, RawDataBlockPrefix::decode_wire)
            .map(Self)
    }
}

impl WireDecode for RawDataBlockUnit {
    type Error = AACCodecError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> AACCodecResult<Self> {
        Self::decode_wire(c)
    }
}

/// Two-bit ms_mask_present in a shared ICS header, ISO/IEC 14496-3:2019 §4.5.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "aac.ms_mask_present", spec = media_standards::ISO_14496_3_2019, clause = "4.5.2")]
#[repr(u8)]
pub enum MsMask {
    #[inspect(value = 0)]
    None = 0,
    #[inspect(value = 1)]
    PerBand = 1,
    #[inspect(value = 2)]
    All = 2,
}

impl TryFrom<u8> for MsMask {
    type Error = AACCodecError;
    fn try_from(value: u8) -> AACCodecResult<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::PerBand),
            2 => Ok(Self::All),
            _ => Err(AACCodecError::InvalidSyntax("reserved ms_mask_present")),
        }
    }
}

/// Leading syntax of an externally delimited AAC raw_data_block().
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "aac_raw_data_block",
    id = "aac_raw_data_block_prefix",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.1",
    semantics = "4.5.2.1",
    reference(spec = media_standards::ISO_13818_7_2004, clause = "8.2.1", role = syntax)
)]
#[wire_scope(
    first_element,
    local,
    doc = "First byte of the leading syntactic element in a raw data block."
)]
#[wire_transient(
    common_window,
    doc = "1-bit CPE flag indicating that both channels share one ics_info() and optional M/S stereo mask."
)]
#[wire_transient(
    ind_sw_cce_flag,
    clause = "4.6.8.3",
    doc = "1-bit CCE flag indicating an independently switched (time-domain) coupling channel."
)]
#[wire_transient(
    data_byte_align_flag,
    doc = "1-bit DSE flag indicating byte alignment before ancillary data bytes."
)]
#[wire_transient(
    count,
    unit = "bytes",
    doc = "4-bit FIL byte count (15 signals an 8-bit esc_count extension)."
)]
#[wire_transient(
    element_data_prefix,
    local,
    doc = "First element payload bit at the end of the leading byte."
)]
#[wire_transient(
    byte_alignment,
    doc = "5 alignment bits following a leading ID_END (7) element in the first byte."
)]
#[wire_transient(
    coded_data,
    local,
    doc = "Remaining coded bytes of raw_data_block() following its first byte."
)]
#[wire_transient(
    trailing_data,
    local,
    doc = "Trailing bytes present after a leading ID_END element and its byte alignment."
)]
pub struct RawDataBlockPrefix {
    /// 3-bit syntactic element identifier selecting the leading element type.
    #[wire(values = ElementKind)]
    id_syn_ele: ElementKind,
    /// 4-bit instance tag identifying this channel, data, or program-config element within its type.
    pub element_instance_tag: Option<u8>,
}

impl RawDataBlockPrefix {
    pub const ID_BITS: u32 = 3;

    /// Error-resilient object types have their own element ordering.
    pub fn matches_config(config: &AudioSpecificConfig) -> bool {
        matches!(
            config.audio_object_type,
            AudioObjectType::AACMain
                | AudioObjectType::AACLC
                | AudioObjectType::AACSSR
                | AudioObjectType::AACLTP
        )
    }

    pub fn element_name(self) -> &'static str {
        self.id_syn_ele.name()
    }

    pub fn starts_with_end(self) -> bool {
        self.id_syn_ele == ElementKind::End
    }

    fn first_byte<B: BitCursor>(bits: &mut B) -> AACCodecResult<Self> {
        let f = &Self::F;
        let id = bits.try_map_bits(f.id_syn_ele, Self::ID_BITS, |v| {
            Ok::<_, AACCodecError>(ElementKind::ALL[v as usize])
        })?;
        let tag = match id {
            ElementKind::End => {
                bits.u8_bits(f.byte_alignment, 5)?;
                None
            }
            ElementKind::Fill => {
                bits.u8_bits(f.count, 4)?;
                bits.bit(f.element_data_prefix)?;
                None
            }
            _ => {
                let tag = bits.u8_bits(f.element_instance_tag, 4)?;
                bits.bit(match id {
                    Pair => f.common_window,
                    ElementKind::Coupling => f.ind_sw_cce_flag,
                    ElementKind::Data => f.data_byte_align_flag,
                    _ => f.element_data_prefix,
                })?;
                Some(tag)
            }
        };
        Ok(Self {
            id_syn_ele: id,
            element_instance_tag: tag,
        })
    }
}

impl WireInspect for RawDataBlockPrefix {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> AACCodecResult<Self> {
        let f = &Self::F;
        let prefix = c.msb_fields::<1, _, _, _, _>(f.first_element, Self::first_byte)?;
        if c.remaining() != 0 {
            let field = if prefix.starts_with_end() {
                f.trailing_data
            } else {
                f.coded_data
            };
            if C::TRACING {
                c.remaining_bytes(field);
            } else {
                c.advance(field, c.remaining())?;
            }
        }
        Ok(prefix)
    }
}

impl WireDecode for RawDataBlockPrefix {
    type Error = AACCodecError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> AACCodecResult<Self> {
        Self::decode_wire(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    #[test]
    fn first_element_and_remainder_cover_the_externally_delimited_block() {
        for (first, label, tag, last) in [
            (0x0a, "SCE", Some(5), "element_data_prefix"),
            (0x27, "CPE", Some(3), "common_window"),
            (0x40, "CCE", Some(0), "ind_sw_cce_flag"),
            (0x61, "LFE", Some(0), "element_data_prefix"),
            (0x89, "DSE", Some(4), "data_byte_align_flag"),
            (0xa2, "PCE", Some(1), "element_data_prefix"),
            (0xc0, "FIL", None, "element_data_prefix"),
            (0xe0, "END", None, "byte_alignment"),
        ] {
            let data = Bytes::copy_from_slice(&[first, 0x2b, 0x44]);
            let plain = RawDataBlockPrefix::decode_exact(data.clone()).unwrap();
            let report = RawDataBlockPrefix::inspect_bytes(data);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(
                (plain.element_name(), plain.element_instance_tag),
                (label, tag)
            );
            let tree = report.tree;
            let id = tree.find_by_path("first_element.id_syn_ele").unwrap();
            assert_eq!(id.value, SyntaxValue::UInt(u64::from(first >> 5)));
            assert_eq!(id.span.wire_bits(), 3);
            let tail = tree.find_by_path(last).unwrap();
            assert_eq!(tail.span.end, BitPos::new(1, 0));
            assert_eq!(tree.node_at_bit(BitPos::new(0, 7)), BitHit::Node(tail.id));
            let middle = if plain.starts_with_end() {
                None
            } else {
                Some(
                    tree.find_by_path(if tag.is_some() {
                        "element_instance_tag"
                    } else {
                        "count"
                    })
                    .unwrap(),
                )
            };
            if let Some(middle) = middle {
                assert_eq!(id.span.end, middle.span.start);
                assert_eq!(middle.span.end, tail.span.start);
            } else {
                assert_eq!(id.span.end, tail.span.start);
            }
            let rest = if plain.starts_with_end() {
                "trailing_data"
            } else {
                "coded_data"
            };
            let remainder = tree.find_by_path(rest).unwrap();
            assert_eq!(remainder.span.byte_range(), 1..3);
            assert!(remainder.semantics().refs().next().is_none());
            assert!(
                id.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::ISO_14496_3_2019)
            );
        }
        let empty = RawDataBlockPrefix::inspect_slice(&[]);
        assert!(RawDataBlockPrefix::decode_exact(&[][..]).is_err());
        assert!(empty.parsed.is_err() && !empty.tree.diagnostics.is_empty());
    }
}
