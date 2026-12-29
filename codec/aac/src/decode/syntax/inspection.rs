//! Syntax-only replay. Keep SBR predictors and the final LD-MPS indices,
//! without overlap, synthesis filters or a spatial renderer.
use super::{AacCoreConfig, DecodeError, RawDataBlock, RawDataBlockUnit, sbr, spatial};
use crate::{
    mpeg4_configuration::AacVersion,
    mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    raw_data_block::AacCoreConfigError,
};
use bytes::Bytes;
use wire_codec::{ByteCursor, ByteReader, InspectReport, StructSchema, WireInspectWith};

/// The configured grammar is independent of any previously decoded
/// parameters. Cold reads have no predictor even with a known layout.
#[derive(Clone, Copy)]
pub(in crate::decode) struct BlockConfig<'a> {
    pub(super) core: AacCoreConfig,
    pub(super) version: AacVersion,
    pub(super) spatial: Option<&'a spatial::History>,
}

impl From<AacCoreConfig> for BlockConfig<'_> {
    fn from(core: AacCoreConfig) -> Self {
        Self {
            core,
            version: AacVersion::Mpeg4,
            spatial: None,
        }
    }
}

impl BlockConfig<'_> {
    pub(in crate::decode) fn adts(core: AacCoreConfig, version: AacVersion) -> Self {
        Self {
            core,
            version,
            spatial: None,
        }
    }
}

/// Reads externally delimited AAC raw_data_block() records in coded order.
pub struct RawInspector {
    core: AacCoreConfig,
    spatial: Option<spatial::History>,
    previous: Vec<sbr::Packet>,
    startup: sbr::SbrStartup,
}

impl RawInspector {
    pub fn try_new(asc: &AudioSpecificConfig) -> Result<Self, AacCoreConfigError> {
        let core = AacCoreConfig::grammar(asc)?;
        Ok(Self {
            core,
            spatial: None,
            previous: Vec::new(),
            startup: sbr::SbrStartup::RequireHeader,
        })
    }

    pub fn with_sbr_startup(mut self, startup: sbr::SbrStartup) -> Self {
        self.startup = startup;
        self
    }

    /// Partial in-band SBR headers, ELD grid changes and spatial prediction
    /// can all depend on different records in the same continuous run.
    pub fn needs_ordered_replay(&self) -> bool {
        self.core.needs_ordered_syntax()
    }

    /// Whether an earlier block can change a cold inspection. A later
    /// error can hide a missing spatial predictor or its range check.
    /// Never rely on the (potentially clipped) tree to decide this.
    pub fn needs_replay(&self, report: &InspectReport<RawDataBlock, DecodeError>) -> bool {
        match &report.parsed {
            Ok(block) => block.needs_spatial_history(),
            Err(DecodeError::MissingHeader { .. }) => true,
            Err(_) => self.core.spatial().is_some(),
        }
    }

    /// Commit the syntax history only after an entire block parsed.
    pub fn advance(&mut self, bytes: Bytes) -> Result<(), DecodeError> {
        let block = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        self.spatial = spatial::History::last(&block.extensions);
        self.previous = block.sbr;
        Ok(())
    }

    /// Discard predictors on a discontinuity or after a damaged record.
    pub fn reset(&mut self) {
        self.previous.clear();
        self.spatial = None;
    }

    /// Inspecting a candidate never mutates the predictors.
    pub fn inspect(&self, bytes: Bytes) -> InspectReport<RawDataBlock, DecodeError> {
        RawDataBlock::inspect_bytes_with(bytes, self)
    }
}

impl WireInspectWith<&RawInspector> for RawDataBlock {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        reader: &RawInspector,
    ) -> Result<Self, DecodeError> {
        Self::parse(
            c,
            BlockConfig {
                spatial: reader.spatial.as_ref(),
                ..reader.core.into()
            },
            sbr::History::Parsed(&reader.previous, reader.startup),
            None,
        )
    }
}
