pub mod packetizer;
pub mod sequencer;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireDecodeWith, WireEncode};

use crate::{
    header::RtpHeader,
    packet::RtpTrivialPacket,
    util::{RtpPacketTrait, RtpPaddedPacketTrait, padding::rtp_need_padding},
};

use super::{RtpH264NalUnit, errors::RtpH264Error};

#[derive(Debug)]
pub struct RtpH264Packet {
    pub header: RtpHeader,
    pub payload: RtpH264NalUnit,
}

impl RtpH264Packet {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.header.encoded_len() + self.payload.encoded_len()
    }
}

impl RtpPaddedPacketTrait for RtpH264Packet {
    #[inline]
    fn raw_encoded_len(&self) -> usize {
        self.encoded_len()
    }
}

impl RtpPacketTrait for RtpH264Packet {
    fn get_header(&self) -> RtpHeader {
        let raw_size = self.raw_encoded_len();
        RtpHeader {
            version: 2,
            padding: rtp_need_padding(raw_size),
            ..self.header.clone()
        }
    }
}

impl WireDecode for RtpH264Packet {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let header = RtpHeader::decode(reader)?;
        Self::decode_with(reader, header)
    }
}

impl WireDecodeWith<RtpHeader> for RtpH264Packet {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtpHeader,
    ) -> Result<Self, Self::Error> {
        let payload = RtpH264NalUnit::decode(reader).inspect_err(|err| {
            tracing::error!(
                "read rtp h264 failed, rtp_header: {:?}, err: {}",
                header,
                err
            );
        })?;
        Ok(Self { header, payload })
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
        self.header.encode(writer)?;
        self.payload.encode(writer)?;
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
        Ok(RtpTrivialPacket {
            header: self.header,
            payload,
        })
    }
}
