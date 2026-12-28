//! H.266 V4 single-layer access units (§7.4.2.4).
mod aps;
pub use aps::{VvcAdaptationParameters, VvcAlfData, VvcApsData, VvcLmcsData, VvcScalingList};
mod assembler;
pub use assembler::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAssemblyPosition, VvcRandomAccess, VvcSuffixHistory,
};
mod picture;
pub use picture::{VvcPictureHeader, VvcSliceContext, VvcSliceHeader, VvcSliceType};
mod config;
pub use config::VvcConfig;
mod pps;
pub use pps::{VvcPictureParameters, VvcPpsWindow, VvcTileGrid};
mod timing;
pub use timing::{VvcCpbSchedule, VvcGeneralTimingHrd, VvcHrdSublayer, VvcTimingHrd};
mod slice;
pub use slice::{VvcReferenceSelection, VvcSliceControls};
mod sequence;
pub use sequence::{
    VvcChromaQpTable, VvcDpbParameters, VvcRefPicList, VvcReference, VvcSequenceHeader,
    VvcVideoParameters,
};

use crate::{VvcCodecError, VvcCodecResult};
use wire_codec::{BitCursor, FieldSpec};

fn disabled(b: &mut impl BitCursor, field: FieldSpec) -> VvcCodecResult<bool> {
    b.try_map_bit(field, |set| {
        if set {
            Err(VvcCodecError::unsupported(field.descriptor().name))
        } else {
            Ok(false)
        }
    })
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
