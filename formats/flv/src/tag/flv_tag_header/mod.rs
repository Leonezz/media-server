use wire_codec::{InspectLabel, WireSchema};

use crate::errors::FLVError;

pub mod reader;
pub mod writer;

#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, InspectLabel)]
#[inspect(table = "flv.tag_type", spec = media_standards::FLV_10_1, clause = "Annex E.4.1")]
pub enum FLVTagType {
    /// Audio tag with a sound format header.
    Audio = 8,
    /// Video tag with a frame type and video format header.
    Video = 9,
    /// Script data such as stream metadata.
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
#[wire(name = "flv_tag_header", spec = media_standards::FLV_10_1, syntax = "Annex E.4.1")]
#[wire_scope(
    tag_flags,
    doc = "MSB-first bitfield byte packing the 2 reserved bits, the Filter flag, and the 5-bit TagType."
)]
#[wire_transient(
    reserved_2bits,
    domain = Reserved,
    doc = "Two high bits reserved as zero in the FLV tag flags byte."
)]
#[wire_transient(
    timestamp_low24,
    domain = Numeric,
    unit = "ms",
    doc = "Low 24 bits of the tag timestamp."
)]
#[wire_transient(timestamp_extended, domain = Numeric, doc = "High byte of the tag timestamp.")]
#[wire_transient(
    stream_id,
    domain = Fixed,
    note = "Must be zero.",
    constraint = "Annex E.4.1",
    doc = "Big-endian 24-bit stream identifier, always zero in standard FLV files."
)]
#[wire_computed(
    effective_timestamp_ms,
    domain = Numeric,
    unit = "ms",
    doc = "Signed 32-bit tag time in milliseconds formed by TimestampExtended and Timestamp."
)]
pub struct FLVTagHeader {
    /// Selects the payload grammar following the tag header.
    #[wire(values = FLVTagType)]
    pub tag_type: FLVTagType,
    /// Bytes in the tag body, excluding the tag header and PreviousTagSize.
    #[wire(unit = "bytes", quantity = PayloadBytes)]
    pub data_size: u32,
    /// Raw 32-bit pattern of the signed timestamp in milliseconds relative to the first tag.
    #[wire(domain = Numeric, unit = "ms")]
    pub timestamp: u32,
    /// Set if a filter header precedes the payload, clear for an unfiltered tag.
    #[wire(domain = Flag)]
    pub filter_enabled: bool,
}

/// Fixed tag prefix including the observed StreamID. Keep that reserved
/// field available to transport taps without adding it to authored tags.
#[derive(Debug)]
pub struct TagPrefix {
    pub header: FLVTagHeader,
    pub stream_id: u32,
}

impl TagPrefix {
    pub(crate) fn tag_len(&self) -> u32 {
        FLVTagHeader::LEN as u32 + self.header.data_size
    }
}

impl FLVTagHeader {
    pub const LEN: usize = 11;

    /// FLV Annex E.4.1 defines the combined tag time as SI32. Keep the
    /// original bits available for round trips and unsigned RTMP clocks.
    pub const fn signed_timestamp_ms(&self) -> i32 {
        self.timestamp as i32
    }
}
