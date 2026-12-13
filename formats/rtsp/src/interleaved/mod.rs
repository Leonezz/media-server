use tokio_util::bytes::Bytes;
use wire_codec::WireSchema;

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
    payload: Bytes,
}

impl RtspInterleavedPacket {
    pub fn try_new(channel_id: u8, payload: Bytes) -> crate::errors::RtspMessageResult<Self> {
        if payload.len() > usize::from(u16::MAX) {
            return Err(
                crate::errors::RtspMessageError::InvalidInterleavedDataLength(payload.len()),
            );
        }
        Ok(Self {
            channel_id,
            payload,
        })
    }

    pub fn payload(&self) -> &Bytes {
        &self.payload
    }

    pub fn into_payload(self) -> Bytes {
        self.payload
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        4 + self.payload.len()
    }
}
