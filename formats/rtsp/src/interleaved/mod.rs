use bytes::Bytes;
use wire_codec::WireSchema;

#[cfg(feature = "framed")]
pub mod framed;
pub mod reader;
pub mod writer;

pub(crate) const DOLLAR_SIGN: u8 = 0x24;

/// Embedded (interleaved) binary data frame multiplexed on an RTSP TCP connection.
///
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |   "$" = 36    |   Channel ID  |        Length in octets       |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// :         Binary data (Length according to Length field)        :
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///
#[derive(Debug, Clone, WireSchema)]
#[wire(
    name = "rtsp_interleaved_packet",
    spec = media_standards::RFC7826,
    syntax = "14",
    reference(spec = media_standards::RFC2326, clause = "10.12", role = syntax)
)]
#[wire_transient(
    dollar_sign,
    domain = Fixed,
    hex,
    constraint = "14",
    reference(spec = media_standards::RFC2326, clause = "10.12", role = constraint),
    doc = "Interleaved frame magic marker ('$', 0x24).",
    note = "Must be 0x24 (ASCII '$')."
)]
#[wire_transient(
    length,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Payload byte length in network byte order (0..=65535)."
)]
pub struct RtspInterleavedPacket {
    /// Interleaved channel identifier negotiated via the Transport header (0..=255).
    #[wire(domain = Negotiated)]
    pub channel_id: u8,
    /// Binary payload bytes carried on the interleaved channel (typically RTP or RTCP).
    #[wire(domain = Opaque)]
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
