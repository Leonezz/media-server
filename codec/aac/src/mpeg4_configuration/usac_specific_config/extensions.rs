//! USAC configuration records are octet-counted even when unaligned. The
//! syntax of MPEG Surround, SAOC and MPEG-D DRC belongs to those layers.
use crate::errors::{AACCodecError, AACCodecResult};
use std::{fmt, num::NonZeroU32};
use wire_codec::{BitCursor, BitWrite, EscapedValueWidths, FieldSpec, InspectLabel, WireSchema};

pub(super) const EXTENDED: EscapedValueWidths = EscapedValueWidths::try_new(4, 8, 16).unwrap();
const DEFAULT_LENGTH: EscapedValueWidths = EscapedValueWidths::try_new(8, 16, 0).unwrap();
const CONFIG_COUNT: EscapedValueWidths = EscapedValueWidths::try_new(2, 4, 8).unwrap();
const STREAM_ID_OCTETS: usize = size_of::<u16>();
const MAX_CONFIG_BYTES: usize = 1 << 20;

/// A single budget across decoder elements and trailing configuration records.
#[derive(Default)]
pub(super) struct Budget(usize);
impl Budget {
    fn length(&mut self, b: &mut impl BitCursor, field: FieldSpec) -> AACCodecResult<usize> {
        let len = b.escaped_value(field, EXTENDED)? as usize;
        if len > MAX_CONFIG_BYTES - self.0 {
            return Err(b.field_error(
                field,
                AACCodecError::InvalidSyntax("USAC configuration byte limit exceeded"),
            ));
        }
        self.0 += len;
        Ok(len)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionCode(u32);

impl From<ExtensionCode> for u64 {
    fn from(value: ExtensionCode) -> Self {
        value.0.into()
    }
}

impl From<ExtensionCode> for u32 {
    fn from(value: ExtensionCode) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.extension_element_type", spec = media_standards::ISO_23003_3_2020, clause = "Table 78")]
#[repr(u32)]
pub enum ExtensionType {
    Fill = 0,
    MpegSurround = 1,
    Saoc = 2,
    AudioPreRoll = 3,
    UniDrc = 4,
    #[inspect(range = 5..=127, status = reserved)]
    Reserved(ExtensionCode),
    #[inspect(range = 128..=65805, status = private)]
    Private(ExtensionCode),
}

impl TryFrom<u32> for ExtensionType {
    type Error = AACCodecError;
    fn try_from(code: u32) -> AACCodecResult<Self> {
        match code {
            0 => Ok(Self::Fill),
            1 => Ok(Self::MpegSurround),
            2 => Ok(Self::Saoc),
            3 => Ok(Self::AudioPreRoll),
            4 => Ok(Self::UniDrc),
            5..=127 => Ok(Self::Reserved(ExtensionCode(code))),
            _ if code <= EXTENDED.max_value() => Ok(Self::Private(ExtensionCode(code))),
            _ => Err(AACCodecError::InvalidSyntax(
                "invalid USAC extension element type",
            )),
        }
    }
}

impl From<ExtensionType> for u32 {
    fn from(kind: ExtensionType) -> Self {
        match kind {
            ExtensionType::Fill => 0,
            ExtensionType::MpegSurround => 1,
            ExtensionType::Saoc => 2,
            ExtensionType::AudioPreRoll => 3,
            ExtensionType::UniDrc => 4,
            ExtensionType::Reserved(code) | ExtensionType::Private(code) => code.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.config_extension_type", spec = media_standards::ISO_23003_3_2020, clause = "Table 79")]
#[repr(u32)]
pub enum ConfigExtensionType {
    Fill = 0,
    LoudnessInfo = 2,
    StreamId = 7,
    #[inspect(value = 1, range = 3..=6, range = 8..=127, status = reserved)]
    Reserved(ExtensionCode),
    #[inspect(range = 128..=65805, status = private)]
    Private(ExtensionCode),
}

impl TryFrom<u32> for ConfigExtensionType {
    type Error = AACCodecError;
    fn try_from(code: u32) -> AACCodecResult<Self> {
        match code {
            0 => Ok(Self::Fill),
            2 => Ok(Self::LoudnessInfo),
            7 => Ok(Self::StreamId),
            1 | 3..=6 | 8..=127 => Ok(Self::Reserved(ExtensionCode(code))),
            _ if code <= EXTENDED.max_value() => Ok(Self::Private(ExtensionCode(code))),
            _ => Err(AACCodecError::InvalidSyntax(
                "invalid USAC configuration extension type",
            )),
        }
    }
}

impl From<ConfigExtensionType> for u32 {
    fn from(kind: ConfigExtensionType) -> Self {
        match kind {
            ConfigExtensionType::Fill => 0,
            ConfigExtensionType::LoudnessInfo => 2,
            ConfigExtensionType::StreamId => 7,
            ConfigExtensionType::Reserved(code) | ConfigExtensionType::Private(code) => code.into(),
        }
    }
}

/// Original unaligned bytes. Debug output must not contain the external data.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 17", syntax = "Table 18", semantics = "6.1.13", semantics = "6.1.14")]
#[wire_scope(octet, doc = "One octet in transmission order.")]
pub struct Octets {
    /// Octets belonging to another standard or an unrecognised extension.
    #[wire(hex)]
    data: Vec<u8>,
}

impl fmt::Debug for Octets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Octets")
            .field("len", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl Octets {
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    fn read(b: &mut impl BitCursor, len: usize) -> AACCodecResult<Self> {
        // No speculative allocation for a long, incomplete record.
        let mut data = if b.has_bits(len * 8) {
            Vec::with_capacity(len)
        } else {
            Vec::new()
        };
        for i in 0..len {
            data.push(b.scope_indexed(Self::F.octet, i as u32, |b| b.u8_bits(Self::F.data, 8))?);
        }
        Ok(Self { data })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 17", semantics = "6.1.13")]
#[wire_transient(
    usac_ext_element_config_length,
    unit = "bytes",
    doc = "Size of the configuration carried by this extension."
)]
#[wire_transient(
    usac_ext_element_default_length_present,
    doc = "A default payload length follows."
)]
pub struct ExtensionElement {
    /// Extension payload family.
    #[wire(values = ExtensionType)]
    pub usac_ext_element_type: ExtensionType,
    /// Number of payload octets when the frame selects the default. Coded minus one.
    #[wire(unit = "bytes")]
    pub usac_ext_element_default_length: Option<NonZeroU32>,
    /// The payload may span several access units.
    pub usac_ext_element_payload_frag: bool,
    /// Bounded data owned by the indicated extension.
    pub config: Octets,
}

impl ExtensionElement {
    pub(super) fn read(b: &mut impl BitCursor, budget: &mut Budget) -> AACCodecResult<Self> {
        let f = &Self::F;
        let usac_ext_element_type =
            ExtensionType::try_from(b.escaped_value(f.usac_ext_element_type, EXTENDED)?)?;
        let len = budget.length(b, f.usac_ext_element_config_length)?;
        if matches!(
            usac_ext_element_type,
            ExtensionType::Fill | ExtensionType::AudioPreRoll
        ) && len != 0
        {
            return Err(b.field_error(
                f.usac_ext_element_config_length,
                AACCodecError::InvalidSyntax("unexpected USAC extension configuration"),
            ));
        }
        let usac_ext_element_default_length = if b.bit(f.usac_ext_element_default_length_present)? {
            let length = b.escaped_value(f.usac_ext_element_default_length, DEFAULT_LENGTH)?;
            NonZeroU32::new(length + 1)
        } else {
            None
        };
        let usac_ext_element_payload_frag = b.bit(f.usac_ext_element_payload_frag)?;
        let config = b.scope(f.config, |b| Octets::read(b, len))?;
        Ok(Self {
            usac_ext_element_type,
            usac_ext_element_default_length,
            usac_ext_element_payload_frag,
            config,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.config.data.capacity()
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_escaped_value(EXTENDED, self.usac_ext_element_type.into())?;
        w.write_escaped_value(EXTENDED, self.config.data.len() as u32)?;
        w.write_bit(self.usac_ext_element_default_length.is_some());
        if let Some(len) = self.usac_ext_element_default_length {
            w.write_escaped_value(DEFAULT_LENGTH, len.get() - 1)?;
        }
        w.write_bit(self.usac_ext_element_payload_frag);
        w.write_bytes(self.config.as_slice())?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 20", semantics = "6.1.14")]
pub struct StreamId {
    /// Stream identifier used by a configuration extension.
    pub stream_identifier: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigExtension {
    Fill(Octets),
    LoudnessInfo(Octets),
    StreamId(StreamId),
    Reserved(ExtensionCode, Octets),
    Private(ExtensionCode, Octets),
}

impl ConfigExtension {
    pub fn kind(&self) -> ConfigExtensionType {
        match self {
            Self::Fill(_) => ConfigExtensionType::Fill,
            Self::LoudnessInfo(_) => ConfigExtensionType::LoudnessInfo,
            Self::StreamId(_) => ConfigExtensionType::StreamId,
            Self::Reserved(code, _) => ConfigExtensionType::Reserved(*code),
            Self::Private(code, _) => ConfigExtensionType::Private(*code),
        }
    }

    fn octets(&self) -> Option<&Octets> {
        match self {
            Self::Fill(data)
            | Self::LoudnessInfo(data)
            | Self::Reserved(_, data)
            | Self::Private(_, data) => Some(data),
            Self::StreamId(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 18", semantics = "6.1.14")]
#[wire_transient(
    num_config_extensions,
    doc = "Number of configuration extensions minus one."
)]
#[wire_transient(usac_config_ext_type, values = ConfigExtensionType, doc = "Configuration extension discriminator.")]
#[wire_transient(
    usac_config_ext_length,
    unit = "bytes",
    doc = "Size of this configuration extension."
)]
#[wire_scope(extension, doc = "A counted configuration extension.")]
#[wire_scope(stream_id, doc = "Stream identifier.")]
#[wire_scope(extension_data, doc = "Data from an external or future syntax.")]
pub(super) struct ConfigExtensions {
    /// Configuration records in bitstream order.
    #[wire(skip)]
    pub(super) records: Vec<ConfigExtension>,
}

impl ConfigExtensions {
    pub(super) fn read(b: &mut impl BitCursor, budget: &mut Budget) -> AACCodecResult<Self> {
        let f = &Self::F;
        let count = b.escaped_value(f.num_config_extensions, CONFIG_COUNT)? + 1;
        let mut records = Vec::new();
        for i in 0..count {
            records.push(b.scope_indexed(f.extension, i, |b| {
                let kind = ConfigExtensionType::try_from(
                    b.escaped_value(f.usac_config_ext_type, EXTENDED)?,
                )?;
                let len = budget.length(b, f.usac_config_ext_length)?;
                if kind == ConfigExtensionType::StreamId {
                    if len != STREAM_ID_OCTETS {
                        return Err(b.field_error(
                            f.usac_config_ext_length,
                            AACCodecError::InvalidSyntax("invalid USAC stream identifier length"),
                        ));
                    }
                    return b.scope(f.stream_id, |b| {
                        Ok(ConfigExtension::StreamId(StreamId {
                            stream_identifier: b.u16_bits(StreamId::F.stream_identifier, 16)?,
                        }))
                    });
                }
                let data = b.scope(f.extension_data, |b| Octets::read(b, len))?;
                Ok(match kind {
                    // Table 18 recommends 0xa5. Preserve other values too.
                    ConfigExtensionType::Fill => ConfigExtension::Fill(data),
                    ConfigExtensionType::LoudnessInfo => ConfigExtension::LoudnessInfo(data),
                    ConfigExtensionType::Private(code) => ConfigExtension::Private(code, data),
                    ConfigExtensionType::Reserved(code) => ConfigExtension::Reserved(code, data),
                    ConfigExtensionType::StreamId => {
                        unreachable!("handled before reading external bytes")
                    }
                })
            })?);
        }
        Ok(Self { records })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.records.capacity() * size_of::<ConfigExtension>()
            + self
                .records
                .iter()
                .filter_map(ConfigExtension::octets)
                .map(|d| d.data.capacity())
                .sum::<usize>()
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_escaped_value(CONFIG_COUNT, self.records.len() as u32 - 1)?;
        for record in &self.records {
            w.write_escaped_value(EXTENDED, record.kind().into())?;
            if let ConfigExtension::StreamId(id) = record {
                w.write_escaped_value(EXTENDED, STREAM_ID_OCTETS as u32)?;
                w.write_bits(16, id.stream_identifier.into())?;
            } else if let Some(bytes) = record.octets() {
                w.write_escaped_value(EXTENDED, bytes.data.len() as u32)?;
                w.write_bytes(bytes.as_slice())?;
            }
        }
        Ok(())
    }
}
