use wire_codec::InspectLabel;

use crate::errors::FLVError;

pub mod ex_audio;
pub mod ex_video;

pub const fn make_four_cc(cc: &str) -> u32 {
    assert!(cc.len() == 4);
    let bytes = cc.as_bytes();

    (bytes[0] as u32) << 24 | (bytes[1] as u32) << 16 | (bytes[2] as u32) << 8 | (bytes[3] as u32)
}

/// Enhanced RTMP v2 multitrack container mode shared by audio and video streams.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.av_multitrack_type", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum AvMultiTrackType {
    /// Single identified track carrying its payload in the tag body.
    OneTrack = 0,
    /// Multiple tracks sharing a single FourCC codec with length-delimited payloads.
    ManyTracks = 1,
    /// Multiple tracks each declaring its own FourCC codec and length-delimited payload.
    ManyTracksManyCodecs = 2,
}

impl From<AvMultiTrackType> for u8 {
    fn from(value: AvMultiTrackType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AvMultiTrackType {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::OneTrack),
            1 => Ok(Self::ManyTracks),
            2 => Ok(Self::ManyTracksManyCodecs),
            _ => Err(FLVError::UnknownMultiTrackType(value)),
        }
    }
}
