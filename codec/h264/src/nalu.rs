use std::fmt;

use tokio_util::bytes::Bytes;
use wire_codec::WireSchema;

use crate::nalu_header::NaluHeader;

/// H.264 NAL Unit with wire-native EBSP `body` (`0x00 0x00 0x03` preserved zero-copy).
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "h264_nal_unit", spec = media_standards::H264_V15, syntax = "7.3.1", semantics = "7.4.1")]
pub struct NalUnit {
    /// One-byte NAL unit header carrying reference priority and payload type.
    pub header: NaluHeader,
    /// Wire-ready EBSP payload bytes excluding the 1-byte NAL header.
    pub body: Bytes,
}

impl NalUnit {
    pub const HEADER_LEN: usize = 1;

    #[inline]
    pub const fn new(header: NaluHeader, body: Bytes) -> Self {
        Self { header, body }
    }

    /// Exact encoded byte length (`1 + body.len()`) in O(1).
    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::HEADER_LEN + self.body.len()
    }
}

impl fmt::Debug for NalUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "nal_header: {:?}, payload length: {}",
            self.header,
            self.body.len()
        )
    }
}
