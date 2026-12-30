//! The MP4 boundary supplies an implicit delimiter. These checks only use
//! facts available in one sample and its selected description. Deciding
//! frame dependencies, output or random access requires codec state.

use bytes::Buf;

use codec_av2::{
    obu::{Av2Obu, Av2ObuBudget, Av2ObuStream, Av2ObuType, GLOBAL_XLAYER_ID},
    seq::{Av2BitDepth, Av2ChromaFormat, Av2Level, Av2Profile, Av2SequenceHeaderPrefix},
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspectWith,
    WireSchema,
};

use super::{
    AV2C_HEADER_BYTES, Av2CodecConfiguration, Av2SampleEntryKind, InBandAv2CodecConfigurationBox,
    read_obu, write_obus,
};
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
};

/// The complete comparison key for multiple entries of a CMAF AV2 track
/// (§4). Use a resolved sequence, never the au2C capability maxima.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmafAv2Sequence {
    pub seq_profile_idc: Av2Profile,
    pub single_picture_header_flag: bool,
    pub seq_level_idx: Av2Level,
    pub seq_tier: bool,
    pub chroma_format_idc: Av2ChromaFormat,
    pub bit_depth_idc: Av2BitDepth,
    pub seq_initial_display_delay_minus_1: Option<u8>,
}

impl From<&Av2SequenceHeaderPrefix> for CmafAv2Sequence {
    fn from(seq: &Av2SequenceHeaderPrefix) -> Self {
        Self {
            seq_profile_idc: seq.seq_profile_idc,
            single_picture_header_flag: seq.single_picture_header_flag,
            seq_level_idx: seq.seq_level_idx,
            seq_tier: seq.seq_tier,
            chroma_format_idc: seq.chroma_format_idc,
            bit_depth_idc: seq.bit_depth_idc,
            seq_initial_display_delay_minus_1: seq.seq_initial_display_delay_minus_1,
        }
    }
}

fn invalid(parent: FourCC, index: usize, reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: parent,
        field: if parent == FourCC::AV2C {
            "config_obu"
        } else {
            "obu"
        },
        reason: format!("OBU {index}: {reason}"),
    }
}

// AV2 §§7.3.6–7.3.7. The configuration is the ordered projection of a
// temporal unit onto the classes allowed by the binding's §3.2.2.2.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Msdo,
    LayerConfig,
    OperatingPoint,
    Atlas,
    GlobalPrefix,
    Sequence,
    InBand(u8),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Position {
    Global(Phase),
    Layer(u8, Phase),
}

#[derive(Default)]
struct ObuOrder(Option<Position>);

/// Apply the same cumulative expansion limits to constructors and both
/// wire paths. An OBU is charged before it can enter a retained vector.
#[derive(Default)]
pub(super) struct RecordCheck {
    order: ObuOrder,
    budget: Av2ObuBudget,
    bytes: usize,
}

impl RecordCheck {
    pub(super) fn configuration() -> Self {
        Self {
            bytes: AV2C_HEADER_BYTES,
            ..Self::default()
        }
    }

    fn accept(&mut self, obu: &Av2Obu, parent: FourCC, index: usize) -> Mp4FormatResult<bool> {
        self.budget
            .charge(obu)
            .map_err(|source| Mp4FormatError::Av2Obu {
                box_type: parent,
                index: index as u32,
                offset: self.bytes,
                source,
            })?;
        self.bytes = self
            .bytes
            .checked_add(obu.encoded_len())
            .ok_or_else(|| invalid(parent, index, "AV2 record extent overflow"))?;
        self.order.accept(obu, parent, index)
    }

    pub(super) fn config(&mut self, obu: &Av2Obu, index: usize) -> Mp4FormatResult<()> {
        if !self.accept(obu, FourCC::AV2C, index)? {
            return Err(invalid(FourCC::AV2C, index, "not a configuration OBU"));
        }
        Ok(())
    }
}

impl ObuOrder {
    /// True for an OBU subject to the bit-exact out-of-band copy rule.
    fn accept(&mut self, obu: &Av2Obu, parent: FourCC, index: usize) -> Mp4FormatResult<bool> {
        use Av2ObuType as Kind;
        let h = obu.header();
        let global = h.xlayer_id() == GLOBAL_XLAYER_ID;
        let phase = match h.obu_type {
            Kind::TemporalDelimiter | Kind::ContentInterpretation | Kind::Padding => {
                return Err(invalid(parent, index, "forbidden in the AV2 file binding"));
            }
            Kind::Reserved(_) => return Ok(false),
            Kind::Msdo => Phase::Msdo,
            Kind::LayerConfigurationRecord => Phase::LayerConfig,
            Kind::OperatingPointSet => Phase::OperatingPoint,
            Kind::AtlasSegment => Phase::Atlas,
            Kind::MetadataShort | Kind::MetadataGroup if global => {
                if obu.metadata_is_suffix() != Some(false) {
                    return Err(invalid(parent, index, "global metadata must be a prefix"));
                }
                Phase::GlobalPrefix
            }
            Kind::SequenceHeader => Phase::Sequence,
            _ => Phase::InBand(h.mlayer_id()),
        };
        let pos = if global {
            Position::Global(phase)
        } else {
            Position::Layer(h.xlayer_id(), phase)
        };
        if self
            .0
            .is_some_and(|prev| pos < prev || phase == Phase::Msdo)
        {
            return Err(invalid(
                parent,
                index,
                "invalid temporal-unit header or layer order",
            ));
        }
        self.0 = Some(pos);
        Ok(!matches!(phase, Phase::InBand(_)))
    }
}

impl InBandAv2CodecConfigurationBox {
    /// Check an active sequence or multistream declaration against au2C.
    /// Other OBU types carry no profile, level or tier for this check.
    pub fn check_obu(&self, obu: &Av2Obu, index: usize) -> Mp4FormatResult<()> {
        let (profile, level, tier) = if let Some(s) = obu.sequence_header() {
            (s.seq_profile_idc, s.seq_level_idx, s.seq_tier)
        } else if let Some(m) = obu.msdo() {
            (
                m.multistream_profile_idc,
                m.multistream_level_idx,
                m.multistream_tier,
            )
        } else {
            return Ok(());
        };
        // Profiles are not an integer ordering. In particular IP2 allows
        // three embedded layers and 4:4:4 IP1 does not subsume 4:2:2 IP1.
        // Preserve unknown code points without inferring their capabilities.
        use Av2Profile::*;
        let covered = match (self.max_profile_idc, profile) {
            (Configurable | Reserved(_), _) | (_, Reserved(_)) => true,
            (_, Main420Ip0) => true,
            (Main420Ip2 | Main422Ip1 | Main444Ip1, Main420Ip1) => true,
            (max, current) => max == current,
        };
        if !covered {
            return Err(invalid(
                FourCC::AU02,
                index,
                "profile exceeds au2C capabilities",
            ));
        }
        if !matches!(self.max_level_idx, Av2Level::Reserved(_))
            && !matches!(level, Av2Level::Reserved(_))
            && level.as_u8() > self.max_level_idx.as_u8()
        {
            return Err(invalid(FourCC::AU02, index, "level exceeds au2C maximum"));
        }
        if tier && !self.max_tier {
            return Err(invalid(FourCC::AU02, index, "tier exceeds au2C maximum"));
        }
        Ok(())
    }
}

struct SampleCheck<'a> {
    config: &'a Av2CodecConfiguration,
    remaining: &'a [Av2Obu],
    records: RecordCheck,
}

impl<'a> SampleCheck<'a> {
    fn new(config: &'a Av2CodecConfiguration) -> Self {
        Self {
            config,
            remaining: config.obus(),
            records: RecordCheck::default(),
        }
    }

    fn accept(&mut self, obu: &Av2Obu, index: usize) -> Mp4FormatResult<()> {
        let parent = self.config.kind().fourcc();
        if !self.records.accept(obu, parent, index)? {
            return Ok(());
        }
        if let Some(limits) = self.config.in_band() {
            return limits.check_obu(obu, index);
        }
        // Match a subsequence in a single pass. Neither the LEB128 width
        // nor the decoded interpretation of a payload defines OBU identity.
        let Some(found) = self.remaining.iter().position(|candidate| {
            candidate.header() == obu.header() && candidate.payload() == obu.payload()
        }) else {
            return Err(invalid(
                parent,
                index,
                "no bit-exact copy in av2C in the required order",
            ));
        };
        self.remaining = &self.remaining[found + 1..];
        Ok(())
    }
}

/// Physical MP4 sample, excluding the implicit delimiter and out-of-band
/// records. This does not certify that a decoder can start at the sample.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_sample", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.3.1", constraint = "3.3.2")]
pub struct Av2Sample {
    /// Annex B records in physical sample order.
    #[wire(domain = Structure, rename = "obu")]
    obus: Vec<Av2Obu>,
    #[wire(skip)]
    kind: Av2SampleEntryKind,
}

impl Av2Sample {
    /// Ordering key for the possibly out-of-band OBUs in §3.2.2.2. Equal
    /// keys retain declaration order. This only classifies one OBU. The
    /// complete sample and configuration still require validation.
    pub fn configuration_order(obu: &Av2Obu) -> Option<impl Copy + Ord + use<>> {
        let mut order = ObuOrder::default();
        if order.accept(obu, FourCC::AV2C, 0).ok()? {
            order.0
        } else {
            None
        }
    }

    pub fn try_new(obus: Vec<Av2Obu>, config: &Av2CodecConfiguration) -> Mp4FormatResult<Self> {
        let mut check = SampleCheck::new(config);
        for (index, obu) in obus.iter().enumerate() {
            Self::check_index(index, config.kind())?;
            check.accept(obu, index)?;
        }
        Self::finish(obus, config.kind())
    }

    fn check_index(index: usize, kind: Av2SampleEntryKind) -> Mp4FormatResult<()> {
        if index >= Av2ObuStream::MAX_OBUS as usize {
            return Err(invalid(kind.fourcc(), index, "sample OBU limit exceeded"));
        }
        Ok(())
    }

    fn finish(obus: Vec<Av2Obu>, kind: Av2SampleEntryKind) -> Mp4FormatResult<Self> {
        if !obus.iter().any(Av2Obu::starts_frame) {
            return Err(Mp4FormatError::InvalidField {
                box_type: kind.fourcc(),
                field: "obu",
                reason: "sample has no coded frame start".into(),
            });
        }
        Ok(Self { obus, kind })
    }

    pub fn obus(&self) -> &[Av2Obu] {
        &self.obus
    }

    pub fn into_obus(self) -> Vec<Av2Obu> {
        self.obus
    }
}

impl WireInspectWith<&Av2CodecConfiguration> for Av2Sample {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        config: &Av2CodecConfiguration,
    ) -> Mp4FormatResult<Self> {
        let mut check = SampleCheck::new(config);
        let mut obus = Vec::new();
        let total = c.remaining();
        while c.has_remaining() {
            let index = obus.len();
            Self::check_index(index, config.kind())?;
            let obu = c.scope_indexed(Self::F.obus, index as u32, |c| {
                let obu = read_obu(
                    c,
                    config.kind().fourcc(),
                    index as u32,
                    total - c.remaining(),
                )?;
                check.accept(&obu, index)?;
                Ok::<_, Mp4FormatError>(obu)
            })?;
            obus.push(obu);
        }
        Self::finish(obus, config.kind())
    }
}

impl WireDecodeWith<&Av2CodecConfiguration> for Av2Sample {
    type Error = Mp4FormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        config: &Av2CodecConfiguration,
    ) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(reader, config)
    }
}

impl WireEncode for Av2Sample {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.transaction(|w| write_obus(w, self.kind.fourcc(), &self.obus, w.len()))
    }
}
