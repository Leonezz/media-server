//! AV2-ISOBMFF WG draft of 21 December 2026, §§3.2–3.3 and 4.
//! Configuration and sample OBUs both use the AV2 Annex B grammar. The
//! length prefix belongs to the framing and is not part of OBU identity.

mod pixi;
mod sample;

pub use pixi::{Av2PixelChannel, Av2PixelInformationBox, PixelChannelId, PixelSubsampling};
pub use sample::{Av2Sample, CmafAv2Sequence};

use std::fmt;

use bytes::{Buf, Bytes};

use codec_av2::{
    obu::Av2Obu,
    seq::{Av2Level, Av2Profile},
};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, FieldSpec, InspectLabel, StructSchema,
    WireDecode, WireDecodeWith, WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::finish_exact_sub,
};

const VERSION: u8 = 0;
const VERSION_BITS: u32 = 4;
const PROFILE_BITS: u32 = 5;
const LEVEL_BITS: u32 = 5;
const TIER_BITS: u32 = 1;
const AV2C_HEADER_BYTES: usize = 2;

/// The entry and configuration code form a pair, never two independent choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "mp4.av2_sample_entry", spec = media_standards::AV2_ISOBMFF_20261221, clause = "3.2.1")]
pub enum Av2SampleEntryKind {
    /// Out-of-band configuration OBUs in av2C.
    #[inspect(value = 0x6176_3032, label = "av02")]
    Av02,
    /// In-band OBUs, with upper bounds signalled in au2C.
    #[inspect(value = 0x6175_3032, label = "au02")]
    Au02,
}

impl Av2SampleEntryKind {
    pub const fn from_fourcc(format: FourCC) -> Option<Self> {
        match format {
            FourCC::AV02 => Some(Self::Av02),
            FourCC::AU02 => Some(Self::Au02),
            _ => None,
        }
    }

    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Av02 => FourCC::AV02,
            Self::Au02 => FourCC::AU02,
        }
    }

    pub const fn config_fourcc(self) -> FourCC {
        match self {
            Self::Av02 => FourCC::AV2C,
            Self::Au02 => FourCC::AU2C,
        }
    }
}

fn version(b: &mut impl BitCursor, field: FieldSpec, box_type: FourCC) -> Mp4FormatResult<()> {
    b.try_map_bits(field, VERSION_BITS, |v| {
        let version = v as u8;
        if version == VERSION {
            Ok(version)
        } else {
            Err(Mp4FormatError::UnsupportedVersion { box_type, version })
        }
    })?;
    Ok(())
}

fn read_obu(
    c: &mut impl ByteCursor,
    box_type: FourCC,
    index: u32,
    offset: usize,
) -> Mp4FormatResult<Av2Obu> {
    Av2Obu::decode_wire(c).map_err(|source| Mp4FormatError::Av2Obu {
        box_type,
        index,
        offset,
        source,
    })
}

fn write_obus(
    w: &mut ByteWriter<'_>,
    box_type: FourCC,
    obus: &[Av2Obu],
    start: usize,
) -> Mp4FormatResult<()> {
    for (index, obu) in obus.iter().enumerate() {
        let offset = w.len() - start;
        obu.encode(w).map_err(|source| Mp4FormatError::Av2Obu {
            box_type,
            index: index as u32,
            offset,
            source,
        })?;
    }
    Ok(())
}

/// The av2C payload. A count of 255 on the wire denotes 256 records.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2C", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.2.2.3", semantics = "3.2.2.4", constraint = "3.2.2.2")]
#[wire_scope(header, doc = "Configuration version and four reserved bits.")]
#[wire_transient(version, doc = "Only version zero is defined by the working draft.")]
#[wire_transient(
    unused,
    doc = "Readers ignore these bits and writers set them to zero."
)]
#[wire_transient(
    config_obus_count_minus1,
    doc = "Number of configuration OBUs minus one."
)]
pub struct OutOfBandAv2CodecConfigurationBox {
    /// One to 256 Annex B records in temporal-unit header order.
    #[wire(rename = "config_obu")]
    obus: Vec<Av2Obu>,
}

impl OutOfBandAv2CodecConfigurationBox {
    /// Validate the eight-bit count-minus-one before copying any payloads.
    pub fn validate_count(count: usize) -> Mp4FormatResult<()> {
        const MAX_CONFIG_OBUS: usize = u8::MAX as usize + 1;
        if !(1..=MAX_CONFIG_OBUS).contains(&count) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::AV2C,
                field: "config_obus_count_minus1",
                reason: format!("expected 1 to {MAX_CONFIG_OBUS} OBUs, got {count}"),
            });
        }
        Ok(())
    }

    pub fn try_new(obus: Vec<Av2Obu>) -> Mp4FormatResult<Self> {
        Self::validate_count(obus.len())?;
        let mut check = sample::RecordCheck::configuration();
        for (index, obu) in obus.iter().enumerate() {
            check.config(obu, index)?;
        }
        Ok(Self { obus })
    }

    pub fn obus(&self) -> &[Av2Obu] {
        &self.obus
    }
}

impl WireInspect for OutOfBandAv2CodecConfigurationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let total = c.remaining();
        let f = Self::F;
        c.msb_fields::<1, _, _, Mp4FormatError, _>(f.header, |b| {
            version(b, f.version, FourCC::AV2C)?;
            b.u8_bits(f.unused, u8::BITS - VERSION_BITS)?;
            Ok(())
        })?;
        let count = usize::from(c.u8(f.config_obus_count_minus1)?) + 1;
        let mut obus = Vec::with_capacity(count.min(c.remaining() / 2));
        let mut check = sample::RecordCheck::configuration();
        for index in 0..count {
            let obu = c.scope_indexed(f.obus, index as u32, |c| {
                let obu = read_obu(c, FourCC::AV2C, index as u32, total - c.remaining())?;
                check.config(&obu, index)?;
                Ok::<_, Mp4FormatError>(obu)
            })?;
            obus.push(obu);
        }
        Ok(Self { obus })
    }
}

impl WireDecode for OutOfBandAv2CodecConfigurationBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OutOfBandAv2CodecConfigurationBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.transaction(|w| {
            let start = w.len();
            w.write_u8(VERSION << (u8::BITS - VERSION_BITS));
            w.write_u8((self.obus.len() - 1) as u8);
            write_obus(w, FourCC::AV2C, &self.obus, start)
        })
    }
}

/// The two-byte au2C payload. These are maxima, not the active sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "au2C", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.2.2.3", semantics = "3.2.2.4")]
#[wire_scope(fields, doc = "Packed in-band decoder capability limits.")]
#[wire_transient(version, doc = "Only version zero is defined by the working draft.")]
#[wire_transient(unused, doc = "Readers ignore this bit and writers set it to zero.")]
pub struct InBandAv2CodecConfigurationBox {
    /// Highest advertised AV2 profile, including preserved reserved code points.
    #[wire(values = Av2Profile)]
    pub max_profile_idc: Av2Profile,
    /// Highest advertised AV2 level.
    #[wire(values = Av2Level)]
    pub max_level_idx: Av2Level,
    /// False limits the track to Main tier.
    pub max_tier: bool,
}

impl InBandAv2CodecConfigurationBox {
    fn packed(self) -> u16 {
        (u16::from(VERSION) << (u16::BITS - VERSION_BITS))
            | (u16::from(self.max_profile_idc.as_u8()) << (LEVEL_BITS + TIER_BITS))
            | (u16::from(self.max_level_idx.as_u8()) << TIER_BITS)
            | u16::from(self.max_tier)
    }
}

impl WireInspect for InBandAv2CodecConfigurationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let f = Self::F;
        c.msb_fields::<2, _, _, Mp4FormatError, _>(f.fields, |b| {
            version(b, f.version, FourCC::AU2C)?;
            b.bit(f.unused)?;
            let max_profile_idc = b
                .try_map_bits(f.max_profile_idc, PROFILE_BITS, |v| {
                    Av2Profile::try_from(v as u8)
                })
                .map_err(Mp4FormatError::Av2Capability)?;
            let max_level_idx = b
                .try_map_bits(f.max_level_idx, LEVEL_BITS, |v| Av2Level::try_from(v as u8))
                .map_err(Mp4FormatError::Av2Capability)?;
            Ok(Self {
                max_profile_idc,
                max_level_idx,
                max_tier: b.bit(f.max_tier)?,
            })
        })
    }
}

impl WireDecode for InBandAv2CodecConfigurationBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for InBandAv2CodecConfigurationBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.write_u16_be(self.packed());
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Configuration {
    OutOfBand(OutOfBandAv2CodecConfigurationBox),
    InBand(InBandAv2CodecConfigurationBox),
}

/// A checked AV2 configuration and the exact bounded input from which it was
/// obtained. The input can contain non-zero ignored bits. Encoding clears them.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_codec_configuration", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.2.2.3", semantics = "3.2.2.4", constraint = "3.2.1")]
#[wire_scope(
    av2c,
    rename = "av2C",
    doc = "Direct out-of-band configuration child of av02."
)]
#[wire_scope(
    au2c,
    rename = "au2C",
    doc = "Direct in-band configuration child of au02."
)]
pub struct Av2CodecConfiguration {
    #[wire(skip)]
    original: Bytes,
    #[wire(skip)]
    record: Configuration,
}

impl fmt::Debug for Av2CodecConfiguration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.record.fmt(f)
    }
}

impl Av2CodecConfiguration {
    pub const fn kind(&self) -> Av2SampleEntryKind {
        match &self.record {
            Configuration::OutOfBand(_) => Av2SampleEntryKind::Av02,
            Configuration::InBand(_) => Av2SampleEntryKind::Au02,
        }
    }

    pub fn obus(&self) -> &[Av2Obu] {
        match &self.record {
            Configuration::OutOfBand(config) => config.obus(),
            Configuration::InBand(_) => &[],
        }
    }

    pub const fn in_band(&self) -> Option<&InBandAv2CodecConfigurationBox> {
        match &self.record {
            Configuration::OutOfBand(_) => None,
            Configuration::InBand(config) => Some(config),
        }
    }

    pub const fn as_bytes(&self) -> &Bytes {
        &self.original
    }

    /// Start of the first Annex B length field relative to the configuration
    /// box payload. An au2C box has no embedded records.
    pub const fn first_obu_offset(&self) -> Option<usize> {
        match &self.record {
            // One version/unused octet followed by config_obus_count_minus1.
            Configuration::OutOfBand(_) => Some(AV2C_HEADER_BYTES),
            Configuration::InBand(_) => None,
        }
    }
}

impl From<InBandAv2CodecConfigurationBox> for Av2CodecConfiguration {
    fn from(record: InBandAv2CodecConfigurationBox) -> Self {
        Self {
            original: Bytes::copy_from_slice(&record.packed().to_be_bytes()),
            record: Configuration::InBand(record),
        }
    }
}

impl TryFrom<OutOfBandAv2CodecConfigurationBox> for Av2CodecConfiguration {
    type Error = Mp4FormatError;

    fn try_from(record: OutOfBandAv2CodecConfigurationBox) -> Mp4FormatResult<Self> {
        Ok(Self {
            original: record.encode_to_bytes()?,
            record: Configuration::OutOfBand(record),
        })
    }
}

impl WireInspectWith<Av2SampleEntryKind> for Av2CodecConfiguration {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        kind: Av2SampleEntryKind,
    ) -> Mp4FormatResult<Self> {
        let field = match kind {
            Av2SampleEntryKind::Av02 => Self::F.av2c,
            Av2SampleEntryKind::Au02 => Self::F.au2c,
        };
        let (original, record) = c.sub_bytes_with_raw(field, c.remaining(), |sub| {
            let record = match kind {
                Av2SampleEntryKind::Av02 => {
                    Configuration::OutOfBand(OutOfBandAv2CodecConfigurationBox::decode_wire(sub)?)
                }
                Av2SampleEntryKind::Au02 => {
                    Configuration::InBand(InBandAv2CodecConfigurationBox::decode_wire(sub)?)
                }
            };
            finish_exact_sub(sub)?;
            Ok::<_, Mp4FormatError>(record)
        })?;
        Ok(Self { original, record })
    }
}

impl WireDecodeWith<Av2SampleEntryKind> for Av2CodecConfiguration {
    type Error = Mp4FormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        kind: Av2SampleEntryKind,
    ) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(reader, kind)
    }
}

impl WireEncode for Av2CodecConfiguration {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        match &self.record {
            Configuration::OutOfBand(c) => c.encode(writer),
            Configuration::InBand(c) => c.encode(writer),
        }
    }
}
