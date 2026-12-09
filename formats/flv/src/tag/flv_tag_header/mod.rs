use wire_codec::{InspectLabel, WireSchema};

use crate::errors::FLVError;

pub mod reader;
pub mod writer;

#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, InspectLabel)]
pub enum FLVTagType {
    Audio = 8,
    Video = 9,
    Script = 18,
}

impl From<FLVTagType> for u8 {
    fn from(value: FLVTagType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for FLVTagType {
    type Error = FLVError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            8 => Ok(FLVTagType::Audio),
            9 => Ok(FLVTagType::Video),
            18 => Ok(FLVTagType::Script),
            _ => Err(FLVError::UnknownFLVTagType(value)),
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(name = "flv_tag_header")]
#[wire_scope(tag_flags)]
#[wire_transient(reserved_2bits)]
#[wire_transient(timestamp_low24)]
#[wire_transient(timestamp_extended)]
#[wire_transient(stream_id)]
#[wire_computed(effective_timestamp_ms, doc = "Combined 31-bit FLV timestamp in ms")]
pub struct FLVTagHeader {
    pub tag_type: FLVTagType,
    #[wire(unit = "bytes")]
    pub data_size: u32,
    #[wire(unit = "ms")]
    pub timestamp: u32,
    pub filter_enabled: bool,
    // stream_id: u32, // always 0
}

impl FLVTagHeader {
    pub const LEN: usize = 11;
}
