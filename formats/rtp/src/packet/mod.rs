pub mod framed;
pub mod packetizer;
pub mod sequencer;

use packetizer::RtpTrivialPacketBuilder;
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::RtpError,
    header::RtpHeader,
    util::{
        RtpPacketTrait, RtpPaddedPacketTrait,
        padding::{rtp_get_padding_size, rtp_need_padding, rtp_write_padding},
    },
};

#[derive(Debug, Clone)]
pub struct RtpTrivialPacket {
    pub header: RtpHeader,
    pub payload: Bytes,
}

impl RtpTrivialPacket {
    pub fn builder() -> RtpTrivialPacketBuilder {
        Default::default()
    }

    pub fn new(header: RtpHeader, payload: Bytes) -> Self {
        let mut result = Self { header, payload };
        let raw_size = result.raw_encoded_len();
        result.header.padding = rtp_need_padding(raw_size);
        result
    }

    #[inline]
    pub fn raw_encoded_len(&self) -> usize {
        self.header.encoded_len() + self.payload.len()
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        let raw_size = self.raw_encoded_len();
        raw_size + rtp_get_padding_size(raw_size)
    }
}

impl RtpPaddedPacketTrait for RtpTrivialPacket {
    #[inline]
    fn raw_encoded_len(&self) -> usize {
        self.raw_encoded_len()
    }
}

impl RtpPacketTrait for RtpTrivialPacket {
    fn get_header(&self) -> RtpHeader {
        let raw_size = self.raw_encoded_len();
        RtpHeader {
            version: 2,
            padding: rtp_need_padding(raw_size),
            extension: self.header.extension,
            csrc_count: self.header.csrc_list.len() as u8,
            marker: self.header.marker,
            payload_type: self.header.payload_type,
            sequence_number: self.header.sequence_number,
            timestamp: self.header.timestamp,
            ssrc: self.header.ssrc,
            csrc_list: self.header.csrc_list.clone(),
            header_extension: self.header.header_extension.clone(),
        }
    }
}

impl WireDecode for RtpTrivialPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let header = RtpHeader::decode(reader)?;
        if !reader.has_remaining() {
            return Err(RtpError::EmptyPayload);
        }
        let payload_size = reader.remaining();
        let payload = reader.read_remaining_bytes();

        if header.padding {
            let padding_size = *payload.last().unwrap() as usize;
            if padding_size == 0 || padding_size > payload_size {
                return Err(RtpError::BadPaddingSize(padding_size));
            }
            Ok(Self {
                header,
                payload: payload.slice(..payload_size - padding_size),
            })
        } else {
            Ok(Self { header, payload })
        }
    }
}

impl WireEncode for RtpTrivialPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let raw_size = self.raw_encoded_len();
        self.get_header().encode(writer)?;
        writer.write_slice(&self.payload);
        rtp_write_padding(writer, raw_size);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
