//! ITU-T H.266 (01/2026) Annex B and bounded VVC NAL units.
//!
//! A single NAL exposes only its context-free syntax. The bounded
//! [`VvcAccessUnitAssembler`] resolves parameter-set dependencies and validates
//! complete single-layer pictures. It does not decode CABAC or reconstruct pixels.

pub mod access;
pub use access::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAssemblyPosition, VvcConfig, VvcRandomAccess,
    VvcSuffixHistory,
};
mod errors;
pub mod nalu;

pub use errors::{VvcCodecError, VvcCodecResult};
pub use nalu::{VvcLayerId, VvcNaluHeader, VvcNaluType, VvcTemporalIdPlus1};

mod params;
mod profile;
pub use media_standards::{VvcLevelIdc, VvcProfileIdc};
pub use params::{
    VvcApsPrefix, VvcApsType, VvcChromaFormat, VvcPpsPrefix, VvcSampleFormat, VvcSpsPrefix,
    VvcSpsWindow, VvcVpsPrefix,
};
pub use profile::{VvcAdditionalConstraints, VvcGeneralConstraints, VvcProfileTierLevel};

mod syntax;
pub use syntax::{
    VvcAud, VvcAudPicType, VvcDci, VvcOpi, VvcPictureHeaderPrefix, VvcSlicePrefix, VvcSyntax,
};

mod unit;
pub use unit::VvcNalUnit;

pub mod annexb;
pub use annexb::{VvcAnnexB, VvcAnnexBUnit};

#[cfg(test)]
mod tests;
