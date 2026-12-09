use num::ToPrimitive;
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireDecodeWith,
    WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    util::{
        RtpPaddedPacketTrait,
        padding::{rtp_get_padding_size, rtp_need_padding, rtp_write_padding},
    },
};

use super::{RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType};

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum SDESItemType {
    CNAME = 1,
    NAME = 2,
    EMAIL = 3,
    PHONE = 4,
    LOC = 5,
    TOOL = 6,
    NOTE = 7,
    PRIV = 8,
}

impl From<SDESItemType> for u8 {
    fn from(value: SDESItemType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for SDESItemType {
    type Error = RtpError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::CNAME),
            2 => Ok(Self::NAME),
            3 => Ok(Self::EMAIL),
            4 => Ok(Self::PHONE),
            5 => Ok(Self::LOC),
            6 => Ok(Self::TOOL),
            7 => Ok(Self::NOTE),
            8 => Ok(Self::PRIV),
            _ => Err(RtpError::UnknownSdesType(value)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SDESBody {
    length: u8,
    value: String,
}

impl TryFrom<String> for SDESBody {
    type Error = RtpError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > 255 {
            return Err(RtpError::SDESValueTooLarge(value));
        }
        Ok(Self {
            length: value.len().to_u8().unwrap(),
            value,
        })
    }
}

impl SDESBody {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        1 + self.value.len()
    }
}

#[derive(WireSchema)]
#[wire(name = "sdes_body")]
#[wire_transient(length)]
#[wire_transient(value)]
struct SDESBodySchema;

impl WireInspect for SDESBody {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &SDESBodySchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &SDESBodySchema::F;
        let length = cursor.u8(f.length)?;
        let bytes = cursor.bytes(f.value, length as usize)?;
        let value = String::from_utf8(bytes.to_vec())?;
        Ok(Self { length, value })
    }
}

impl WireDecode for SDESBody {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SDESBody {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.length);
        writer.write_slice(self.value.as_bytes());
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[derive(Debug, Clone)]
pub struct SDESItem {
    item_type: SDESItemType,
    item_body: SDESBody,
}

impl SDESItem {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        1 + self.item_body.encoded_len()
    }
}

#[derive(WireSchema)]
#[wire(name = "sdes_item")]
#[wire_transient(item_type)]
#[wire_scope(item_body)]
struct SDESItemSchema;

impl WireInspect for SDESItem {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &SDESItemSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &SDESItemSchema::F;
        let item_type: SDESItemType = cursor.try_map_u8(f.item_type, SDESItemType::try_from)?;
        if item_type == SDESItemType::PRIV {
            todo!()
        }
        let item_body = cursor.scope(f.item_body, SDESBody::decode_wire)?;
        Ok(Self {
            item_type,
            item_body,
        })
    }
}

impl WireDecode for SDESItem {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SDESItem {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.item_type.into());
        self.item_body.encode(writer)?;
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[derive(Debug, Clone)]
pub struct SDESChunk {
    pub ssrc: u32,
    pub items: Vec<SDESItem>,
}

impl SDESChunk {
    pub fn encoded_len(&self) -> usize {
        let len = self.raw_encoded_len();
        if len.is_multiple_of(4) {
            len + 4
        } else {
            rtp_get_padding_size(len) + len
        }
    }
}

impl RtpPaddedPacketTrait for SDESChunk {
    fn raw_encoded_len(&self) -> usize {
        4 + self.items.iter().map(|v| v.encoded_len()).sum::<usize>()
    }
}

#[derive(WireSchema)]
#[wire(name = "sdes_chunk")]
#[wire_transient(ssrc, hex)]
#[wire_transient(item_type)]
#[wire_transient(padding)]
#[wire_scope(item_body)]
struct SDESChunkSchema;

impl WireInspect for SDESChunk {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &SDESChunkSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &SDESChunkSchema::F;
        let ssrc = cursor.u32_be(f.ssrc)?;
        let mut bytes_read = 4usize;
        let mut items = Vec::new();
        let mut idx = 0usize;
        loop {
            let raw_type = cursor.u8_indexed(f.item_type, idx as u32)?;
            bytes_read += 1;
            if raw_type == 0 {
                let rem = bytes_read % 4;
                if rem != 0 {
                    cursor.advance(f.padding, 4 - rem)?;
                }
                break;
            }
            let item_type: SDESItemType = raw_type.try_into()?;
            if item_type == SDESItemType::PRIV {
                todo!()
            }
            let item_body = cursor.scope_indexed(f.item_body, idx as u32, SDESBody::decode_wire)?;
            bytes_read += item_body.encoded_len();
            items.push(SDESItem {
                item_type,
                item_body,
            });
            idx += 1;
        }

        Ok(Self { ssrc, items })
    }
}

impl WireDecode for SDESChunk {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SDESChunk {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.ssrc);
        for item in &self.items {
            item.encode(writer)?;
        }
        let raw_len = self.raw_encoded_len();
        let padding_size = rtp_get_padding_size(raw_len);
        if padding_size == 0 {
            writer.write_u32_be(0);
        } else {
            writer.write_zeros(padding_size);
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

// @see: RFC 3550 6.5 SDES: Source Description RTCP Packet
/// ```text
///         0                   1                   2                   3
///         0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// header |V=2|P|    SC   |  PT=SDES=202  |             length            |
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// chunk  |                             SSRC/CSRC_1                       |
///     1  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                             SDES items                        |
///        |                                ...                            |
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// chunk  |                             SSRC/CSRC_2                       |
///     2  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                             SDES items                        |
///        |                                ...                            |
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// ```
#[derive(Debug, Default, Clone)]
pub struct RtcpSourceDescriptionPacket {
    pub header: RtcpCommonHeader,
    pub chunks: Vec<SDESChunk>,
}

impl RtcpPacketSizeTrait for RtcpSourceDescriptionPacket {
    fn raw_encoded_len(&self) -> usize {
        RtcpCommonHeader::LEN + self.chunks.iter().map(|v| v.encoded_len()).sum::<usize>()
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let raw_size = self.raw_encoded_len();
        RtcpCommonHeader {
            version: 2,
            padding: rtp_need_padding(raw_size),
            count: self.chunks.len() as u8,
            payload_type: RtcpPayloadType::SourceDescription,
            length: (self.encoded_len() / 4 - 1) as u16,
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "rtcp_sdes_packet")]
#[wire_scope(chunk)]
struct RtcpSourceDescriptionPacketSchema;

impl WireInspectWith<RtcpCommonHeader> for RtcpSourceDescriptionPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtcpSourceDescriptionPacketSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        if header.payload_type != RtcpPayloadType::SourceDescription {
            return Err(RtpError::WrongPayloadType(format!(
                "expect sdes payload type got {:?} instead",
                header.payload_type
            )));
        }

        let f = &RtcpSourceDescriptionPacketSchema::F;
        let mut chunks = Vec::with_capacity(header.count as usize);
        for i in 0..header.count as usize {
            chunks.push(cursor.scope_indexed(f.chunk, i as u32, SDESChunk::decode_wire)?);
        }

        Ok(Self { header, chunks })
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpSourceDescriptionPacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for RtcpSourceDescriptionPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let raw_size = self.raw_encoded_len();
        self.get_header().encode(writer)?;
        for chunk in &self.chunks {
            chunk.encode(writer)?;
        }
        rtp_write_padding(writer, raw_size);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl RtcpSourceDescriptionPacket {
    pub fn builder() -> RtcpSourceDescriptionPacketBuilder {
        RtcpSourceDescriptionPacketBuilder::new()
    }

    pub fn get_cname(&self) -> Option<String> {
        self.chunks.iter().find_map(|v| {
            v.items.iter().find_map(|item| {
                if !matches!(item.item_type, SDESItemType::CNAME) {
                    return None;
                }
                Some(item.item_body.value.clone())
            })
        })
    }

    pub fn get_cname_of(&self, ssrc: u32) -> Option<String> {
        self.chunks.iter().find_map(|v| {
            if v.ssrc != ssrc {
                return None;
            }
            v.items.iter().find_map(|item| {
                if !matches!(item.item_type, SDESItemType::CNAME) {
                    return None;
                }
                Some(item.item_body.value.clone())
            })
        })
    }
}

#[derive(Debug, Default)]
pub struct RtcpSourceDescriptionPacketBuilder(RtcpSourceDescriptionPacket);

impl RtcpSourceDescriptionPacketBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn build(mut self) -> RtpResult<RtcpSourceDescriptionPacket> {
        if self.0.chunks.len() > 31 {
            return Err(RtpError::SDESTooManyChunks);
        }
        self.0.header = self.0.get_header();
        Ok(self.0)
    }

    pub fn item(mut self, ssrc: u32, item: SDESItem) -> Self {
        if let Some(chunk) = self.0.chunks.iter_mut().find(|v| v.ssrc == ssrc) {
            chunk.items.push(item);
        } else {
            self.0.chunks.push(SDESChunk {
                ssrc,
                items: vec![item],
            });
        }
        self
    }

    fn item_from_parts(self, ssrc: u32, item_type: SDESItemType, value: String) -> RtpResult<Self> {
        let item_body = SDESBody::try_from(value);
        item_body.map(|v| {
            self.item(
                ssrc,
                SDESItem {
                    item_type,
                    item_body: v,
                },
            )
        })
    }

    pub fn cname(self, ssrc: u32, cname: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::CNAME, cname)
    }

    pub fn name(self, ssrc: u32, name: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::NAME, name)
    }

    pub fn email(self, ssrc: u32, email: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::EMAIL, email)
    }

    pub fn phone(self, ssrc: u32, phone: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::PHONE, phone)
    }

    pub fn loc(self, ssrc: u32, loc: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::LOC, loc)
    }

    pub fn tool(self, ssrc: u32, tool: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::TOOL, tool)
    }

    pub fn note(self, ssrc: u32, note: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::NOTE, note)
    }

    pub fn private(self, ssrc: u32, value: String) -> RtpResult<Self> {
        self.item_from_parts(ssrc, SDESItemType::PRIV, value)
    }
}
