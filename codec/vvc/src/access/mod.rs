//! H.266 V4 access and picture units, operating points and OLS extraction.
mod aps;
pub use aps::{VvcAdaptationParameters, VvcAlfData, VvcApsData, VvcLmcsData, VvcScalingList};
mod assembler;
pub(crate) use assembler::{
    CodedPicture, MaskGeometry, MaskInput, OmniGrid, OmniInput, OptimizationInput, OutputSignals,
    PackedGrid, PackedList, RapBinding, TextGroup, TextRecord, TransformGroup, subpicture_groups,
};
pub use assembler::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAssemblyPosition, VvcColourTransformState,
    VvcColourTransformUpdate, VvcFaceVideoAssociation, VvcFaceVideoBaseSource, VvcFaceVideoContext,
    VvcFaceVideoUpdate, VvcHrdInput, VvcLayeredAccessUnit, VvcLayeredAccessUnitAssembler,
    VvcLighting, VvcLightingSignal, VvcNeuralUpdate, VvcNeuralUpdateKind,
    VvcOmnidirectionalSources, VvcParameterSetsInclusionInfo, VvcPictureUnit, VvcProcessingUpdate,
    VvcProcessingUpdateKind, VvcRandomAccess, VvcSignedContentAssociation, VvcSignedContentUpdate,
    VvcSuffixHistory, VvcTextDescriptionUpdate, VvcTypeIIBytes,
};
mod picture;
pub use picture::{VvcPictureHeader, VvcSliceContext, VvcSliceHeader, VvcSliceType};
mod inspection;
pub use inspection::{
    VvcInspectedNal, VvcInspectedSyntax, VvcMissingContext, VvcNalContext, VvcTimingContext,
};
mod config;
mod constraints;
pub use config::VvcConfig;
mod operating_point;
pub(crate) use operating_point::MAX_OLS_INDEX;
pub use operating_point::{VvcOperatingPoint, VvcOpiHistory};
mod layers;
pub use layers::VvcDirectReference;
mod extraction;
pub use extraction::{
    VvcExtractionSource, VvcIndependentSubBitstream, VvcLayerSurvey, VvcNalRewrite, VvcOlsPlan,
    VvcOlsSelection,
};
mod splitter;
pub use splitter::{VvcAccessUnitSplitter, VvcPhysicalAccessUnit};
pub(crate) mod hash;
pub use hash::{VvcHashComponentCheck, VvcHashComponents, VvcHashScope};
mod geometry;
pub use geometry::{VvcReferenceGeometry, VvcReferenceScale};
mod pps;
pub use pps::{VvcPictureParameters, VvcPpsWindow, VvcRectangularSlice, VvcTileGrid};
mod timing;
pub(crate) use timing::removal::OutputTime;
pub use timing::{
    VvcCpbSchedule, VvcGeneralTimingHrd, VvcHrdClock, VvcHrdSublayer, VvcHrdTime, VvcNalHrdLimits,
    VvcTimingHrd,
};
mod slice;
pub use slice::{VvcReferenceSelection, VvcSliceControls};
mod sequence;
pub(crate) use sequence::MAX_DPB_PICTURES;
pub use sequence::{
    VvcChromaQpTable, VvcDpbParameters, VvcLadfInterval, VvcRefPicList, VvcReference,
    VvcSequenceHeader, VvcSpsRangeExtension,
};
mod video;
pub use video::{
    VvcLayerReference, VvcOlsDpb, VvcOlsMode, VvcOutputLayerSet, VvcVideoParameters, VvcVpsDpb,
    VvcVpsLayer, VvcVpsProfile, VvcVpsTiming,
};
mod vui;
pub use vui::{VvcColourVolumeStatus, VvcVuiParameters};
mod weights;
pub use weights::VvcPredictionWeights;
mod subpicture;
pub use subpicture::{VvcSubpicture, VvcSubpictureLayout};

use crate::{VvcCodecError, VvcCodecResult};
use wire_codec::{BitCursor, FieldSpec, RbspByteCursor, ScopeSpec};

/// Future extension bits precede rbsp_stop_one_bit, unlike the byte-counted
/// extensions in a picture or slice header.
fn extension_bits(b: &mut impl RbspByteCursor, field: FieldSpec) -> VvcCodecResult<u32> {
    let n = b.rbsp_data_bits()?.unwrap_or(0);
    if n > 0 {
        b.bit_range(field, n)?;
    }
    Ok(n)
}

fn header_extension(
    b: &mut impl BitCursor,
    len: FieldSpec,
    scope: ScopeSpec,
    byte: FieldSpec,
) -> VvcCodecResult<Vec<u8>> {
    const MAX_EXTENSION_BYTES: u32 = 256;
    let n = ue_max(b, len, MAX_EXTENSION_BYTES)?;
    (0..n)
        .map(|i| Ok(b.scope_indexed(scope, i, |b| b.u8_bits(byte, 8))?))
        .collect()
}

fn extra_bits(
    b: &mut impl BitCursor,
    scope: ScopeSpec,
    field: FieldSpec,
    n: usize,
) -> VvcCodecResult<Vec<bool>> {
    (0..n)
        .map(|i| Ok(b.scope_indexed(scope, i as u32, |b| b.bit(field))?))
        .collect()
}

fn permitted(b: &mut impl BitCursor, flag: FieldSpec, enabled: bool) -> VvcCodecResult<bool> {
    b.try_map_bit(flag, |set| {
        if set && !enabled {
            Err(VvcCodecError::invalid(flag, set))
        } else {
            Ok(set)
        }
    })
}

// §§7.3.2.8 and 7.3.7. A signalled override re-enables filtering when the
// PPS disables it, in which case there is no additional disabled flag.
fn deblocking(
    b: &mut impl BitCursor,
    p: &VvcPictureParameters,
    present: Option<bool>,
    disabled: FieldSpec,
    offsets: [FieldSpec; 6],
) -> VvcCodecResult<(Option<bool>, [Option<i32>; 6])> {
    let mut values = [None; 6];
    if present != Some(true) {
        return Ok((None, values));
    }
    let flag = (p.pps_deblocking_filter_disabled_flag != Some(true))
        .then(|| b.bit(disabled))
        .transpose()?;
    if flag != Some(true) {
        let n = if p.pps_chroma_tool_offsets_present_flag {
            6
        } else {
            2
        };
        for (value, field) in values.iter_mut().zip(offsets).take(n) {
            *value = Some(se_range(b, field, -12, 12)?);
        }
    }
    Ok((flag, values))
}

/// §§7.4.3.4, 7.4.3.8. Positions need not be ordered. Every pair on an axis
/// must be at least one CTU apart, even when positions came from the SPS.
fn virtual_axis(
    b: &mut impl BitCursor,
    count: FieldSpec,
    scope: wire_codec::ScopeSpec,
    position: FieldSpec,
    samples: u32,
    ctu_log2: u8,
    require_one: bool,
) -> VvcCodecResult<Vec<u32>> {
    const UNIT: u32 = 8;
    const MAX_BOUNDARIES: u64 = 3;
    let n = b.try_map_ue(count, |n| {
        if n > MAX_BOUNDARIES || (samples <= UNIT && n != 0) || (require_one && n == 0) {
            Err(VvcCodecError::invalid(count, n))
        } else {
            Ok(n as u32)
        }
    })?;
    let mut positions = Vec::with_capacity(n as usize);
    for i in 0..n {
        let raw = b.scope_indexed(scope, i, |b| {
            b.try_map_ue(position, |v| {
                if v > u64::from(samples.div_ceil(UNIT) - 2)
                    || positions
                        .iter()
                        .any(|&p| (v as u32).abs_diff(p) < (1 << ctu_log2) / UNIT)
                {
                    Err(VvcCodecError::invalid(position, v))
                } else {
                    Ok(v as u32)
                }
            })
        })?;
        positions.push(raw);
    }
    Ok(positions)
}

fn ue_max(b: &mut impl BitCursor, field: FieldSpec, max: u32) -> VvcCodecResult<u32> {
    b.try_map_ue(field, |value| {
        if value > u64::from(max) {
            Err(VvcCodecError::invalid(field, value))
        } else {
            Ok(value as u32)
        }
    })
}

fn se_range(b: &mut impl BitCursor, field: FieldSpec, min: i32, max: i32) -> VvcCodecResult<i32> {
    b.try_map_se(field, |value| {
        if (i64::from(min)..=i64::from(max)).contains(&value) {
            Ok(value as i32)
        } else {
            Err(VvcCodecError::picture(field.descriptor().name))
        }
    })
}

#[cfg(test)]
mod tests;
