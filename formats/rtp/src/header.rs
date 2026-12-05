use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};
use std::{
    io::{self, Cursor},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::bytes::{Buf, Bytes};
use utils::{
    system::time::get_timestamp_ms,
    traits::{
        dynamic_sized_packet::DynamicSizedPacket,
        reader::{ReadFrom, TryReadFrom},
        writer::WriteTo,
    },
};

use crate::errors::{RtpError, RtpResult};

// @see: RFC 3550 5.1 RTP Fixed Header Fields
/// this is not likely to useful
///
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |V=2|P|X|  CC   |M|      PT     |        sequence number        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                            timestamp                          |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |            synchronization source (SSRC) identifier           |
/// +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// |             contributing source (CSRC) identifiers            |
/// |                               ....                            |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
#[derive(Debug, Clone)]
pub struct RtpHeader {
    pub version: u8,
    pub padding: bool,
    pub extension: bool,
    pub csrc_count: u8,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub csrc_list: Vec<u32>,
    pub header_extension: Option<RtpHeaderExtension>,
}

impl Default for RtpHeader {
    fn default() -> Self {
        Self {
            version: 2,
            padding: false,
            extension: false,
            csrc_count: 0,
            marker: false,
            payload_type: 0,
            sequence_number: 0,
            timestamp: 0,
            ssrc: 0,
            csrc_list: Vec::new(),
            header_extension: None,
        }
    }
}

pub const ONE_BYTE_EXTENSION_PROFILE: u16 = 0xBEDE;
pub const TWO_BYTE_EXTENSION_PROFILE: u16 = 0x1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpHeaderExtensionEntry {
    pub id: u8,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpHeaderExtension {
    pub profile_defined: u16,
    /// Length in 32-bit words (RFC 3550 Section 5.3.1).
    pub length: u16,
    pub bytes: Bytes,
}

impl RtpHeaderExtension {
    /// Encode entries into an RFC 8285 One-Byte header extension (`0xBEDE`).
    pub fn from_one_byte_entries(entries: &[RtpHeaderExtensionEntry]) -> RtpResult<Self> {
        let mut buf = Vec::new();
        for entry in entries {
            if entry.id == 0 || entry.id > 14 {
                return Err(RtpError::InvalidHeaderExtension(format!(
                    "one-byte extension id must be in 1..=14, got {}",
                    entry.id
                )));
            }
            if entry.payload.is_empty() || entry.payload.len() > 16 {
                return Err(RtpError::InvalidHeaderExtension(format!(
                    "one-byte extension payload len must be in 1..=16, got {}",
                    entry.payload.len()
                )));
            }
            let len_minus_one = (entry.payload.len() - 1) as u8;
            buf.push((entry.id << 4) | (len_minus_one & 0x0F));
            buf.extend_from_slice(&entry.payload);
        }
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        let words =
            u16::try_from(buf.len() / 4).map_err(|_| RtpError::PayloadTooLarge(buf.len()))?;
        Ok(Self {
            profile_defined: ONE_BYTE_EXTENSION_PROFILE,
            length: words,
            bytes: Bytes::from(buf),
        })
    }

    /// Encode entries into an RFC 8285 Two-Byte header extension (`0x1000`).
    pub fn from_two_byte_entries(entries: &[RtpHeaderExtensionEntry]) -> RtpResult<Self> {
        let mut buf = Vec::new();
        for entry in entries {
            if entry.id == 0 {
                return Err(RtpError::InvalidHeaderExtension(
                    "two-byte extension id must be in 1..=255, got 0".to_string(),
                ));
            }
            if entry.payload.len() > 255 {
                return Err(RtpError::InvalidHeaderExtension(format!(
                    "two-byte extension payload len must be <= 255, got {}",
                    entry.payload.len()
                )));
            }
            buf.push(entry.id);
            buf.push(entry.payload.len() as u8);
            buf.extend_from_slice(&entry.payload);
        }
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        let words =
            u16::try_from(buf.len() / 4).map_err(|_| RtpError::PayloadTooLarge(buf.len()))?;
        Ok(Self {
            profile_defined: TWO_BYTE_EXTENSION_PROFILE,
            length: words,
            bytes: Bytes::from(buf),
        })
    }

    /// Encode entries using RFC 8285 One-Byte (`0xBEDE`) when all entries fit (id 1..=14,
    /// payload 1..=16 bytes), falling back to Two-Byte (`0x1000`) otherwise.
    pub fn from_entries(entries: &[RtpHeaderExtensionEntry]) -> RtpResult<Self> {
        let fits_one_byte = entries
            .iter()
            .all(|e| (1..=14).contains(&e.id) && (1..=16).contains(&e.payload.len()));
        if fits_one_byte {
            Self::from_one_byte_entries(entries)
        } else {
            Self::from_two_byte_entries(entries)
        }
    }

    /// Parse RFC 8285 One-Byte (`0xBEDE`) or Two-Byte (`0x1000`) extension entries.
    pub fn parse_entries(&self) -> RtpResult<Vec<RtpHeaderExtensionEntry>> {
        let mut entries = Vec::new();
        let data = self.bytes.as_ref();
        let mut offset = 0;

        if self.profile_defined == ONE_BYTE_EXTENSION_PROFILE {
            while offset < data.len() {
                let first = data[offset];
                if first == 0 {
                    offset += 1;
                    continue;
                }
                let id = first >> 4;
                if id == 15 {
                    break;
                }
                let len = ((first & 0x0F) as usize) + 1;
                offset += 1;
                if offset + len > data.len() {
                    return Err(RtpError::InvalidHeaderExtension(
                        "truncated one-byte rtp header extension".to_string(),
                    ));
                }
                entries.push(RtpHeaderExtensionEntry {
                    id,
                    payload: self.bytes.slice(offset..offset + len),
                });
                offset += len;
            }
        } else if (self.profile_defined & 0xFFF0) == TWO_BYTE_EXTENSION_PROFILE {
            while offset < data.len() {
                let id = data[offset];
                if id == 0 {
                    offset += 1;
                    continue;
                }
                if offset + 1 >= data.len() {
                    return Err(RtpError::InvalidHeaderExtension(
                        "truncated two-byte rtp header extension length".to_string(),
                    ));
                }
                let len = data[offset + 1] as usize;
                offset += 2;
                if offset + len > data.len() {
                    return Err(RtpError::InvalidHeaderExtension(
                        "truncated two-byte rtp header extension payload".to_string(),
                    ));
                }
                entries.push(RtpHeaderExtensionEntry {
                    id,
                    payload: self.bytes.slice(offset..offset + len),
                });
                offset += len;
            }
        }

        Ok(entries)
    }
}

/// Encode `abs-send-time` 24-bit 6.18 fixed-point NTP timestamp
/// (`http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time`).
pub fn encode_abs_send_time(now: SystemTime) -> [u8; 3] {
    const NTP_UNIX_EPOCH_OFFSET_SECS: u64 = 2_208_988_800;
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let ntp_secs = dur.as_secs().wrapping_add(NTP_UNIX_EPOCH_OFFSET_SECS);
    let frac_18 = ((dur.subsec_nanos() as u64) << 18) / 1_000_000_000;
    let val24 = (((ntp_secs & 0x3F) << 18) | (frac_18 & 0x3_FFFF)) as u32;
    [
        ((val24 >> 16) & 0xFF) as u8,
        ((val24 >> 8) & 0xFF) as u8,
        (val24 & 0xFF) as u8,
    ]
}

/// Decode a 3-byte `abs-send-time` RTP header extension payload into its 24-bit 6.18 value.
pub fn decode_abs_send_time(payload: &[u8]) -> Option<u32> {
    if payload.len() != 3 {
        return None;
    }
    Some(((payload[0] as u32) << 16) | ((payload[1] as u32) << 8) | (payload[2] as u32))
}

/// Encode a 16-bit transport-wide sequence number
/// (`http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01`).
pub fn encode_transport_wide_cc(seq: u16) -> [u8; 2] {
    seq.to_be_bytes()
}

/// Decode a 2-byte `transport-wide-cc-01` RTP header extension payload.
pub fn decode_transport_wide_cc(payload: &[u8]) -> Option<u16> {
    if payload.len() != 2 {
        return None;
    }
    Some(u16::from_be_bytes([payload[0], payload[1]]))
}

impl RtpHeader {
    /// Look up the payload of an RFC 8285 header extension entry by local `id`.
    pub fn get_extension_payload(&self, id: u8) -> Option<Bytes> {
        let ext = self.header_extension.as_ref()?;
        let entries = ext.parse_entries().ok()?;
        entries.into_iter().find(|e| e.id == id).map(|e| e.payload)
    }

    /// Attach an RFC 8285 header extension and set the `X` header bit.
    pub fn set_extension(&mut self, ext: RtpHeaderExtension) {
        self.extension = true;
        self.header_extension = Some(ext);
    }
}

impl DynamicSizedPacket for RtpHeaderExtension {
    fn get_packet_bytes_count(&self) -> usize {
        2 // profile defined
          + 2 // length
          + self.bytes.len() // payload
    }
}

impl DynamicSizedPacket for RtpHeader {
    fn get_packet_bytes_count(&self) -> usize {
        4 // first line header
          + 4 // timestamp
          + 4 // ssrc
          + self.csrc_list.len() * 4 // csrc
          + if let Some(ex) = &self.header_extension {
            ex.get_packet_bytes_count()
          } else {
            0
          }
    }
}

impl<R: io::Read> ReadFrom<R> for RtpHeader {
    type Error = RtpError;
    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let first_byte = reader.read_u8()?;
        let version = (first_byte >> 6) & 0b11;
        let padding = ((first_byte >> 5) & 0b1) == 0b1;
        let extension = ((first_byte >> 4) & 0b1) == 0b1;
        let csrc_count = first_byte & 0b1111;

        let second_byte = reader.read_u8()?;
        let marker = ((second_byte >> 7) & 0b1) == 0b1;
        let payload_type = second_byte & 0b0111_1111;

        let sequence_number = reader.read_u16::<BigEndian>()?;
        let timestamp = reader.read_u32::<BigEndian>()?;
        let ssrc = reader.read_u32::<BigEndian>()?;

        let mut csrc_list = Vec::with_capacity(csrc_count as usize);
        for _ in 0..csrc_count {
            csrc_list.push(reader.read_u32::<BigEndian>()?);
        }

        Ok(Self {
            version,
            padding,
            extension,
            csrc_count,
            marker,
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            csrc_list,
            header_extension: if !extension {
                None
            } else {
                Some(RtpHeaderExtension::read_from(reader)?)
            },
        })
    }
}

impl<R: AsRef<[u8]>> TryReadFrom<R> for RtpHeader {
    type Error = RtpError;
    fn try_read_from(reader: &mut Cursor<R>) -> Result<Option<Self>, Self::Error> {
        if reader.remaining() < 12 {
            return Ok(None);
        }
        let first_byte = reader.read_u8()?;
        let version = (first_byte >> 6) & 0b11;
        let padding = ((first_byte >> 5) & 0b1) == 0b1;
        let extension = ((first_byte >> 4) & 0b1) == 0b1;
        let csrc_count = first_byte & 0b1111;

        let second_byte = reader.read_u8()?;
        let marker = ((second_byte >> 7) & 0b1) == 0b1;
        let payload_type = second_byte & 0b0111_1111;

        let sequence_number = reader.read_u16::<BigEndian>()?;
        let timestamp = reader.read_u32::<BigEndian>()?;
        let ssrc = reader.read_u32::<BigEndian>()?;

        if reader.remaining() < (csrc_count * 4) as usize {
            return Ok(None);
        }

        let mut csrc_list = Vec::with_capacity(csrc_count as usize);
        for _ in 0..csrc_count {
            csrc_list.push(reader.read_u32::<BigEndian>()?);
        }

        Ok(Some(Self {
            version,
            padding,
            extension,
            csrc_count,
            marker,
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            csrc_list,
            header_extension: if !extension {
                None
            } else {
                Some(RtpHeaderExtension::read_from(reader)?)
            },
        }))
    }
}

impl<R: io::Read> ReadFrom<R> for RtpHeaderExtension {
    type Error = RtpError;
    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let profile_defined = reader.read_u16::<BigEndian>()?;
        let length = reader.read_u16::<BigEndian>()?;
        let mut bytes = vec![0; (length as usize) * 4];
        reader.read_exact(&mut bytes)?;

        Ok(Self {
            profile_defined,
            length,
            bytes: Bytes::from(bytes),
        })
    }
}

impl<W: io::Write> WriteTo<W> for RtpHeader {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        let first_byte = ((self.version & 0b11) << 6)
            | ((self.padding as u8) << 5)
            | ((self.extension as u8) << 4)
            | (self.csrc_count & 0b1111);
        writer.write_u8(first_byte)?;
        writer.write_u8(((self.marker as u8) << 7) | (self.payload_type & 0b0111_1111))?;
        writer.write_u16::<BigEndian>(self.sequence_number)?;
        writer.write_u32::<BigEndian>(self.timestamp)?;
        writer.write_u32::<BigEndian>(self.ssrc)?;
        for csrc in &self.csrc_list {
            writer.write_u32::<BigEndian>(*csrc)?;
        }

        if let Some(header_extension) = &self.header_extension {
            header_extension.write_to(writer)?;
        }

        Ok(())
    }
}

impl<W: io::Write> WriteTo<W> for RtpHeaderExtension {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_u16::<BigEndian>(self.profile_defined)?;
        writer.write_u16::<BigEndian>(self.length)?;
        writer.write_all(&self.bytes)?;
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct RtpHeaderBuilder {
    pub header: RtpHeader,
}

impl RtpHeaderBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn version(&mut self, version: u8) -> &mut Self {
        self.header.version = version;
        self
    }

    pub fn csrc(&mut self, csrc: u32) -> RtpResult<&mut Self> {
        if self.header.csrc_list.len() > 30 {
            return Err(RtpError::TooManyCSRC);
        }
        self.header.csrc_list.push(csrc);
        self.header.csrc_count = self.header.csrc_list.len() as u8;
        Ok(self)
    }

    pub fn marker(&mut self, marker: bool) -> &mut Self {
        self.header.marker = marker;
        self
    }

    pub fn payload_type(&mut self, payload_type: u8) -> &mut Self {
        self.header.payload_type = payload_type;
        self
    }

    pub fn sequence_number(&mut self, number: u16) -> &mut Self {
        self.header.sequence_number = number;
        self
    }

    pub fn timestamp(&mut self, timestamp: u32) -> &mut Self {
        self.header.timestamp = timestamp;
        self
    }

    pub fn timestamp_now(&mut self) -> &mut Self {
        self.timestamp(get_timestamp_ms().unwrap_or(0) as u32)
    }

    pub fn ssrc(&mut self, ssrc: u32) -> &mut Self {
        self.header.ssrc = ssrc;
        self
    }

    pub fn extension(&mut self, extension: RtpHeaderExtension) -> &mut Self {
        self.header.extension = true;
        self.header.header_extension = Some(extension);
        self
    }

    pub fn build(&self) -> RtpHeader {
        self.header.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtp_header_and_one_byte_extension_roundtrip() {
        let entries = vec![
            RtpHeaderExtensionEntry {
                id: 1,
                payload: Bytes::from_static(b"0"),
            },
            RtpHeaderExtensionEntry {
                id: 3,
                payload: Bytes::from_static(&[0x12, 0x34]),
            },
        ];
        let ext = RtpHeaderExtension::from_one_byte_entries(&entries).unwrap();
        assert_eq!(ext.profile_defined, ONE_BYTE_EXTENSION_PROFILE);
        assert_eq!(ext.bytes.len(), (ext.length as usize) * 4);

        let header = RtpHeaderBuilder::new()
            .payload_type(96)
            .marker(true)
            .sequence_number(1024)
            .timestamp(90_000)
            .ssrc(0xDEAD_BEEF)
            .extension(ext)
            .build();

        let mut buf = Vec::new();
        header.write_to(&mut buf).unwrap();
        assert_eq!(buf.len(), header.get_packet_bytes_count());

        let parsed = RtpHeader::read_from(&mut Cursor::new(&buf)).unwrap();
        assert_eq!(parsed.payload_type, 96);
        assert!(parsed.marker);
        assert!(parsed.extension);
        assert_eq!(parsed.sequence_number, 1024);
        assert_eq!(parsed.timestamp, 90_000);
        assert_eq!(parsed.ssrc, 0xDEAD_BEEF);

        let parsed_entries = parsed.header_extension.unwrap().parse_entries().unwrap();
        assert_eq!(parsed_entries, entries);
    }

    #[test]
    fn test_two_byte_extension_and_webrtc_payload_helpers() {
        let now = SystemTime::now();
        let ast = encode_abs_send_time(now);
        assert!(decode_abs_send_time(&ast).is_some());
        assert_eq!(decode_abs_send_time(&[0x01, 0x02]), None);

        let twcc = encode_transport_wide_cc(0xABCD);
        assert_eq!(decode_transport_wide_cc(&twcc), Some(0xABCD));
        assert_eq!(decode_transport_wide_cc(&[0xAB]), None);

        // Two-byte extension required when id > 14
        let entries = vec![
            RtpHeaderExtensionEntry {
                id: 1,
                payload: Bytes::from_static(b"video"),
            },
            RtpHeaderExtensionEntry {
                id: 20,
                payload: Bytes::copy_from_slice(&ast),
            },
            RtpHeaderExtensionEntry {
                id: 25,
                payload: Bytes::copy_from_slice(&twcc),
            },
        ];
        let ext = RtpHeaderExtension::from_entries(&entries).unwrap();
        assert_eq!(ext.profile_defined, TWO_BYTE_EXTENSION_PROFILE);

        let mut header = RtpHeaderBuilder::new()
            .payload_type(102)
            .sequence_number(7)
            .ssrc(0x1122_3344)
            .build();
        header.set_extension(ext);

        let mut wire = Vec::new();
        header.write_to(&mut wire).unwrap();
        let decoded = RtpHeader::read_from(&mut Cursor::new(&wire)).unwrap();
        assert_eq!(
            decoded.get_extension_payload(1).as_deref(),
            Some(b"video".as_slice())
        );
        assert_eq!(
            decoded.get_extension_payload(20).as_deref(),
            Some(ast.as_slice())
        );
        assert_eq!(
            decoded
                .get_extension_payload(25)
                .and_then(|p| decode_transport_wide_cc(&p)),
            Some(0xABCD)
        );
    }
}
