//! ISO/IEC 23003-3 USAC decoder configuration. This grammar is also used
//! outside an AudioSpecificConfig, e.g. in independently decodable frames.
//! Keep frame syntax and synthesis independent of configuration inspection.

mod elements;
mod extensions;
mod layout;
mod sbr;
mod spatial;
mod tables;
#[cfg(test)]
mod tests;

pub use elements::{Channel, ChannelPair, CoreConfig, Element};
pub use extensions::{
    ConfigExtension, ConfigExtensionType, ExtensionCode, ExtensionElement, ExtensionType, Octets,
    StreamId,
};
pub use layout::{ChannelConfig, Layout};
pub use sbr::{DefaultHeader, SbrConfig};
pub use spatial::{Mps212Config, Residual};
pub use tables::{
    Decorrelation, ElementType, FrameLength, Frequency, LayoutIndex, MpsResolution, Speaker,
    StereoConfig, TemporalShaping,
};

use crate::errors::{AACCodecError, AACCodecResult};
use bytes::Buf;
use elements::DecoderConfig;
use extensions::{Budget, ConfigExtensions};
use tables::FrequencyIndex;
use wire_codec::{
    BitCursor, BitDecode, BitEncode, BitInspect, BitRead, BitReadCursor, BitWrite, ByteCursor,
    ByteReader, ByteWriter, MsbBitWriter, StructSchema, WireCodecError, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

/// A checked configuration. Only the shared reader constructs it, so the
/// writer cannot see stale counts or fields selected by a different layout.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 7", semantics = "6.1.2")]
#[wire_scope(bits, local, doc = "Standalone octet-bounded USAC configuration.")]
#[wire_transient(
    byte_alignment,
    doc = "Alignment bits at the end of a standalone configuration."
)]
#[wire_transient(usac_sampling_frequency_index, values = FrequencyIndex, doc = "USAC output rate index or the explicit frequency escape.")]
#[wire_transient(channel_configuration_index, values = LayoutIndex, doc = "Predefined layout or an explicit speaker map.")]
#[wire_transient(
    usac_config_extension_present,
    doc = "A list of configuration extensions follows."
)]
pub struct UsacConfig {
    /// Output sampling frequency. Only an escape actually consumes 24 bits.
    #[wire(unit = "Hz")]
    usac_sampling_frequency: Frequency,
    /// Joint core frame size and SBR ratio.
    #[wire(values = FrameLength)]
    core_sbr_frame_length_index: FrameLength,
    /// Explicit speaker assignments for channel configuration zero.
    usac_channel_config: Layout,
    /// Decoder elements in payload order.
    usac_decoder_config: DecoderConfig,
    /// Optional trailing configuration records.
    usac_config_extension: Option<ConfigExtensions>,
}

impl UsacConfig {
    pub fn frequency(&self) -> Frequency {
        self.usac_sampling_frequency
    }
    pub fn frame_length(&self) -> FrameLength {
        self.core_sbr_frame_length_index
    }
    pub fn layout(&self) -> &Layout {
        &self.usac_channel_config
    }
    pub fn elements(&self) -> &[Element] {
        &self.usac_decoder_config.elements
    }
    pub fn extensions(&self) -> &[ConfigExtension] {
        self.usac_config_extension
            .as_ref()
            .map_or(&[], |list| list.records.as_slice())
    }

    /// Includes core channels without a speaker assignment. An MPS upmix
    /// can have fewer core channels than its rendered stereo output.
    pub fn core_channels(&self) -> usize {
        self.elements()
            .iter()
            .map(|e| usize::from(e.core_channels()))
            .sum()
    }
    /// All rendered channels, including any without a speaker assignment.
    pub fn element_channels(&self) -> usize {
        self.elements()
            .iter()
            .map(|e| usize::from(e.kind().channels()))
            .sum()
    }

    /// Output count when the complete program is determined. ISO/IEC
    /// 23003-3 §6.1.4 leaves the handling of unassigned channels to
    /// higher layers. Keep the mapping and element total separately.
    /// External MPEG Surround and SAOC signal their own rendering
    /// configuration (Table 17). The local channels are the downmix.
    pub fn output_channels(&self) -> Option<u8> {
        if self.elements().iter().any(|element| {
            matches!(element, Element::Extension(ext)
                if matches!(ext.usac_ext_element_type, ExtensionType::MpegSurround | ExtensionType::Saoc))
        }) {
            return None;
        }
        let assigned = self.layout().channels();
        (assigned != 0 && usize::from(assigned) == self.element_channels()).then_some(assigned)
    }

    pub fn retained_heap_bytes(&self) -> usize {
        self.usac_channel_config.retained_heap_bytes()
            + self.usac_decoder_config.retained_heap_bytes()
            + self
                .usac_config_extension
                .as_ref()
                .map_or(0, ConfigExtensions::retained_heap_bytes)
    }
}

impl BitDecode for UsacConfig {
    type Error = AACCodecError;
    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> AACCodecResult<Self> {
        Self::decode_traced_bits(&mut BitReadCursor::new(reader))
    }
}

impl BitInspect for UsacConfig {
    type Error = AACCodecError;
    fn decode_traced_bits<C: BitCursor>(b: &mut C) -> AACCodecResult<Self> {
        Self::read(b, None)
    }
}

/// ISO/IEC 23003-3, 6.1.2. A containing syntax may already declare
/// the output clock and speaker layout. A standalone Config has neither.
#[derive(Clone, Copy)]
pub(super) struct ExpectedOutput {
    pub(super) hz: u32,
    pub(super) layout: ExpectedLayout,
}

#[derive(Clone, Copy)]
pub(super) enum ExpectedLayout {
    FromConfig,
    Indexed(LayoutIndex),
    Speakers(&'static [Speaker]),
}

impl ExpectedOutput {
    fn check_frequency(self, actual: Frequency) -> AACCodecResult<()> {
        if self.hz != actual.hz() {
            return Err(AACCodecError::InvalidSyntax(
                "USAC output frequency disagrees with the enclosing configuration",
            ));
        }
        Ok(())
    }

    // The enclosing configuration describes the speaker assignment.
    // §6.1.4 permits further elements outside that assignment.
    fn check_layout(self, actual: &Layout) -> AACCodecResult<()> {
        let matches = match self.layout {
            ExpectedLayout::FromConfig => true,
            ExpectedLayout::Indexed(index) => match actual {
                Layout::Predefined(value) => *value == index,
                Layout::Explicit(map) => {
                    let expected = Layout::Predefined(index);
                    expected.channels() == actual.channels()
                        && map
                            .speakers()
                            .iter()
                            .enumerate()
                            .all(|(i, &speaker)| expected.speaker(i) == Some(speaker))
                }
            },
            ExpectedLayout::Speakers(speakers) => {
                usize::from(actual.channels()) == speakers.len()
                    && speakers
                        .iter()
                        .enumerate()
                        .all(|(i, &speaker)| actual.speaker(i) == Some(speaker))
            }
        };
        if !matches {
            return Err(AACCodecError::InvalidSyntax(
                "USAC speaker layout disagrees with the enclosing configuration",
            ));
        }
        Ok(())
    }

    pub(super) fn check(self, config: &UsacConfig) -> AACCodecResult<()> {
        self.check_frequency(config.frequency())?;
        self.check_layout(config.layout())
    }
}

impl UsacConfig {
    pub(super) fn read(
        b: &mut impl BitCursor,
        expected: Option<ExpectedOutput>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let usac_sampling_frequency = Frequency::read(
            b,
            f.usac_sampling_frequency_index,
            f.usac_sampling_frequency,
        )?;
        if let Some(output) = expected {
            output
                .check_frequency(usac_sampling_frequency)
                .map_err(|e| {
                    let field = match usac_sampling_frequency {
                        Frequency::Explicit(_) => f.usac_sampling_frequency,
                        _ => f.usac_sampling_frequency_index,
                    };
                    b.field_error(field, e)
                })?;
        }
        let core_sbr_frame_length_index =
            b.try_map_bits(f.core_sbr_frame_length_index, 3, |v| {
                FrameLength::try_from(v as u8)
            })?;
        let index = b.try_map_bits(f.channel_configuration_index, 5, |v| {
            LayoutIndex::try_from(v as u8)
        })?;
        let usac_channel_config = match index {
            LayoutIndex::Explicit => {
                Layout::Explicit(b.scope(f.usac_channel_config, ChannelConfig::read)?)
            }
            other => Layout::Predefined(other),
        };
        if let Some(output) = expected {
            output
                .check_layout(&usac_channel_config)
                .map_err(|e| b.field_error(f.channel_configuration_index, e))?;
        }
        let mut budget = Budget::default();
        let usac_decoder_config = b.scope(f.usac_decoder_config, |b| {
            DecoderConfig::read(
                b,
                core_sbr_frame_length_index,
                &usac_channel_config,
                &mut budget,
            )
        })?;
        let usac_config_extension = b
            .bit(f.usac_config_extension_present)?
            .then(|| {
                b.scope(f.usac_config_extension, |b| {
                    ConfigExtensions::read(b, &mut budget)
                })
            })
            .transpose()?;
        Ok(Self {
            usac_sampling_frequency,
            core_sbr_frame_length_index,
            usac_channel_config,
            usac_decoder_config,
            usac_config_extension,
        })
    }
}

impl BitEncode for UsacConfig {
    type Error = AACCodecError;
    fn encode_bits<W: BitWrite + ?Sized>(&self, w: &mut W) -> AACCodecResult<()> {
        self.usac_sampling_frequency.write(w)?;
        w.write_bits(3, u8::from(self.core_sbr_frame_length_index).into())?;
        self.usac_channel_config.write(w)?;
        self.usac_decoder_config.write(w)?;
        w.write_bit(self.usac_config_extension.is_some());
        if let Some(records) = &self.usac_config_extension {
            records.write(w)?;
        }
        Ok(())
    }
}

// A bounded Config() in AudioPreRoll is octet-sized. Inside an ASC the
// caller owns the remaining bits and uses BitInspect directly.
impl WireInspect for UsacConfig {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> AACCodecResult<Self> {
        let size = cursor.remaining();
        cursor.msb_bits(Self::F.bits, size, |b| {
            let config = Self::decode_traced_bits(b)?;
            b.align_byte(Self::F.byte_alignment);
            if b.has_bits(8) {
                let remaining = b.available_bits_up_to(size.saturating_mul(8)) / 8;
                return Err(WireCodecError::TrailingBytes(remaining).into());
            }
            Ok(config)
        })
    }
}
impl WireDecode for UsacConfig {
    type Error = AACCodecError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> AACCodecResult<Self> {
        Self::decode_wire(reader)
    }
}
impl WireEncode for UsacConfig {
    type Error = AACCodecError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> AACCodecResult<()> {
        let mut bits = MsbBitWriter::new();
        self.encode_bits(&mut bits)?;
        w.write_slice(&bits.into_bytes());
        Ok(())
    }
}
