//! Structural and semantic errors for the AV2 elementary stream.

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum Av2CodecError {
    #[error("AV2 wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid AV2 num_bytes_in_obu {0}, expected a nonzero 32-bit length")]
    InvalidObuSize(u64),
    #[error("invalid AV2 {field} value {value}")]
    InvalidField { field: &'static str, value: u64 },
    #[error("invalid AV2 quant_delta {0}, expected -128 through 127")]
    QuantizerDelta(i64),
    #[error("AV2 stream exceeds the limit of {max} OBUs")]
    ObuLimit { max: u32 },
    #[error("AV2 stream exceeds the limit of {max} metadata units")]
    MetadataLimit { max: usize },
    #[error("AV2 stream exceeds the metadata storage limit of {max} bytes")]
    MetadataStorageLimit { max: usize },
    #[error("AV2 stream exceeds the quantizer matrix storage limit of {max} bytes")]
    QuantizerLimit { max: usize },
    #[error("AV2 stream exceeds the layer syntax storage limit of {max} bytes")]
    LayerStorageLimit { max: usize },
    #[error("failed to reserve {count} AV2 syntax elements")]
    Allocation {
        count: usize,
        #[source]
        source: std::collections::TryReserveError,
    },
    #[error("AV2 assembly at byte {offset}: {problem}")]
    Assembly {
        offset: usize,
        problem: crate::assembly::Av2AssemblyError,
    },
    #[error("invalid contextual AV2 frame header at byte {offset}: {source}")]
    FrameHeader {
        offset: usize,
        #[source]
        source: Box<Av2CodecError>,
    },
    #[context]
    #[error("invalid OBU in AV2 stream")]
    StreamObu,
}

impl Av2CodecError {
    /// Original record that failed assembly. The OBU which triggered a deferred
    /// commit may be a later temporal delimiter in a different container record.
    pub fn assembly_offset(&self) -> Option<usize> {
        match self {
            Self::Assembly { offset, .. } | Self::FrameHeader { offset, .. } => Some(*offset),
            _ => None,
        }
    }

    pub(crate) fn at_frame(self, offset: usize) -> Self {
        Self::FrameHeader {
            offset,
            source: Box::new(self),
        }
    }

    pub(crate) fn invalid(field: &'static str, value: impl Into<u64>) -> Self {
        Self::InvalidField {
            field,
            value: value.into(),
        }
    }
}

impl Diagnostic for Av2CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::InvalidObuSize(bytes) => reason!("av2.obu_size", bytes),
            Self::InvalidField { field, value } => reason!("av2.invalid_field", field, value),
            Self::QuantizerDelta(value) => reason!("av2.quant_delta", value),
            Self::ObuLimit { max } => reason!("av2.obu_limit", max),
            Self::MetadataLimit { max } => reason!("av2.metadata_limit", max),
            Self::MetadataStorageLimit { max } => reason!("av2.metadata_storage_limit", max),
            Self::QuantizerLimit { max } => reason!("av2.quantizer_limit", max),
            Self::LayerStorageLimit { max } => reason!("av2.layer_storage_limit", max),
            Self::Allocation { count, .. } => reason!("av2.allocation", count),
            Self::Assembly { offset, problem } => {
                use crate::assembly::Av2AssemblyError as Problem;
                match problem {
                    Problem::MissingSequence(id) => reason!("av2.missing_sequence", offset, id),
                    Problem::MissingMultiFrame(id) => reason!("av2.missing_mfh", offset, id),
                    Problem::MissingQuantizationMatrix(level) => {
                        reason!("av2.missing_quantization_matrix", offset, level)
                    }
                    Problem::DuplicateQuantizationMatrix(level) => {
                        reason!("av2.duplicate_quantization_matrix", offset, level)
                    }
                    Problem::QuantizationMatrixResetOrder => {
                        reason!("av2.quantization_matrix_reset_order", offset)
                    }
                    Problem::QuantizationMatrixLayer(level) => {
                        reason!("av2.quantization_matrix_layer", offset, level)
                    }
                    Problem::QuantizationMatrixPlanes(level) => {
                        reason!("av2.quantization_matrix_planes", offset, level)
                    }
                    Problem::MissingFilmGrain(id) => reason!("av2.missing_film_grain", offset, id),
                    Problem::DuplicateFilmGrain(id) => {
                        reason!("av2.duplicate_film_grain", offset, id)
                    }
                    Problem::FilmGrainLayer(id) => reason!("av2.film_grain_layer", offset, id),
                    Problem::FilmGrainChroma(id) => reason!("av2.film_grain_chroma", offset, id),
                    Problem::UnresolvedLayerConfig(id) => reason!("av2.unresolved_lcr", offset, id),
                    Problem::UnresolvedAtlas(id) => reason!("av2.unresolved_atlas", offset, id),
                    Problem::LayerConfigChange => reason!("av2.layer_config_change", offset),
                    Problem::MultistreamChange => reason!("av2.multistream_change", offset),
                    Problem::OperatingPoint { id, index } => {
                        reason!("av2.operating_point", offset, id, index)
                    }
                    Problem::MissingOperatingPoint { x, id, index } => {
                        reason!("av2.missing_operating_point", offset, x, id, index)
                    }
                    Problem::OperatingPointHistory => {
                        reason!("av2.operating_point_history", offset)
                    }
                    Problem::OperatingPointDependency => {
                        reason!("av2.operating_point_dependency", offset)
                    }
                    Problem::OperatingPointLayers => reason!("av2.operating_point_layers", offset),
                    Problem::UnexpectedDelimiter => reason!("av2.unexpected_delimiter", offset),
                    Problem::PendingUnit => reason!("av2.pending_unit", offset),
                    Problem::UnsupportedExternalParameter(obu_type) => reason!(
                        "av2.unsupported_external_parameter",
                        offset,
                        obu_type = obu_type.as_u8()
                    ),
                    Problem::MissingDelimiter => reason!("av2.missing_delimiter", offset),
                    Problem::InvalidExtent => reason!("av2.invalid_extent", offset),
                    Problem::UnitLimit => reason!("av2.unit_limit", offset),
                    Problem::ParameterLimit => reason!("av2.parameter_limit", offset),
                    Problem::MissingOutput => reason!("av2.missing_output", offset),
                    Problem::ObuOrder => reason!("av2.obu_order", offset),
                    Problem::FrameOrder => reason!("av2.frame_order", offset),
                    Problem::OutputOrder { mlayer, hint } => {
                        reason!("av2.output_order", offset, mlayer, hint)
                    }
                    Problem::OrphanContinuation => reason!("av2.orphan_continuation", offset),
                    Problem::HeaderCopyMismatch => reason!("av2.header_copy_mismatch", offset),
                    Problem::TileRange => reason!("av2.tile_range", offset),
                    Problem::SequenceChange => reason!("av2.sequence_change", offset),
                    Problem::MissingContent(mlayer) => {
                        reason!("av2.missing_content_interpretation", offset, mlayer)
                    }
                    Problem::ContentChange(mlayer) => {
                        reason!("av2.content_interpretation_change", offset, mlayer)
                    }
                    Problem::ContentTiming => reason!("av2.content_timing", offset),
                    Problem::ExternalContentLayers => {
                        reason!("av2.external_content_layers", offset)
                    }
                    Problem::ExternalContentConflict => {
                        reason!("av2.external_content_conflict", offset)
                    }
                    Problem::MultiFrameSize => reason!("av2.mfh_size", offset),
                    Problem::LayerDependency => reason!("av2.layer_dependency", offset),
                    Problem::InvalidCrop => reason!("av2.invalid_crop", offset),
                }
            }
            Self::FrameHeader { offset, .. } => reason!("av2.frame_header", offset),
            Self::StreamObu(ref error) => return error.diagnostic(),
        })
    }
}

pub type Av2CodecResult<T> = Result<T, Av2CodecError>;
