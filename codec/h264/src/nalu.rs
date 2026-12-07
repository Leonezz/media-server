use std::fmt;

use tokio_util::bytes::Bytes;
use utils::traits::dynamic_sized_packet::DynamicSizedPacket;

use crate::nalu_header::NaluHeader;

/// H.264 NAL Unit with wire-native EBSP `body` (`0x00 0x00 0x03` preserved zero-copy).
#[derive(Clone, PartialEq, Eq)]
pub struct NalUnit {
    pub header: NaluHeader,
    /// Wire-ready EBSP payload bytes excluding the 1-byte NAL header.
    pub body: Bytes,
}

impl NalUnit {
    #[inline]
    pub const fn new(header: NaluHeader, body: Bytes) -> Self {
        Self { header, body }
    }

    /// Exact encoded byte length (`1 + body.len()`) in O(1).
    #[inline]
    pub fn encoded_len(&self) -> usize {
        1 + self.body.len()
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

impl DynamicSizedPacket for NalUnit {
    #[inline]
    fn get_packet_bytes_count(&self) -> usize {
        self.encoded_len()
    }
}
