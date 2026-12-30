//! ITU-T H.266 (01/2026) Annex B and bounded VVC NAL units.
//!
//! A single NAL exposes only its context-free syntax. The bounded
//! [`VvcAccessUnitAssembler`] resolves parameter-set dependencies and validates
//! complete single-layer pictures. The optional `decode` feature reconstructs
//! these pictures separately from the output-order model.

pub mod access;
pub use access::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAssemblyPosition, VvcConfig, VvcRandomAccess,
    VvcSuffixHistory,
};
pub mod decode;
mod errors;
pub mod nalu;
pub mod output;

pub use errors::{VvcCodecError, VvcCodecResult};
pub use nalu::{VvcLayerId, VvcNaluHeader, VvcNaluType, VvcTemporalIdPlus1};

mod params;
mod profile;
pub use codec_h26x::VvcLevelIdc;
pub use media_standards::VvcProfileIdc;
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
pub use annexb::{VvcAnnexB, VvcAnnexBStream, VvcAnnexBUnit};

#[cfg(test)]
mod tests;
