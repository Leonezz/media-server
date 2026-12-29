use bytes::Buf;
use num::ToPrimitive;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireDecodeWith,
    WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    util::padding::{rtp_get_padding_size, rtp_need_padding, rtp_write_padding},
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

// END terminates a chunk before the item parser runs. It has no SDESItemType variant.
wire_codec::value_table! {
    SdesItemCode, "rtcp.sdes.item_type", media_standards::RFC3550, "6.5",
    [
        (Exact(0), Assigned, "END", "End of the source description chunk's item list."),
        (Exact(SDESItemType::CNAME as u64), Assigned, "CNAME", "Canonical name for the source."),
        (Exact(SDESItemType::NAME as u64), Assigned, "NAME", "User's display name."),
        (Exact(SDESItemType::EMAIL as u64), Assigned, "EMAIL", "Electronic mail address."),
        (Exact(SDESItemType::PHONE as u64), Assigned, "PHONE", "Telephone number."),
        (Exact(SDESItemType::LOC as u64), Assigned, "LOC", "Geographic location."),
        (Exact(SDESItemType::TOOL as u64), Assigned, "TOOL", "Application or tool name."),
        (Exact(SDESItemType::NOTE as u64), Assigned, "NOTE", "Transient status message."),
        (Exact(SDESItemType::PRIV as u64), Assigned, "PRIV", "Private extension identified by its prefix."),
    ]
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

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sdes_body", spec = media_standards::RFC3550, syntax = "6.5")]
#[wire_transient(
    prefix_length,
    domain = Numeric,
    doc = "Byte length of the PRIV item prefix string (present only for item_type PRIV)."
)]
pub struct SDESBody {
    /// Byte length of the SDES item payload following this octet (for PRIV, includes the 1-byte prefix_length and prefix).
    #[wire(domain = Numeric)]
    length: u8,
    /// UTF-8 application prefix string identifying a private extension (present only for item_type PRIV).
    #[wire(domain = Identifier)]
    prefix: Option<String>,
    /// UTF-8 text without a terminator. For a private item, subtract the prefix length byte and the prefix itself from the item length.
    #[wire(domain = Text)]
    value: String,
}

impl TryFrom<String> for SDESBody {
    type Error = RtpError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > 255 {
            return Err(RtpError::SDESValueTooLarge(value.len()));
        }
        Ok(Self {
            length: value.len().to_u8().unwrap(),
            prefix: None,
            value,
        })
    }
}

impl SDESBody {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        1 + usize::from(self.length)
    }

    fn read_item<C: ByteCursor>(cursor: &mut C, kind: SDESItemType) -> RtpResult<Self> {
        if kind != SDESItemType::PRIV {
            return Self::decode_wire(cursor);
        }
        let f = &Self::F;
        let length = cursor.u8(f.length)?;
        let invalid = || wire_codec::WireCodecError::InvalidData("invalid PRIV prefix length");
        let payload_len = length.checked_sub(1).ok_or_else(invalid)?;
        let prefix_len = cursor.u8(f.prefix_length)?;
        let value_len = payload_len.checked_sub(prefix_len).ok_or_else(invalid)?;
        let prefix = std::str::from_utf8(&cursor.bytes(f.prefix, prefix_len.into())?)?.to_owned();
        let value = std::str::from_utf8(&cursor.bytes(f.value, value_len.into())?)?.to_owned();
        Ok(Self {
            length,
            prefix: Some(prefix),
            value,
        })
    }
}

impl WireInspect for SDESBody {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let length = cursor.u8(f.length)?;
        let bytes = cursor.bytes(f.value, length as usize)?;
        let value = std::str::from_utf8(&bytes)?.to_owned();
        Ok(Self {
            length,
            prefix: None,
            value,
        })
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
        if let Some(prefix) = &self.prefix {
            writer.write_u8(prefix.len() as u8);
            writer.write_slice(prefix.as_bytes());
        }
        writer.write_slice(self.value.as_bytes());
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sdes_item", spec = media_standards::RFC3550, syntax = "6.5")]
pub struct SDESItem {
    /// 1-byte SDES item type code (1=CNAME through 8=PRIV) selecting how item_body is interpreted.
    #[wire(values = SdesItemCode)]
    item_type: SDESItemType,
    /// Length-prefixed UTF-8 item payload (with an additional prefix string for PRIV items).
    #[wire(domain = Structure)]
    item_body: SDESBody,
}

impl SDESItem {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        1 + self.item_body.encoded_len()
    }
}

impl WireInspect for SDESItem {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let item_type: SDESItemType = cursor.try_map_u8(f.item_type, SDESItemType::try_from)?;
        let item_body = cursor.scope(f.item_body, |c| SDESBody::read_item(c, item_type))?;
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

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sdes_chunk", spec = media_standards::RFC3550, syntax = "6.5")]
#[wire_transient(
    item_type,
    values = SdesItemCode,
    doc = "Indexed 1-byte SDES item type code (1..=8), or 0 terminating this chunk's item list."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Zero padding bytes (1..=3) after the terminating 0-type octet to align the chunk to a 32-bit boundary."
)]
#[wire_scope(
    item_body,
    doc = "Length-prefixed SDES item paired by index with the preceding nonzero item type."
)]
pub struct SDESChunk {
    /// SSRC or CSRC of the source described by the items in this chunk.
    #[wire(domain = Identifier, hex)]
    pub ssrc: u32,
    #[wire(skip)]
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

impl SDESChunk {
    fn raw_encoded_len(&self) -> usize {
        4 + self.items.iter().map(|v| v.encoded_len()).sum::<usize>()
    }
}

impl WireInspect for SDESChunk {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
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
            let item_body = cursor.scope_indexed(f.item_body, idx as u32, |c| {
                SDESBody::read_item(c, item_type)
            })?;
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
#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtcp_sdes_packet", spec = media_standards::RFC3550, syntax = "6.5")]
pub struct RtcpSourceDescriptionPacket {
    /// Indexed per-source SDES chunks (0..=31, count given by common header SC).
    #[wire(domain = Structure, rename = "chunk")]
    chunks: Vec<SDESChunk>,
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
            count: u8::try_from(self.chunks.len()).expect("validated SDES chunk count"),
            payload_type: RtcpPayloadType::SourceDescription,
            length: RtcpCommonHeader::checked_length(raw_size).expect("validated SDES length"),
        }
    }
}

impl WireInspectWith<RtcpCommonHeader> for RtcpSourceDescriptionPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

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

        let f = &Self::F;
        let mut chunks = Vec::with_capacity(header.count as usize);
        for i in 0..header.count as usize {
            chunks.push(cursor.scope_indexed(f.chunks, i as u32, SDESChunk::decode_wire)?);
        }

        let packet = Self { chunks };
        RtcpCommonHeader::checked_length(packet.raw_encoded_len())?;
        Ok(packet)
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

    pub fn chunks(&self) -> &[SDESChunk] {
        &self.chunks
    }

    pub fn get_cname(&self) -> Option<&str> {
        self.chunks.iter().find_map(|v| {
            v.items.iter().find_map(|item| {
                if !matches!(item.item_type, SDESItemType::CNAME) {
                    return None;
                }
                Some(item.item_body.value.as_str())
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

    pub fn build(self) -> RtpResult<RtcpSourceDescriptionPacket> {
        RtcpCommonHeader::checked_length(self.0.raw_encoded_len())?;
        Ok(self.0)
    }

    pub fn item(mut self, ssrc: u32, item: SDESItem) -> RtpResult<Self> {
        if let Some(chunk) = self.0.chunks.iter_mut().find(|v| v.ssrc == ssrc) {
            chunk.items.push(item);
        } else {
            if self.0.chunks.len() == 31 {
                return Err(RtpError::SDESTooManyChunks);
            }
            self.0.chunks.push(SDESChunk {
                ssrc,
                items: vec![item],
            });
        }
        Ok(self)
    }

    fn item_from_parts(self, ssrc: u32, item_type: SDESItemType, value: String) -> RtpResult<Self> {
        let item_body = SDESBody::try_from(value);
        item_body.and_then(|v| {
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
        self.private_with_prefix(ssrc, String::new(), value)
    }

    pub fn private_with_prefix(self, ssrc: u32, prefix: String, value: String) -> RtpResult<Self> {
        let bytes = 1 + prefix.len() + value.len();
        let length = u8::try_from(bytes).map_err(|_| RtpError::SDESValueTooLarge(bytes))?;
        self.item(
            ssrc,
            SDESItem {
                item_type: SDESItemType::PRIV,
                item_body: SDESBody {
                    length,
                    prefix: Some(prefix),
                    value,
                },
            },
        )
    }
}

#[test]
fn sdes_item_codes_include_the_chunk_terminator_but_do_not_infer_it_on_short_reads() {
    let chunk = b"\0\0\0\x01\x01\x01x\0";
    let item = SDESItem::inspect_slice(&chunk[4..7]);
    let parsed = item.parsed.unwrap();
    assert_eq!(parsed.item_type, SDESItemType::CNAME);
    assert_eq!(parsed.item_body.value, "x");
    let kind = item.tree.find_by_path("item_type").unwrap();
    assert_eq!(kind.span.byte_range(), 0..1);
    assert_eq!(kind.value_info().unwrap().label, "CNAME");

    // The chunk reads each type itself, including END, and delegates only the body.
    let report = SDESChunk::inspect_slice(chunk);
    assert_eq!(report.parsed.unwrap().items.len(), 1);
    for (path, span, label) in [
        ("item_type[0]", 4..5, "CNAME"),
        ("item_type[1]", 7..8, "END"),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.span.byte_range(), span);
        assert_eq!(node.value_info().unwrap().label, label);
    }
    let body = report.tree.find_by_path("item_body[0]").unwrap();
    assert_eq!(body.span.byte_range(), 5..7);
    for bytes in [b"\0\0\0\x01".as_slice(), b"\0\0\0\x01\xff"] {
        let report = SDESChunk::inspect_bytes(bytes.into());
        assert!(report.parsed.is_err());
        assert!(
            report
                .tree
                .find_by_path("item_type[0]")
                .unwrap()
                .value_info()
                .is_none()
        );
    }
}

#[test]
fn invalid_sdes_retains_offsets_without_copying_peer_text_into_errors() {
    use wire_codec::{BitHit, BitPos};
    use yams_diagnostics::Diagnostic;

    let input = b"\x08PRIVATE\xff".as_slice();
    let report = SDESBody::inspect_bytes(input.into());
    let value = report.tree.find_by_path("value").unwrap();
    assert_eq!(value.span.start, BitPos::new(1, 0));
    assert_eq!(value.span.end, BitPos::new(9, 0));
    assert_eq!(
        report.tree.node_at_bit(BitPos::new(8, 0)),
        BitHit::Node(value.id)
    );
    for error in [
        SDESBody::decode_exact(input).unwrap_err(),
        report.parsed.unwrap_err(),
    ] {
        assert!(matches!(error, RtpError::InvalidUtf8(e) if e.valid_up_to() == 7));
        assert_eq!(error.diagnostic().unwrap().code(), "rtcp.invalid_utf8");
        assert!(!format!("{error:?} {error}").contains("PRIVATE"));
    }
    let error = SDESBody::try_from("PRIVATE".repeat(40)).unwrap_err();
    assert!(matches!(error, RtpError::SDESValueTooLarge(280)));
    assert!(!format!("{error:?} {error}").contains("PRIVATE"));
}

#[test]
fn private_sdes_separates_binary_prefix_length_from_utf8() {
    let prefix = "p".repeat(128);
    let packet = RtcpSourceDescriptionPacketBuilder::new()
        .private_with_prefix(1, prefix.clone(), "value".into())
        .unwrap()
        .build()
        .unwrap();
    let item = &packet.chunks[0].items[0];
    let raw = item.encode_to_bytes().unwrap();
    assert_eq!(&raw[..3], &[8, 134, 128]);
    let decoded = SDESItem::decode_exact(raw).unwrap();
    assert_eq!(decoded.item_body.prefix, Some(prefix));
    assert_eq!(decoded.item_body.value, "value");
    assert!(SDESItem::decode_exact(&[8u8, 1, 1][..]).is_err());
}
