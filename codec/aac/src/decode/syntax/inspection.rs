//! Syntax-only replay. Keep only the SBR predictors required to parse the
//! next block. No overlap, synthesis filters or spatial renderer are needed.
use super::{AacCoreConfig, DecodeError, RawDataBlock, RawDataBlockUnit, sbr};
use crate::{
    mpeg4_configuration::{
        audio_specific_config::{AudioSpecificConfig, SpecificConfig},
        eld_specific_config::LdSpatialConfig,
    },
    raw_data_block::{AacCoreConfigError, low_delay},
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteCursor, ByteReader, InspectReport, StructSchema, WireInspectWith};

/// Only the bitstream reader can obtain the downmix layout of an LD-MPS
/// stream. Decoder construction still requires a playable AacCoreConfig.
#[derive(Clone, Copy)]
pub(in crate::decode) struct BlockConfig<'a> {
    pub(super) core: AacCoreConfig,
    pub(super) spatial: Option<&'a LdSpatialConfig>,
}

impl From<AacCoreConfig> for BlockConfig<'_> {
    fn from(core: AacCoreConfig) -> Self {
        Self {
            core,
            spatial: None,
        }
    }
}

/// Reads externally delimited AAC raw_data_block() records in coded order.
pub struct RawInspector<'a> {
    frame: BlockConfig<'a>,
    previous: Vec<sbr::Packet>,
    startup: sbr::SbrStartup,
}

impl<'a> RawInspector<'a> {
    pub fn try_new(asc: &'a AudioSpecificConfig) -> Result<Self, AacCoreConfigError> {
        let frame = if matches!(asc.specific_config, SpecificConfig::ELD(_)) {
            let layout = low_delay::layout(asc)?;
            BlockConfig {
                core: AacCoreConfig::ordered(layout)?,
                spatial: layout.spatial,
            }
        } else {
            AacCoreConfig::try_from(asc)?.into()
        };
        Ok(Self {
            frame,
            previous: Vec::new(),
            startup: sbr::SbrStartup::RequireHeader,
        })
    }

    pub fn with_sbr_startup(mut self, startup: sbr::SbrStartup) -> Self {
        self.startup = startup;
        self
    }

    /// A partial set of in-band headers can still supply predictors to
    /// another element. Such streams, and ELD's ASC overrides, need an
    /// ordered pass rather than a search for one independent packet.
    pub fn needs_ordered_replay(&self) -> bool {
        let core = self.frame.core;
        core.has_ld_sbr() || (core.has_sbr() && core.ordered_element(1).is_some())
    }

    /// Commit the syntax history only after an entire block parsed.
    pub fn advance(&mut self, bytes: Bytes) -> Result<(), DecodeError> {
        let block = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        self.previous = block.sbr;
        Ok(())
    }

    /// Discard predictors on a discontinuity or after a damaged record.
    pub fn reset(&mut self) {
        self.previous.clear();
    }

    /// Inspecting a candidate never mutates the predictors.
    pub fn inspect(&self, bytes: Bytes) -> InspectReport<RawDataBlock, DecodeError> {
        RawDataBlock::inspect_bytes_with(bytes, self)
    }
}

impl WireInspectWith<&RawInspector<'_>> for RawDataBlock {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        reader: &RawInspector<'_>,
    ) -> Result<Self, DecodeError> {
        Self::parse(
            c,
            reader.frame,
            sbr::History::Parsed(&reader.previous, reader.startup),
            None,
        )
    }
}
