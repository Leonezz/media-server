use tokio_util::bytes::Bytes;
use wire_codec::WireSchema;

pub mod builder;
pub mod framed;
pub mod reader;
pub mod writer;

pub(crate) const DOLLAR_SIGN: u8 = 0x24;

///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |   "$" = 36    |   Channel ID  |        Length in octets       |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// :         Binary data (Length according to Length field)        :
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtsp_interleaved_packet")]
#[wire_transient(dollar_sign, hex)]
#[wire_transient(length, unit = "bytes")]
pub struct RtspInterleavedPacket {
    pub channel_id: u8,
    pub payload: Bytes,
}

impl RtspInterleavedPacket {
    pub fn builder() -> builder::RtspInterleavedPacketBuilder {
        builder::RtspInterleavedPacketBuilder::new()
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        4 + self.payload.len()
    }
}
