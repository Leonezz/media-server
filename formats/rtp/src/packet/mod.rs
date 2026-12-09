pub mod framed;
pub mod packetizer;
pub mod sequencer;

use packetizer::RtpTrivialPacketBuilder;
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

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

#[derive(WireSchema)]
#[wire(name = "rtp_trivial_packet")]
#[wire_scope(header)]
#[wire_transient(payload)]
struct RtpTrivialPacketSchema;

impl WireInspect for RtpTrivialPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtpTrivialPacketSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpTrivialPacketSchema::F;
        let header = cursor.scope(f.header, RtpHeader::decode_wire)?;
        if cursor.peek_up_to(&mut [0u8; 1]) == 0 {
            return Err(RtpError::EmptyPayload);
        }
        let payload = cursor.remaining_bytes(f.payload);
        let payload_size = payload.len();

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

impl WireDecode for RtpTrivialPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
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
