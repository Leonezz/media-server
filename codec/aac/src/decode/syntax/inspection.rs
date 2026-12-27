//! Syntax-only replay. Keep SBR predictors and the final LD-MPS indices,
//! without overlap, synthesis filters or a spatial renderer.
use super::{AacCoreConfig, DecodeError, RawDataBlock, RawDataBlockUnit, sbr, spatial};
use crate::{
    mpeg4_configuration::audio_specific_config::{AudioSpecificConfig, SpecificConfig},
    raw_data_block::{AacCoreConfigError, low_delay},
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteCursor, ByteReader, InspectReport, StructSchema, WireInspectWith};

/// Only the bitstream reader can obtain the downmix layout of an LD-MPS
/// stream. Decoder construction still requires a playable AacCoreConfig.
#[derive(Clone, Copy)]
pub(in crate::decode) struct BlockConfig<'a> {
    pub(super) core: AacCoreConfig,
    pub(super) spatial: Option<&'a spatial::State<'a>>,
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
    core: AacCoreConfig,
    spatial: Option<spatial::State<'a>>,
    previous: Vec<sbr::Packet>,
    startup: sbr::SbrStartup,
}

impl<'a> RawInspector<'a> {
    pub fn try_new(asc: &'a AudioSpecificConfig) -> Result<Self, AacCoreConfigError> {
        let (core, spatial) = if matches!(asc.specific_config, SpecificConfig::ELD(_)) {
            let layout = low_delay::layout(asc)?;
            (
                AacCoreConfig::ordered(layout)?,
                layout.spatial.map(spatial::State::new),
            )
        } else {
            (AacCoreConfig::try_from(asc)?, None)
        };
        Ok(Self {
            core,
            spatial,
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
        self.spatial.is_some() || self.core.needs_ordered_sbr_replay()
    }

    /// Whether an earlier block can change a cold inspection. A later
    /// error can hide a missing spatial predictor or its range check.
    /// Never rely on the (potentially clipped) tree to decide this.
    pub fn needs_replay(&self, report: &InspectReport<RawDataBlock, DecodeError>) -> bool {
        match &report.parsed {
            Ok(block) => block.needs_spatial_history(),
            Err(DecodeError::MissingHeader { .. }) => true,
            Err(_) => self.spatial.is_some(),
        }
    }

    /// Commit the syntax history only after an entire block parsed.
    pub fn advance(&mut self, bytes: Bytes) -> Result<(), DecodeError> {
        let block = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        if let Some(spatial) = &mut self.spatial {
            spatial.advance(&block.extensions);
        }
        self.previous = block.sbr;
        Ok(())
    }

    /// Discard predictors on a discontinuity or after a damaged record.
    pub fn reset(&mut self) {
        self.previous.clear();
        if let Some(spatial) = &mut self.spatial {
            spatial.reset();
        }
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
            BlockConfig {
                core: reader.core,
                spatial: reader.spatial.as_ref(),
            },
            sbr::History::Parsed(&reader.previous, reader.startup),
            None,
        )
    }
}
