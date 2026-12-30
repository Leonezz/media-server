use wire_codec::InspectLabel;

use crate::errors::FLVError;

pub mod ex_audio;
pub mod ex_video;

// Both ModEx headers use the same escape byte. Only the inline range carries a length.
wire_codec::value_table! {
    ModExSize, "flv.mod_ex_data_size", media_standards::ENHANCED_RTMP_V2, None,
    [
        (Range(0, u8::MAX as u64 - 1), Assigned, "Inline", "The payload length in bytes is this value plus one."),
        (Exact(u8::MAX as u64), Assigned, "Extended", "The next 16 bits give the payload length in bytes minus one."),
    ]
}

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

#[cfg(test)]
fn coverage(tree: &wire_codec::SyntaxTree, len: usize) {
    use wire_codec::{FieldRole, NodeStatus};

    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    assert!(tree.diagnostics.is_empty());
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok);
        let mut pos = node.span.start;
        let mut visited = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(node.id)) {
            if child.role() == FieldRole::Computed {
                assert_eq!(child.span.effective_bits, 0);
                continue;
            }
            assert_eq!(pos, child.span.start, "{}", child.name());
            assert!(child.span.end <= node.span.end);
            pos = child.span.end;
            visited = true;
        }
        if visited {
            assert_eq!(pos, node.span.end, "{}", node.name());
        }
    }
}
