//! Leading syntax of an externally delimited AAC raw_data_block().
//! ISO/IEC 13818-7 §8.2.1. Remaining elements require entropy decoding.
mod routing;

use routing::Routing;
pub use routing::Speaker;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, InspectLabel, StructSchema, SyntaxNode, WireDecode,
    WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, SpecificConfig, audio_object_type::AudioObjectType,
        sampling_frequency_index::KnownFrequencyIndex,
    },
};

/// A checked AAC-LC configuration, available even without the synthesis feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LcConfig {
    sample_rate: u32,
    layout: u8,
    routing: Routing,
    samples_per_frame: usize,
    output_rate: Option<u32>,
    ps: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LcConfigError {
    #[error("expected an AAC-LC core with supported extension signalling")]
    Profile,
    #[error("unsupported AAC channel configuration {0}")]
    Channels(u8),
    #[error("no AAC scalefactor band layout for the configured sample rate")]
    SampleRate,
    #[error("AAC-LC stream depends on another core coder")]
    CoreCoder,
}

impl Diagnostic for LcConfigError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Profile => reason!("aac.lc_profile"),
            Self::Channels(index) => reason!("aac.lc_channels", index),
            Self::SampleRate => reason!("aac.lc_sample_rate"),
            Self::CoreCoder => reason!("aac.lc_core_coder"),
        })
    }
}

impl TryFrom<&AudioSpecificConfig> for LcConfig {
    type Error = LcConfigError;

    fn try_from(asc: &AudioSpecificConfig) -> Result<Self, Self::Error> {
        let SpecificConfig::Ga(ga) = &asc.specific_config else {
            return Err(LcConfigError::Profile);
        };
        if asc.audio_object_type != AudioObjectType::AACLC {
            return Err(LcConfigError::Profile);
        }
        if ga.depends_on_core_coder {
            return Err(LcConfigError::CoreCoder);
        }
        let layout = asc.channel_configuration;
        let sample_rate = asc
            .sampling_frequency
            .as_indexed()
            .map(KnownFrequencyIndex::hz)
            .ok_or(LcConfigError::SampleRate)?;
        let routing = if layout == 0 {
            let pce = ga
                .program_config_element
                .as_ref()
                .ok_or(LcConfigError::Channels(0))?;
            Routing::from_pce(pce, sample_rate)?
        } else {
            Routing::indexed(layout)?
        };
        let ps = asc.signals_ps();
        let sbr = asc
            .sbr_frequency()
            .map_err(|_| LcConfigError::SampleRate)?
            .is_some();
        let output_rate = if sbr {
            // The decoder needs a band table at twice the core rate. This
            // implementation limit does not change the clock in the ASC.
            if KnownFrequencyIndex::from_hz(sample_rate * 2).is_none() {
                return Err(LcConfigError::SampleRate);
            }
            Some(asc.output_sample_rate().ok_or(LcConfigError::SampleRate)?)
        } else {
            None
        };
        let config = Self {
            sample_rate,
            layout,
            routing,
            samples_per_frame: ga.aac_core_samples() as usize,
            output_rate,
            ps,
        };
        if config.has_ps() && (!sbr || !config.has_mono_core()) {
            return Err(LcConfigError::Profile);
        }
        Ok(config)
    }
}

impl LcConfig {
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
    pub(crate) fn channel(&self, index: usize, id: u8, tag: u8) -> Option<u8> {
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
    ) -> Result<(), LcConfigError> {
        let program = Routing::from_pce(pce, self.sample_rate)?;
        if program.speakers() != self.speakers() || (self.layout == 0 && program != self.routing) {
            return Err(LcConfigError::Channels(self.layout));
        }
        Ok(())
    }

    pub const fn samples_per_frame(self) -> usize {
        self.samples_per_frame
    }

    /// Explicit ASC signalling. In-band extensions can additionally be
    /// discovered when a decoder processes the first access units.
    pub const fn has_sbr(self) -> bool {
        self.output_rate.is_some()
    }

    pub const fn has_ps(self) -> bool {
        matches!(self.ps, Some(true))
    }

    #[cfg(feature = "decode")]
    pub(crate) fn allows_ps(&self) -> bool {
        self.ps != Some(false) && self.has_mono_core()
    }

    pub const fn output_sample_rate(self) -> u32 {
        match self.output_rate {
            Some(rate) => rate,
            None => self.sample_rate,
        }
    }

    pub const fn output_channels(self) -> usize {
        if self.has_ps() { 2 } else { self.channels() }
    }

    pub const fn output_samples_per_frame(self) -> usize {
        self.samples_per_frame * (self.output_sample_rate() / self.sample_rate) as usize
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

/// 3-bit syntactic element identifier (id_syn_ele) in raw_data_block().
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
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

impl ElementKind {
    pub(crate) const ALL: [Self; 8] = [
        Self::Single,
        Self::Pair,
        Self::Coupling,
        Self::LowFrequency,
        Self::Data,
        Self::ProgramConfig,
        Self::Fill,
        Self::End,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Single => "SCE",
            Self::Pair => "CPE",
            Self::LowFrequency => "LFE",
            Self::Coupling => "CCE",
            Self::Data => "DSE",
            Self::ProgramConfig => "PCE",
            Self::Fill => "FIL",
            Self::End => "END",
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
    domain = Flag,
    doc = "1-bit CPE flag indicating that both channels share one ics_info() and optional M/S stereo mask."
)]
#[wire_transient(
    ind_sw_cce_flag,
    domain = Flag,
    clause = "4.6.8.3",
    doc = "1-bit CCE flag indicating an independently switched (time-domain) coupling channel."
)]
#[wire_transient(
    data_byte_align_flag,
    domain = Flag,
    doc = "1-bit DSE flag indicating byte alignment before ancillary data bytes."
)]
#[wire_transient(
    count,
    domain = Numeric,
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
    domain = Reserved,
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
    #[wire(values = ElementKind, note = "0=SCE, 1=CPE, 2=CCE, 3=LFE, 4=DSE, 5=PCE, 6=FIL, 7=END.")]
    id_syn_ele: u8,
    /// 4-bit instance tag identifying this channel, data, or program-config element within its type.
    #[wire(domain = Identifier)]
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
        ElementKind::ALL[usize::from(self.id_syn_ele)].name()
    }

    pub fn starts_with_end(self) -> bool {
        self.id_syn_ele == 7
    }

    fn first_byte<B: BitCursor>(bits: &mut B) -> AACCodecResult<Self> {
        let f = &Self::F;
        let id = bits.u8_bits(f.id_syn_ele, Self::ID_BITS)?;
        let tag = match id {
            7 => {
                bits.u8_bits(f.byte_alignment, 5)?;
                None
            }
            6 => {
                bits.u8_bits(f.count, 4)?;
                bits.bit(f.element_data_prefix)?;
                None
            }
            _ => {
                let tag = bits.u8_bits(f.element_instance_tag, 4)?;
                bits.bit(match id {
                    1 => f.common_window,
                    2 => f.ind_sw_cce_flag,
                    4 => f.data_byte_align_flag,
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
            assert_eq!(id.value_info().unwrap().label, label);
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
