pub mod packetizer;
pub mod sequencer;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireDecodeWith, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{header::RtpHeader, packet::RtpTrivialPacket};

use super::{RtpH264NalUnit, errors::RtpH264Error};

#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_packet")]
#[wire_transient(padding_bytes)]
pub struct RtpH264Packet {
    pub header: RtpHeader,
    pub payload: RtpH264NalUnit,
}

impl RtpH264Packet {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        let size = self.header.encoded_len() + self.payload.encoded_len();
        size + crate::util::padding::rtp_get_padding_size(size)
    }
}

impl WireInspect for RtpH264Packet {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (header, padded) = cursor.scope(f.header, RtpHeader::decode_parts)?;
        if padded {
            let (len, padding) = crate::packet::payload_bounds(cursor, true)?;
            let payload = cursor.sub_bytes(f.payload, len, RtpH264NalUnit::decode_wire)?;
            cursor.advance(f.padding_bytes, usize::from(padding))?;
            return Ok(Self { header, payload });
        }
        Self::decode_wire_with(cursor, header)
    }
}

impl WireDecode for RtpH264Packet {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspectWith<RtpHeader> for RtpH264Packet {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtpHeader,
    ) -> Result<Self, Self::Error> {
        let payload = cursor
            .scope(Self::F.payload, RtpH264NalUnit::decode_wire)
            .inspect_err(|err| {
                tracing::error!(
                    "read rtp h264 failed, rtp_header: {:?}, err: {}",
                    header,
                    err
                );
            })?;
        Ok(Self { header, payload })
    }
}

impl WireDecodeWith<RtpHeader> for RtpH264Packet {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtpHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl TryFrom<RtpTrivialPacket> for RtpH264Packet {
    type Error = RtpH264Error;

    fn try_from(value: RtpTrivialPacket) -> Result<Self, Self::Error> {
        Self::decode_with_from_bytes(value.payload, value.header)
    }
}

impl WireEncode for RtpH264Packet {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let payload = self.payload.encode_to_bytes()?;
        RtpTrivialPacket::new(self.header.clone(), payload).encode(writer)?;
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl TryInto<RtpTrivialPacket> for RtpH264Packet {
    type Error = RtpH264Error;

    fn try_into(self) -> Result<RtpTrivialPacket, Self::Error> {
        let payload = self.payload.encode_to_bytes()?;
        Ok(RtpTrivialPacket::new(self.header, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::bytes::Bytes;

    #[test]
    fn padded_h264_keeps_the_payload_inspection_tree_and_excludes_the_trailer() {
        let bytes = RtpTrivialPacket::new(
            RtpHeader::default(),
            Bytes::from_static(&[0x65, 0x11, 0x22]),
        )
        .encode_to_bytes()
        .unwrap();
        let report = RtpH264Packet::inspect_bytes(bytes.clone());
        assert!(report.tree.find_by_path("payload.first_byte").is_some());
        assert!(report.tree.find_by_path("padding_bytes").is_some());
        let decoded = RtpH264Packet::decode_from_bytes(bytes.clone()).unwrap();
        assert_eq!(decoded.payload.encoded_len(), 3);
        assert_eq!(decoded.encode_to_bytes().unwrap(), bytes);
    }
}
