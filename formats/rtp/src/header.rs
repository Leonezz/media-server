use std::{
    borrow::Cow,
    ops::Range,
    time::{SystemTime, UNIX_EPOCH},
};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, InspectValues, RefRole,
    StructSchema, ValueInfo, ValueKey, ValueStatus, ValueTable, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::errors::{RtpError, RtpResult};

/// RFC 3550 §5.1 assigns seven bits to the payload type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PayloadType(u8);

impl TryFrom<u8> for PayloadType {
    type Error = RtpError;

    fn try_from(value: u8) -> RtpResult<Self> {
        match value {
            0..=127 => Ok(Self(value)),
            _ => Err(RtpError::InvalidPayloadType(value)),
        }
    }
}

impl From<PayloadType> for u8 {
    fn from(value: PayloadType) -> Self {
        value.0
    }
}

#[derive(Debug, Default, Clone)]
struct CsrcList(Vec<u32>);

impl CsrcList {
    fn push(&mut self, id: u32) -> RtpResult<()> {
        if self.0.len() == 15 {
            return Err(RtpError::TooManyCSRC);
        }
        self.0.push(id);
        Ok(())
    }

    fn count(&self) -> u8 {
        u8::try_from(self.0.len()).expect("a CSRC list has at most 15 entries")
    }
}

/// RTP fixed header and optional contributors and extension.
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
#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtp_header", spec = media_standards::RFC3550, syntax = "5.1")]
#[wire_scope(
    flags,
    doc = "First two fixed-header octets packing V, P, X, CC, M, and 7-bit payload type."
)]
#[wire_transient(
    version,
    domain = Fixed,
    doc = "RTP protocol version.",
    constraint = "5.1",
    note = "This specification defines version 2."
)]
#[wire_transient(padding, domain = Flag, doc = "Indicates that padding octets follow the payload.")]
#[wire_transient(
    extension,
    domain = Flag,
    doc = "Indicates a header extension following the CSRC list."
)]
#[wire_transient(
    csrc_count,
    domain = Numeric,
    doc = "Number of contributing sources listed in this header."
)]
pub struct RtpHeader {
    /// Profile-specific marker. Its interpretation depends on the payload format.
    #[wire(domain = Contextual)]
    pub marker: bool,
    /// Seven-bit code. The static RTP/AVP assignments may be superseded by session bindings.
    #[wire(domain = Negotiated, values = iana_formats::rtp_parameters::StaticRtpPayloadTypeInfo,
        reference(spec = media_standards::RFC3551, role = semantics, clause = "6"))]
    payload_type: PayloadType,
    /// Per-source packet sequence number, incremented modulo 65536.
    #[wire(domain = Numeric)]
    pub sequence_number: u16,
    /// Sampling instant of the first payload octet in the payload format's clock.
    #[wire(unit = "clock ticks", domain = Numeric)]
    pub timestamp: u32,
    /// Synchronization source identifier within this RTP session.
    #[wire(domain = Identifier, hex)]
    pub ssrc: u32,
    /// Identifiers of the sources contributing to a mixed packet.
    #[wire(domain = Identifier, rename = "csrc", hex)]
    csrc_list: CsrcList,
    /// Optional profile-defined header extension following the CSRC list when the X bit is set.
    #[wire(domain = Structure, syntax = "5.3.1")]
    header_extension: Option<RtpHeaderExtension>,
    /// Local provenance accompanying the header through payload reassembly.
    /// Neither transmitted nor reconstructed from sequence numbers.
    #[wire(skip)]
    pub origins: crate::packet::sequencer::PacketOrigins,
}

pub const ONE_BYTE_EXTENSION_PROFILE: u16 = 0xBEDE;
pub const TWO_BYTE_EXTENSION_PROFILE: u16 = 0x1000;
// RFC 8285 §4.3 leaves the low four bits available to the application.
const TWO_BYTE_EXTENSION_PROFILES: std::ops::RangeInclusive<u16> =
    TWO_BYTE_EXTENSION_PROFILE..=TWO_BYTE_EXTENSION_PROFILE | 0x000f;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC8285, syntax = "4")]
#[wire_scope(
    header,
    doc = "One-byte extension element header packing the 4-bit local ID and 4-bit length-minus-one."
)]
#[wire_transient(
    len_minus_1,
    domain = Numeric,
    syntax = "4.2",
    doc = "One-byte form. Element data length minus one."
)]
#[wire_transient(
    length,
    unit = "bytes",
    domain = Numeric,
    syntax = "4.3",
    doc = "Two-byte form. Element data length."
)]
pub struct RtpHeaderExtensionEntry {
    /// Local identifier bound to an extension URI by signaling.
    #[wire(domain = Negotiated)]
    pub id: u8,
    /// Extension element data bytes (1..=16 bytes in one-byte form, 0..=255 bytes in two-byte form).
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtp_header_extension", spec = media_standards::RFC3550, syntax = "5.3.1",
    reference(spec = media_standards::RFC8285, clause = "4", role = semantics))]
#[wire_transient(
    length,
    unit = "words",
    domain = Numeric,
    doc = "Number of 32-bit words following the extension header."
)]
#[wire_scope(
    extension_data,
    doc = "32-bit-aligned extension body of length * 4 bytes parsed into entries for one-byte or two-byte profiles."
)]
#[wire_scope(
    entry,
    doc = "Indexed one-byte or two-byte header extension element within extension_data."
)]
#[wire_transient(
    padding_zero,
    domain = Reserved,
    doc = "Single zero padding octet skipped between or after header extension elements."
)]
#[wire_transient(
    terminator_0xf0,
    domain = Reserved,
    hex,
    doc = "Reserved ID 15 ends one-byte extension parsing regardless of the low four bits."
)]
#[wire_transient(
    trailing_padding,
    domain = Reserved,
    doc = "Remaining alignment padding bytes after the one-byte form ID=15 terminator."
)]
#[wire_transient(
    opaque_bytes,
    domain = Opaque,
    doc = "Unparsed extension bytes for unknown profile identifiers or a truncated element tail."
)]
pub struct RtpHeaderExtension {
    /// Profile identifier selecting the extension format.
    #[wire(hex, values = RtpExtProfile)]
    profile_defined: u16,
    /// Word-aligned extension body split into entries or an opaque tail according to profile_defined.
    #[wire(domain = Structure)]
    bytes: Bytes,
}

impl RtpHeaderExtension {
    /// The profile-specific bytes must include their word alignment (RFC 3550 §5.3.1).
    pub fn try_new(profile_defined: u16, bytes: Bytes) -> RtpResult<Self> {
        if !bytes.len().is_multiple_of(4) || bytes.len() / 4 > usize::from(u16::MAX) {
            return Err(RtpError::InvalidHeaderExtension(
                "expected a whole number of 32-bit words fitting in 16 bits".into(),
            ));
        }
        Ok(Self {
            profile_defined,
            bytes,
        })
    }

    pub fn profile_defined(&self) -> u16 {
        self.profile_defined
    }
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
    pub fn length_words(&self) -> u16 {
        u16::try_from(self.bytes.len() / 4).expect("validated RTP extension length")
    }

    fn check_entry_size(len: usize, header_len: usize, payload_len: usize) -> RtpResult<()> {
        if len
            .checked_add(header_len)
            .and_then(|n| n.checked_add(payload_len))
            .is_none_or(|n| n > usize::from(u16::MAX) * 4)
        {
            return Err(RtpError::InvalidHeaderExtension(
                "extension too long".into(),
            ));
        }
        Ok(())
    }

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
            Self::check_entry_size(buf.len(), 1, entry.payload.len())?;
            let len_minus_one =
                u8::try_from(entry.payload.len() - 1).expect("validated one-byte payload");
            buf.push((entry.id << 4) | len_minus_one);
            buf.extend_from_slice(&entry.payload);
        }
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        Self::try_new(ONE_BYTE_EXTENSION_PROFILE, Bytes::from(buf))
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
            Self::check_entry_size(buf.len(), 2, entry.payload.len())?;
            buf.push(entry.id);
            buf.push(u8::try_from(entry.payload.len()).expect("validated two-byte payload"));
            buf.extend_from_slice(&entry.payload);
        }
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        Self::try_new(TWO_BYTE_EXTENSION_PROFILE, Bytes::from(buf))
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
        self.visit_entry_payloads(|id, range| {
            entries.push(RtpHeaderExtensionEntry {
                id,
                payload: self.bytes.slice(range),
            });
        })?;
        Ok(entries)
    }

    /// Zero the values of all matching RFC 8285 entries in their original byte
    /// ranges. Preserve profile bits, padding, element headers and opaque data.
    /// The returned extension shares the input bytes if no value changes.
    pub fn zeroed_values(&self, ids: &[u8]) -> RtpResult<Self> {
        let mut changed = None;
        self.visit_entry_payloads(|id, range| {
            if ids.contains(&id) && self.bytes[range.clone()].iter().any(|&byte| byte != 0) {
                changed.get_or_insert_with(|| self.bytes.to_vec())[range].fill(0);
            }
        })?;
        Ok(match changed {
            Some(bytes) => Self {
                profile_defined: self.profile_defined,
                bytes: Bytes::from(bytes),
            },
            None => self.clone(),
        })
    }

    fn visit_entry_payloads(&self, mut visit: impl FnMut(u8, Range<usize>)) -> RtpResult<()> {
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
                visit(id, offset..offset + len);
                offset += len;
            }
        } else if TWO_BYTE_EXTENSION_PROFILES.contains(&self.profile_defined) {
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
                visit(id, offset..offset + len);
                offset += len;
            }
        }

        Ok(())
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
    pub fn payload_type(&self) -> u8 {
        self.payload_type.into()
    }
    pub fn set_payload_type(&mut self, payload_type: PayloadType) {
        self.payload_type = payload_type;
    }
    pub fn csrcs(&self) -> &[u32] {
        &self.csrc_list.0
    }
    pub fn extension(&self) -> Option<&RtpHeaderExtension> {
        self.header_extension.as_ref()
    }
    pub fn clear_extension(&mut self) {
        self.header_extension = None;
    }

    /// Look up the payload of an RFC 8285 header extension entry by local `id`.
    pub fn get_extension_payload(&self, id: u8) -> Option<Bytes> {
        let ext = self.header_extension.as_ref()?;
        let entries = ext.parse_entries().ok()?;
        entries.into_iter().find(|e| e.id == id).map(|e| e.payload)
    }

    /// Attach an RFC 8285 header extension and set the `X` header bit.
    pub fn set_extension(&mut self, ext: RtpHeaderExtension) {
        self.header_extension = Some(ext);
    }

    pub const MIN_LEN: usize = 12;

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::MIN_LEN
            + self.csrcs().len() * 4
            + self
                .header_extension
                .as_ref()
                .map_or(0, |ex| ex.encoded_len())
    }

    /// Non-destructively inspect `buf` and return the complete `RtpHeader` byte length
    /// (including CSRC list and optional RFC 3550 / RFC 8285 header extension), or `None`
    /// if `buf` does not yet contain the full RTP header.
    pub fn peek_header_len(buf: &[u8]) -> Option<usize> {
        if buf.len() < Self::MIN_LEN {
            return None;
        }
        let cc = (buf[0] & 0x0F) as usize;
        let has_ext = (buf[0] & 0x10) != 0;
        let base_len = Self::MIN_LEN + cc * 4;
        if !has_ext {
            return (buf.len() >= base_len).then_some(base_len);
        }
        if buf.len() < base_len + 4 {
            return None;
        }
        let ext_words = u16::from_be_bytes([buf[base_len + 2], buf[base_len + 3]]) as usize;
        let total = base_len + 4 + ext_words * 4;
        (buf.len() >= total).then_some(total)
    }
}

impl RtpHeaderExtension {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        4 + self.bytes.len()
    }
}

#[derive(Clone, Copy)]
struct RtpExtProfile(u16);

impl InspectValues for RtpExtProfile {
    const TABLE: &'static ValueTable = {
        static ENTRIES: [ValueInfo; 2] = [
            ValueInfo {
                key: ValueKey::Range(
                    *TWO_BYTE_EXTENSION_PROFILES.start() as u64,
                    *TWO_BYTE_EXTENSION_PROFILES.end() as u64,
                ),
                label: "RFC 8285 Two-Byte (0x100x)",
                summary: Some("Two-byte extension headers with four application-defined bits."),
                status: ValueStatus::Assigned,
                refs: &[media_standards::RFC8285.reference(RefRole::ValueTable, Some("4.3"))],
            },
            ValueInfo {
                key: ValueKey::Exact(ONE_BYTE_EXTENSION_PROFILE as u64),
                label: "RFC 8285 One-Byte (0xBEDE)",
                summary: Some("One-byte extension headers with a four-bit local identifier."),
                status: ValueStatus::Assigned,
                refs: &[media_standards::RFC8285.reference(RefRole::ValueTable, Some("4.2"))],
            },
        ];
        static TABLE: ValueTable = ValueTable::new("rtp.header_extension.profile", &[], &ENTRIES);
        &TABLE
    };
}

impl InspectLabel for RtpExtProfile {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.0))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|info| Cow::Borrowed(info.label))
    }
}

impl WireInspect for RtpHeaderExtension {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let ef = &RtpHeaderExtensionEntry::F;

        let profile_defined = c
            .try_map_u16_be(f.profile_defined, |v| Ok::<_, RtpError>(RtpExtProfile(v)))?
            .0;
        let length = c.u16_be(f.length)?;
        let byte_len = (length as usize) * 4;

        if !C::TRACING {
            let bytes = c.bytes(f.bytes, byte_len)?;
            return Ok(Self {
                profile_defined,
                bytes,
            });
        }

        let bytes = c.sub_bytes(f.extension_data, byte_len, |sub| {
            let raw_copy = {
                let mut tmp = vec![0u8; sub.remaining()];
                let n = sub.peek_up_to(&mut tmp);
                tmp.truncate(n);
                Bytes::from(tmp)
            };
            if profile_defined == ONE_BYTE_EXTENSION_PROFILE {
                let mut entry_idx = 0u32;
                while sub.has_remaining() {
                    let mut peek = [0u8; 1];
                    sub.peek_up_to(&mut peek);
                    if peek[0] == 0 {
                        sub.u8(f.padding_zero)?;
                        continue;
                    }
                    if (peek[0] >> 4) == 15 {
                        sub.u8(f.terminator_0xf0)?;
                        if sub.has_remaining() {
                            let _ = sub.remaining_bytes(f.trailing_padding);
                        }
                        break;
                    }
                    let ext_len = usize::from(peek[0] & 0x0F) + 1;
                    if 1 + ext_len > sub.remaining() {
                        let _ = sub.remaining_bytes(f.opaque_bytes);
                        break;
                    }
                    sub.scope_indexed(f.entry, entry_idx, |es| {
                        let (_, len_minus_one) =
                            es.msb_fields::<1, _, _, RtpError, _>(ef.header, |b| {
                                let id = b.u8_bits(ef.id, 4)?;
                                let l = b.u8_bits(ef.len_minus_1, 4)?;
                                Ok((id, l))
                            })?;
                        let _ = es.bytes(ef.payload, usize::from(len_minus_one) + 1)?;
                        Ok::<_, RtpError>(())
                    })?;
                    entry_idx += 1;
                }
            } else if TWO_BYTE_EXTENSION_PROFILES.contains(&profile_defined) {
                let mut entry_idx = 0u32;
                while sub.has_remaining() {
                    let mut peek = [0u8; 2];
                    let n = sub.peek_up_to(&mut peek);
                    if peek[0] == 0 {
                        sub.u8(f.padding_zero)?;
                        continue;
                    }
                    if n < 2 || 2 + usize::from(peek[1]) > sub.remaining() {
                        let _ = sub.remaining_bytes(f.opaque_bytes);
                        break;
                    }
                    sub.scope_indexed(f.entry, entry_idx, |es| {
                        let _id = es.u8(ef.id)?;
                        let len = usize::from(es.u8(ef.length)?);
                        let _ = es.bytes(ef.payload, len)?;
                        Ok::<_, RtpError>(())
                    })?;
                    entry_idx += 1;
                }
            } else if sub.has_remaining() {
                let _ = sub.remaining_bytes(f.opaque_bytes);
            }
            Ok::<_, RtpError>(raw_copy)
        })?;

        Ok(Self {
            profile_defined,
            bytes,
        })
    }
}

impl WireDecode for RtpHeaderExtension {
    type Error = RtpError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtpHeaderExtension {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u16_be(self.profile_defined);
        writer.write_u16_be(self.length_words());
        writer.write_slice(&self.bytes);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl WireInspect for RtpHeader {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_parts(c).map(|(header, _)| header)
    }
}

impl RtpHeader {
    pub(crate) fn decode_parts<C: ByteCursor>(c: &mut C) -> RtpResult<(Self, bool)> {
        let f = &Self::F;
        let (version, padding, extension, csrc_count, marker, payload_type) = c
            .msb_fields::<2, _, _, RtpError, _>(f.flags, |b| {
                Ok((
                    b.u8_bits(f.version, 2)?,
                    b.bit(f.padding)?,
                    b.bit(f.extension)?,
                    b.u8_bits(f.csrc_count, 4)?,
                    b.bit(f.marker)?,
                    b.u8_bits(f.payload_type, 7)?,
                ))
            })?;

        if version != 2 {
            return Err(RtpError::InvalidVersion(version));
        }
        let sequence_number = c.u16_be(f.sequence_number)?;
        let timestamp = c.u32_be(f.timestamp)?;
        let ssrc = c.u32_be(f.ssrc)?;

        let mut csrc_list = Vec::with_capacity(csrc_count as usize);
        for idx in 0..csrc_count {
            csrc_list.push(c.u32_be_indexed(f.csrc_list, u32::from(idx))?);
        }

        let header_extension = if extension {
            Some(c.scope(f.header_extension, RtpHeaderExtension::decode_wire)?)
        } else {
            None
        };

        Ok((
            Self {
                marker,
                payload_type: PayloadType(payload_type),
                sequence_number,
                timestamp,
                ssrc,
                csrc_list: CsrcList(csrc_list),
                header_extension,
                origins: Default::default(),
            },
            padding,
        ))
    }
}

impl WireDecode for RtpHeader {
    type Error = RtpError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtpHeader {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encode_parts(writer, false)
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl RtpHeader {
    pub(crate) fn encode_parts(&self, writer: &mut ByteWriter<'_>, padding: bool) -> RtpResult<()> {
        let first_byte = (2 << 6)
            | (u8::from(padding) << 5)
            | (u8::from(self.header_extension.is_some()) << 4)
            | self.csrc_list.count();
        writer.write_u8(first_byte);
        writer.write_u8((u8::from(self.marker) << 7) | self.payload_type());
        writer.write_u16_be(self.sequence_number);
        writer.write_u32_be(self.timestamp);
        writer.write_u32_be(self.ssrc);
        for &csrc in self.csrcs() {
            writer.write_u32_be(csrc);
        }
        if let Some(header_extension) = &self.header_extension {
            header_extension.encode(writer)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct RtpHeaderBuilder {
    header: RtpHeader,
}

impl RtpHeaderBuilder {
    pub fn new(payload_type: PayloadType) -> Self {
        Self {
            header: RtpHeader {
                payload_type,
                ..Default::default()
            },
        }
    }

    pub fn csrc(mut self, csrc: u32) -> RtpResult<Self> {
        self.header.csrc_list.push(csrc)?;
        Ok(self)
    }

    pub fn marker(mut self, marker: bool) -> Self {
        self.header.marker = marker;
        self
    }

    pub fn sequence_number(mut self, number: u16) -> Self {
        self.header.sequence_number = number;
        self
    }

    pub fn timestamp(mut self, timestamp: u32) -> Self {
        self.header.timestamp = timestamp;
        self
    }

    pub fn ssrc(mut self, ssrc: u32) -> Self {
        self.header.ssrc = ssrc;
        self
    }

    pub fn extension(mut self, extension: RtpHeaderExtension) -> Self {
        self.header.set_extension(extension);
        self
    }

    pub fn build(self) -> RtpHeader {
        self.header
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
        assert_eq!(ext.bytes.len(), (ext.length_words() as usize) * 4);

        let header = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .marker(true)
            .sequence_number(1024)
            .timestamp(90_000)
            .ssrc(0xDEAD_BEEF)
            .extension(ext)
            .build();

        let buf = header.encode_to_bytes().unwrap();
        assert_eq!(buf.len(), header.encoded_len());
        assert_eq!(RtpHeader::peek_header_len(&buf), Some(buf.len()));

        let parsed = RtpHeader::decode_exact(buf).unwrap();
        assert_eq!(parsed.payload_type(), 96);
        assert!(parsed.marker);
        assert!(parsed.extension().is_some());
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

        let mut header = RtpHeaderBuilder::new(102u8.try_into().unwrap())
            .sequence_number(7)
            .ssrc(0x1122_3344)
            .build();
        header.set_extension(ext);

        let wire = header.encode_to_bytes().unwrap();
        let decoded = RtpHeader::decode_exact(wire).unwrap();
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

    #[test]
    fn zeroed_values_preserves_one_byte_gaps_duplicates_and_terminator() {
        use wire_codec::{BitHit, BitPos};

        let raw = Bytes::from_static(&[
            0x10, b'v', 0, 0x31, 1, 2, 0, 0x30, 3, 0x50, 0, 0xf0, 0x31, 9, 8, 0,
        ]);
        let ext = RtpHeaderExtension::try_new(ONE_BYTE_EXTENSION_PROFILE, raw.clone()).unwrap();
        let zeroed = ext.zeroed_values(&[3, 5, 3]).unwrap();
        assert_eq!(ext.bytes(), &raw);
        assert_eq!(zeroed.profile_defined(), ONE_BYTE_EXTENSION_PROFILE);
        assert_eq!(
            zeroed.bytes().as_ref(),
            &[
                0x10, b'v', 0, 0x31, 0, 0, 0, 0x30, 0, 0x50, 0, 0xf0, 0x31, 9, 8, 0
            ],
        );
        let entries = zeroed.parse_entries().unwrap();
        assert_eq!(
            entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            [1, 3, 3, 5]
        );
        assert_eq!(entries[1].payload.as_ref(), &[0, 0]);
        assert_eq!(entries[2].payload.as_ref(), &[0]);
        for ids in [&[][..], &[5, 7], &[15]] {
            let unchanged = ext.zeroed_values(ids).unwrap();
            assert_eq!(unchanged.bytes().as_ptr(), raw.as_ptr());
        }
        let repeated = zeroed.zeroed_values(&[3]).unwrap();
        assert_eq!(repeated.bytes().as_ptr(), zeroed.bytes().as_ptr());

        let report = RtpHeaderExtension::inspect_bytes(zeroed.encode_to_bytes().unwrap());
        assert_eq!(report.parsed.unwrap(), zeroed);
        let value = report
            .tree
            .find_by_path("extension_data.entry[1].payload")
            .unwrap();
        assert_eq!(value.span.byte_range(), 8..10);
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(9, 0)),
            BitHit::Node(value.id)
        );
    }

    #[test]
    fn zeroed_values_preserves_two_byte_appbits_and_empty_entries() {
        let profile = TWO_BYTE_EXTENSION_PROFILE | 0x0b;
        let raw = Bytes::from_static(&[0, 1, 1, b'v', 20, 2, 0x12, 0x34, 0, 20, 0, 0, 7, 2, 8, 9]);
        let ext = RtpHeaderExtension::try_new(profile, raw.clone()).unwrap();
        let zeroed = ext.zeroed_values(&[20, 7]).unwrap();
        assert_eq!(ext.bytes(), &raw);
        assert_eq!(zeroed.profile_defined(), profile);
        assert_eq!(
            zeroed.bytes().as_ref(),
            &[0, 1, 1, b'v', 20, 2, 0, 0, 0, 20, 0, 0, 7, 2, 0, 0],
        );
        let entries = zeroed.parse_entries().unwrap();
        assert_eq!(
            entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            [1, 20, 20, 7]
        );
        assert!(entries[2].payload.is_empty());
    }

    #[test]
    fn zeroed_values_preserves_unknown_profiles_and_rejects_truncated_entries() {
        let opaque =
            RtpHeaderExtension::try_new(0x4242, Bytes::from_static(&[0x31, 1, 2, 0])).unwrap();
        let unchanged = opaque.zeroed_values(&[3]).unwrap();
        assert_eq!(unchanged, opaque);
        assert_eq!(unchanged.bytes().as_ptr(), opaque.bytes().as_ptr());

        for (profile, raw) in [
            (
                ONE_BYTE_EXTENSION_PROFILE,
                Bytes::from_static(&[0x30, 5, 0x31, 1]),
            ),
            (
                TWO_BYTE_EXTENSION_PROFILE,
                Bytes::from_static(&[3, 1, 5, 4]),
            ),
            (
                TWO_BYTE_EXTENSION_PROFILE,
                Bytes::from_static(&[3, 1, 5, 8, 4, 1, 2, 3]),
            ),
        ] {
            let ext = RtpHeaderExtension::try_new(profile, raw.clone()).unwrap();
            let expected = ext.parse_entries().unwrap_err();
            assert!(matches!(expected, RtpError::InvalidHeaderExtension(_)));
            for ids in [&[3][..], &[]] {
                let err = ext.zeroed_values(ids).unwrap_err();
                assert_eq!(err.to_string(), expected.to_string());
                assert_eq!(ext.bytes(), &raw);
            }
        }
    }

    #[test]
    fn extension_profile_table_keeps_app_bits_and_unknown_profiles() {
        use wire_codec::{BitSpan, SyntaxValue};

        for profile in (0x0fff_u16..=0x1010).chain([0xbedd, 0xbede, 0xbedf]) {
            let [hi, lo] = profile.to_be_bytes();
            let raw = [hi, lo, 0, 0];
            let report = RtpHeaderExtension::inspect_slice(&raw);
            let ext = RtpHeaderExtension::decode_exact(&raw[..]).unwrap();
            assert_eq!(report.parsed.unwrap(), ext);
            assert_eq!(ext.encode_to_bytes().unwrap().as_ref(), raw);
            assert!(!report.tree.is_partial());
            let field = report.tree.find_by_path("profile_defined").unwrap();
            assert_eq!(field.span, BitSpan::from_byte_range(0, 2));
            assert_eq!(field.value, SyntaxValue::UInt(u64::from(profile)));
            let expected = match profile {
                0xbede => Some("4.2"),
                0x1000..=0x100f => Some("4.3"),
                _ => None,
            };
            assert_eq!(
                field.value_info().and_then(|entry| entry.refs[0].clause),
                expected
            );
            assert_eq!(
                field.meaning.as_deref(),
                field.value_info().map(|entry| entry.label)
            );
        }
        let cut = RtpHeaderExtension::inspect_slice(&[0x10]);
        assert!(cut.parsed.is_err());
        assert!(
            cut.tree
                .find_by_path("profile_defined")
                .unwrap()
                .value_info()
                .is_none()
        );
    }

    #[test]
    fn extension_coverage_counts_only_nonempty_uninterpreted_ranges() {
        use wire_codec::{BitHit, BitSpan, FieldRole, ValueDomain};

        for (raw, path, role, range) in [
            (
                [0x42, 0x42, 0, 1, 0xaa, 0xbb, 0xcc, 0xdd],
                "extension_data.opaque_bytes",
                FieldRole::Transient,
                4..8,
            ),
            (
                [0xbe, 0xde, 0, 1, 0x10, 0xaa, 0, 0],
                "extension_data.entry[0].payload",
                FieldRole::Stored,
                5..6,
            ),
            (
                [0xbe, 0xde, 0, 1, 0x1f, 0xaa, 0, 0],
                "extension_data.opaque_bytes",
                FieldRole::Transient,
                4..8,
            ),
            (
                [0x10, 0, 0, 1, 1, 0, 0, 0],
                "extension_data.entry[0].payload",
                FieldRole::Stored,
                6..6,
            ),
        ] {
            let ext = RtpHeaderExtension::decode_exact(&raw[..]).unwrap();
            let report = RtpHeaderExtension::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), ext);
            assert_eq!(ext.encode_to_bytes().unwrap().as_ref(), raw);
            let tree = report.tree;
            let node = tree.find_by_path(path).unwrap();
            assert_eq!(node.role(), role);
            assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Opaque));
            assert_eq!(node.span, BitSpan::from_byte_range(range.start, range.end));
            let populated = !range.is_empty();
            assert_eq!(node.is_opaque(), populated);
            let coverage = tree.coverage();
            assert!(coverage.root_ok && tree.diagnostics.is_empty());
            assert_eq!(coverage.opaque_ranges, usize::from(populated));
            assert_eq!(coverage.is_partial(), populated);
            assert_eq!(tree.is_partial(), populated);
            assert_eq!(tree.to_string().contains("[opaque]"), populated);
            if populated {
                assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            }
        }
    }

    #[test]
    fn raw_pt_uses_the_profile_registry_without_requiring_a_mapped_read() {
        use wire_codec::ValueDomain;
        let entry = &RtpHeaderExtensionEntry::F;
        assert_eq!(
            entry.id.descriptor().semantics.domain,
            Some(ValueDomain::Negotiated)
        );
        assert!(entry.id.descriptor().semantics.values.is_none());
        assert_eq!(
            entry.payload.descriptor().semantics.domain,
            Some(ValueDomain::Opaque)
        );
        assert_eq!(
            RtpHeader::F.timestamp.descriptor().semantics.domain,
            Some(ValueDomain::Numeric)
        );
        let mut raw = [0x80, 0x80, 0, 1, 0, 0, 0, 7, 0, 0, 0, 9];
        for code in 0..=127 {
            raw[1] = 0x80 | code;
            let plain = RtpHeader::decode_exact(&raw[..]).unwrap();
            let report = RtpHeader::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap().payload_type, plain.payload_type);
            let pt = report.tree.find_by_path("flags.payload_type").unwrap();
            assert_eq!(pt.desc.semantics.domain, Some(ValueDomain::Negotiated));
            assert_eq!(pt.value, wire_codec::SyntaxValue::UInt(u64::from(code)));
            let info = pt.value_info().unwrap();
            if code == 0 {
                assert_eq!(info.label, "PCMU");
                assert_eq!(
                    pt.semantics().refs().next().unwrap().citation(),
                    "RFC 3551 Table 4"
                );
            } else if code >= 96 {
                assert_eq!(info.status, wire_codec::ValueStatus::Dynamic);
            }
        }
    }

    #[test]
    fn test_rtp_header_wire_inspect_bit_spans_rfc8285_entries_and_truncation() {
        use wire_codec::{BitHit, BitOrder, BitPos, NodeStatus, SyntaxValue};

        let ext = RtpHeaderExtension::from_one_byte_entries(&[
            RtpHeaderExtensionEntry {
                id: 1,
                payload: Bytes::from_static(&[0xAA]),
            },
            RtpHeaderExtensionEntry {
                id: 3,
                payload: Bytes::from_static(&[0x12, 0x34]),
            },
        ])
        .unwrap();

        let builder = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .marker(true)
            .sequence_number(4096)
            .timestamp(180_000)
            .ssrc(0xCAFE_BABE)
            .csrc(0x1111_1111)
            .unwrap()
            .csrc(0x2222_2222)
            .unwrap()
            .extension(ext);
        let wire = builder.build().encode_to_bytes().unwrap();

        let report = RtpHeader::inspect_bytes(wire.clone());
        assert!(report.is_ok(), "tree:\n{}", report.tree);

        let ver = report.tree.find_by_path("flags.version").unwrap();
        assert_eq!(ver.span.start, BitPos::new(0, 0));
        assert_eq!(ver.span.end, BitPos::new(0, 2));
        assert_eq!(ver.span.bit_order, BitOrder::Msb0);
        assert_eq!(ver.value, SyntaxValue::UInt(2));
        assert_eq!(ver.role(), wire_codec::FieldRole::Transient);
        let version = ver.semantics();
        let first = version.refs().next().unwrap();
        assert_eq!(first.role, wire_codec::RefRole::Constraint);
        assert_eq!(
            first.url().as_deref(),
            Some("https://www.rfc-editor.org/rfc/rfc3550.html#section-5.1")
        );
        assert_eq!(
            report.tree.find_by_path("timestamp").unwrap().desc.unit,
            Some("clock ticks")
        );
        assert_eq!(ver.doc(), Some("RTP protocol version."));

        let ssrc_node = report.tree.find_by_path("ssrc").unwrap();
        assert_eq!(ssrc_node.display_hint(), wire_codec::DisplayHint::Hex);
        assert_eq!(ssrc_node.formatted_value(), "0xcafebabe");
        assert_eq!(RtpHeader::SCHEMA.name(), "rtp_header");

        let pt = report.tree.find_by_path("flags.payload_type").unwrap();
        assert_eq!(pt.span.start, BitPos::new(1, 1));
        assert_eq!(pt.span.end, BitPos::new(2, 0));
        assert_eq!(pt.value, SyntaxValue::UInt(96));
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(1, 5)),
            BitHit::Node(pt.id)
        );

        let csrc1 = report.tree.find_by_path("csrc[1]").unwrap();
        assert_eq!(csrc1.span.byte_range(), 16..20);
        assert_eq!(csrc1.value, SyntaxValue::UInt(0x2222_2222));

        // Nested RFC 8285 One-Byte entry[1] starts after:
        // 12B fixed + 8B CSRC + 4B ext header + 2B entry[0] = byte 26!
        let e1_id = report
            .tree
            .find_by_path("header_extension.extension_data.entry[1].header.id")
            .unwrap();
        assert_eq!(e1_id.span.start, BitPos::new(26, 0));
        assert_eq!(e1_id.span.end, BitPos::new(26, 4));
        assert_eq!(e1_id.value, SyntaxValue::UInt(3));
        assert_eq!(
            e1_id.semantics().refs().next().unwrap().citation(),
            "RFC 8285 §4"
        );
        let length = report.tree.find_by_path("header_extension.length").unwrap();
        assert_eq!(
            length
                .semantics()
                .refs()
                .map(|r| r.citation())
                .collect::<Vec<_>>(),
            ["RFC 3550 §5.3.1", "RFC 8285 §4"]
        );

        // Truncate mid-CSRC[1] (keep only 18 bytes: 2 of 4 bytes of csrc[1])
        let truncated = RtpHeader::inspect_slice(&wire[..18]);
        assert!(truncated.parsed.is_err());
        assert_eq!(
            truncated.tree.find_by_path("csrc[0]").unwrap().status,
            NodeStatus::Ok
        );
        let trunc_csrc1 = truncated.tree.find_by_path("csrc[1]").unwrap();
        assert_eq!(trunc_csrc1.status, NodeStatus::Truncated);
        assert_eq!(trunc_csrc1.span.byte_range(), 16..18);
        assert_eq!(truncated.tree.diagnostics.len(), 1);
    }
}
