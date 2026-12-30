use std::{
    borrow::Cow,
    io::{self, Read},
};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, ScopeTarget, StructSchema, SyntaxValue,
    WireCodecError, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
};

/// standard box header (`size`, `type`, optional `largesize` & `usertype`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "box_header", spec = media_standards::ISO_14496_12_2026, syntax = "4.2.2", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "3.1.3"))]
#[wire_transient(
    size,
    domain = Numeric,
    unit = "bytes",
    doc = "Compact 32-bit total box size in bytes including the header. 0 extends the last top-level box to end of file and 1 selects the 64-bit largesize field."
)]
#[wire_transient(
    largesize,
    domain = Numeric,
    unit = "bytes",
    doc = "Extended 64-bit total box size in bytes including the header, present only when size is 1."
)]
#[wire_computed(
    computed_payload_size,
    domain = Numeric,
    unit = "bytes",
    doc = "Declared box size minus the complete header, including any large size and UUID. Absent for open-ended boxes."
)]
pub struct BoxHeader {
    /// Four-character box type identifier. 'uuid' indicates a 16-byte extended user_type follows.
    #[wire(values = crate::box_type::BoxType, fourcc)]
    pub box_type: FourCC,
    /// 16-byte extended UUID box type, present only when box_type is 'uuid'.
    #[wire(domain = Identifier, hex, constraint = "4.2.3")]
    pub user_type: Option<[u8; 16]>,
    #[wire(skip)]
    pub header_size: u64,
    /// Payload size in bytes, or `None` when wire `size == 0` (last top-level box extends to EOF).
    #[wire(skip)]
    pub payload_size: Option<u64>,
}

impl BoxHeader {
    // §4.2.3 reserves this UUID suffix for mapping a four-character type
    // into a UUID. A user extension cannot claim that same namespace.
    fn checked_user_type(uuid: [u8; 16]) -> Mp4FormatResult<[u8; 16]> {
        if uuid[4..] == [0, 0x11, 0, 0x10, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71] {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::UUID,
                field: "user_type",
                reason: "reserved ISO box type mapping".to_owned(),
            });
        }
        Ok(uuid)
    }

    /// Total encoded box size (`header_size + payload_size`), or `None` when open-ended (`size == 0`).
    #[inline]
    pub fn total_size(&self) -> Option<u64> {
        self.payload_size
            .and_then(|payload| self.header_size.checked_add(payload))
    }

    /// Read a box header from a synchronous stream, returning `Ok(None)` cleanly at exact EOF.
    pub fn read_from_reader<R: Read>(reader: &mut R) -> Mp4FormatResult<Option<Self>> {
        let mut head = [0u8; 8];
        let mut read_len = 0usize;
        while read_len < head.len() {
            match reader.read(&mut head[read_len..]) {
                Ok(0) if read_len == 0 => return Ok(None),
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated MP4 box header",
                    )
                    .into());
                }
                Ok(n) => read_len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }

        let compact_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let box_type = FourCC::new([head[4], head[5], head[6], head[7]]);

        let (total_size, mut header_size) = match compact_size {
            0 => (None, 8u64),
            1 => {
                let mut large_buf = [0u8; 8];
                reader.read_exact(&mut large_buf)?;
                let large = u64::from_be_bytes(large_buf);
                (Some(large), 16u64)
            }
            n => (Some(u64::from(n)), 8u64),
        };

        let user_type = if box_type == FourCC::UUID {
            let mut uuid = [0u8; 16];
            reader.read_exact(&mut uuid)?;
            header_size += 16;
            Some(Self::checked_user_type(uuid)?)
        } else {
            None
        };

        let payload_size = match total_size {
            Some(size) if size < header_size => {
                return Err(Mp4FormatError::InvalidBoxSize {
                    box_type,
                    size,
                    header_size,
                });
            }
            Some(size) => Some(size - header_size),
            None => None,
        };

        Ok(Some(Self {
            box_type,
            user_type,
            header_size,
            payload_size,
        }))
    }
}

impl WireInspect for BoxHeader {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let size = c.u32_be(Self::F.size)?;
        Self::decode_after_size(c, size, Self::F.box_type)
    }
}

impl BoxHeader {
    /// ISO/IEC 14496-12:2026 §4.2.2 reserves size zero for the last
    /// top-level box of a file, even if the parent has a known end.
    pub fn decode_child<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        Self::decode_child_with_type(c, Self::F.box_type)
    }

    /// The container owns the code space, while header framing and the
    /// FourCC's single physical read are shared by every child.
    pub(crate) fn decode_child_with_type<C: ByteCursor>(
        c: &mut C,
        type_field: FieldSpec,
    ) -> Mp4FormatResult<Self> {
        let size = c.try_map_u32_be(Self::F.size, |size| match size {
            0 => Err(Mp4FormatError::OpenEndedChild),
            n => Ok(n),
        })?;
        Self::decode_after_size(c, size, type_field)
    }

    pub fn child_payload_len(&self) -> Mp4FormatResult<usize> {
        usize::try_from(self.payload_size.ok_or(Mp4FormatError::OpenEndedChild)?)
            .map_err(|_| Mp4FormatError::SizeOverflow("child box payload"))
    }

    fn decode_after_size<C: ByteCursor>(
        c: &mut C,
        compact_size: u32,
        type_field: FieldSpec,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let box_type = FourCC::from_be_u32(c.u32_be(type_field)?);

        let (total_size, mut header_size) = match compact_size {
            0 => (None, 8u64),
            1 => (Some(c.u64_be(f.largesize)?), 16u64),
            n => (Some(u64::from(n)), 8u64),
        };

        let user_type = if box_type == FourCC::UUID {
            header_size += 16;
            Some(c.try_map_array(f.user_type, Self::checked_user_type)?)
        } else {
            None
        };

        let payload_size = match total_size {
            Some(size) if size < header_size => {
                return Err(Mp4FormatError::InvalidBoxSize {
                    box_type,
                    size,
                    header_size,
                });
            }
            Some(size) => Some(size - header_size),
            None => None,
        };

        if let Some(payload) = payload_size {
            c.computed(f.computed_payload_size, || {
                (SyntaxValue::UInt(payload), None)
            });
        }

        Ok(Self {
            box_type,
            user_type,
            header_size,
            payload_size,
        })
    }
}

impl WireDecode for BoxHeader {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for BoxHeader {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if (self.box_type == FourCC::UUID) != self.user_type.is_some() {
            return Err(Mp4FormatError::InvalidField {
                box_type: self.box_type,
                field: "user_type",
                reason: "user_type must be present if and only if box_type is 'uuid'".to_owned(),
            });
        }
        let uuid_len = if let Some(uuid) = self.user_type {
            Self::checked_user_type(uuid)?;
            16u64
        } else {
            0u64
        };
        match self.payload_size {
            None => {
                writer.write_u32_be(0);
                writer.write_slice(self.box_type.as_bytes());
            }
            Some(payload) => {
                let compact_total = 8u64
                    .checked_add(uuid_len)
                    .and_then(|v| v.checked_add(payload))
                    .ok_or(Mp4FormatError::SizeOverflow("box total size"))?;
                if compact_total <= u64::from(u32::MAX) && self.header_size <= 8 + uuid_len {
                    writer.write_u32_be(compact_total as u32);
                    writer.write_slice(self.box_type.as_bytes());
                } else {
                    let large_total = 16u64
                        .checked_add(uuid_len)
                        .and_then(|v| v.checked_add(payload))
                        .ok_or(Mp4FormatError::SizeOverflow("large box total size"))?;
                    writer.write_u32_be(1);
                    writer.write_slice(self.box_type.as_bytes());
                    writer.write_u64_be(large_total);
                }
            }
        }
        if let Some(uuid) = &self.user_type {
            writer.write_slice(uuid);
        }
        Ok(())
    }
}

/// FullBox extension (`version` u8 + 24-bit `flags`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "full_box_header", spec = media_standards::ISO_14496_12_2026, syntax = "4.2.2")]
pub struct FullBoxHeader {
    /// 8-bit format version that controls version-dependent field widths and layout in the enclosing box.
    #[wire(domain = Contextual)]
    pub version: u8,
    /// 24-bit mask defined by the enclosing box type and version. For example, trun bits 8–11 select per-sample duration, size, flags and composition offset respectively.
    #[wire(domain = Bitmask, hex)]
    pub flags: u32,
}

impl FullBoxHeader {
    pub const fn new(version: u8, flags: u32) -> Self {
        Self {
            version,
            flags: flags & 0x00FF_FFFF,
        }
    }

    fn require_v0(box_type: FourCC, version: u8) -> Mp4FormatResult<u8> {
        match version {
            0 => Ok(version),
            _ => Err(Mp4FormatError::UnsupportedVersion { box_type, version }),
        }
    }

    pub(crate) fn decode_checked<C: ByteCursor>(
        c: &mut C,
        check: impl FnOnce(u8) -> Mp4FormatResult<u8>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let version = c.try_map_u8(f.version, check)?;
        let flags = c.u24_be(f.flags)?;
        Ok(Self { version, flags })
    }

    pub(crate) fn decode_v0<C: ByteCursor>(c: &mut C, box_type: FourCC) -> Mp4FormatResult<Self> {
        Self::decode_checked(c, |v| Self::require_v0(box_type, v))
    }

    pub(crate) fn require_v0_v1(box_type: FourCC, version: u8) -> Mp4FormatResult<u8> {
        match version {
            0 | 1 => Ok(version),
            _ => Err(Mp4FormatError::UnsupportedVersion { box_type, version }),
        }
    }

    pub(crate) fn decode_v0_v1<C: ByteCursor>(
        c: &mut C,
        box_type: FourCC,
    ) -> Mp4FormatResult<Self> {
        Self::decode_checked(c, |v| Self::require_v0_v1(box_type, v))
    }

    pub(crate) fn encode_v0(
        &self,
        writer: &mut ByteWriter<'_>,
        box_type: FourCC,
    ) -> Mp4FormatResult<()> {
        Self::require_v0(box_type, self.version)?;
        self.encode(writer)
    }
}

impl WireInspect for FullBoxHeader {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_checked(c, Ok)
    }
}

impl WireDecode for FullBoxHeader {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FullBoxHeader {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.version);
        writer.write_u24_be(self.flags & 0x00FF_FFFF)?;
        Ok(())
    }
}

/// Generic raw child box captured from an enclosing container payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBox {
    pub header: BoxHeader,
    pub payload: Bytes,
}

impl RawBox {
    /// Construct a standard 8-byte-header raw box from its `FourCC` and payload.
    pub fn new(box_type: FourCC, payload: Bytes) -> Self {
        Self {
            header: BoxHeader {
                box_type,
                user_type: None,
                header_size: 8,
                payload_size: Some(payload.len() as u64),
            },
            payload,
        }
    }

    /// Re-encode this raw box preserving its `box_type` and optional `uuid` `user_type`.
    pub fn encode_to_bytes(&self) -> Mp4FormatResult<Bytes> {
        let header = BoxHeader {
            box_type: self.header.box_type,
            user_type: self.header.user_type,
            header_size: if self.header.user_type.is_some() {
                24
            } else {
                8
            },
            payload_size: Some(self.payload.len() as u64),
        };
        let mut out = BytesMut::with_capacity(32 + self.payload.len());
        {
            let mut writer = ByteWriter::new(&mut out);
            header.encode(&mut writer)?;
            writer.write_slice(&self.payload);
        }
        Ok(out.freeze())
    }
}

/// Decode sequential child boxes within a container cursor using scoped `sub_bytes`.
pub(crate) fn decode_child_boxes<C, ScBox, ScHdr, ScPayload, F>(
    c: &mut C,
    box_scope: ScBox,
    header_scope: ScHdr,
    payload_scope: ScPayload,
    mut on_child: F,
) -> Mp4FormatResult<()>
where
    C: ByteCursor,
    ScBox: ScopeTarget,
    ScHdr: ScopeTarget,
    ScPayload: ScopeTarget,
    F: FnMut(BoxHeader, &mut C::Sub) -> Mp4FormatResult<()>,
{
    decode_child_boxes_at(
        c,
        box_scope,
        header_scope,
        payload_scope,
        0,
        |header, sub, _| on_child(header, sub),
    )
}

/// Supply the bounded payload range in the enclosing input. Only a fully
/// validated child length establishes the position of the next sibling.
pub(crate) fn decode_child_boxes_at<C, ScBox, ScHdr, ScPayload, F>(
    c: &mut C,
    box_scope: ScBox,
    header_scope: ScHdr,
    payload_scope: ScPayload,
    base: usize,
    on_child: F,
) -> Mp4FormatResult<()>
where
    C: ByteCursor,
    ScBox: ScopeTarget,
    ScHdr: ScopeTarget,
    ScPayload: ScopeTarget,
    F: FnMut(BoxHeader, &mut C::Sub, std::ops::Range<usize>) -> Mp4FormatResult<()>,
{
    decode_list_at(
        c,
        (box_scope, header_scope, payload_scope),
        base,
        None,
        BoxHeader::F.box_type,
        |_| Ok(()),
        on_child,
    )?;
    Ok(())
}

/// QuickTime permits a final zero size word in some atom lists. Inspect it
/// only between fully consumed children, never inside the preceding payload.
/// With no terminator field the list follows ordinary ISO child framing.
pub(crate) fn decode_atom_list<C: ByteCursor>(
    c: &mut C,
    box_scope: impl ScopeTarget,
    header_scope: impl ScopeTarget,
    payload_scope: impl ScopeTarget,
    terminator: Option<(FourCC, FieldSpec)>,
    mut on_child: impl FnMut(BoxHeader, &mut C::Sub) -> Mp4FormatResult<()>,
) -> Mp4FormatResult<bool> {
    decode_list_at(
        c,
        (box_scope, header_scope, payload_scope),
        0,
        terminator.map(|(parent, field)| ListEnd::ZeroTerminator(parent, field)),
        BoxHeader::F.box_type,
        |_| Ok(()),
        |hdr, sub, _| on_child(hdr, sub),
    )
}

/// An earlier stopping point inside a bounded payload. Ordinary lists
/// continue until the parent runs out of bytes.
pub(crate) enum ListEnd {
    EntryCount(usize),
    ZeroTerminator(FourCC, FieldSpec),
}

/// Validate sibling types in the header scope, using the same field for the
/// read and any deferred diagnostic after a large size or UUID.
pub(crate) fn decode_list_at<C: ByteCursor>(
    c: &mut C,
    (box_scope, header_scope, payload_scope): (
        impl ScopeTarget,
        impl ScopeTarget,
        impl ScopeTarget,
    ),
    base: usize,
    end: Option<ListEnd>,
    type_field: FieldSpec,
    mut check_type: impl FnMut(FourCC) -> Mp4FormatResult<()>,
    mut on_child: impl FnMut(BoxHeader, &mut C::Sub, std::ops::Range<usize>) -> Mp4FormatResult<()>,
) -> Mp4FormatResult<bool> {
    let initial = c.remaining();
    let mut idx = 0u32;
    while c.has_remaining() {
        if matches!(end, Some(ListEnd::EntryCount(count)) if idx as usize == count) {
            break;
        }
        if c.remaining() == 4
            && let Some(ListEnd::ZeroTerminator(parent, field)) = end
        {
            return c.try_map_u32_be(field, |word| {
                if word == 0 {
                    Ok(true)
                } else {
                    Err(Mp4FormatError::InvalidField {
                        box_type: parent,
                        field: "terminator",
                        reason: "expected zero terminator".into(),
                    })
                }
            });
        }
        c.scope_indexed(box_scope, idx, |bc| {
            let header = bc.scope(header_scope, |hc| {
                let header = BoxHeader::decode_child_with_type(hc, type_field)?;
                check_type(header.box_type).map_err(|e| hc.field_error(type_field, e))?;
                Ok::<_, Mp4FormatError>(header)
            })?;
            bc.label_scope(|| Cow::Owned(header.box_type.to_string()));
            let payload_len = header.child_payload_len()?;
            if bc.remaining() < payload_len {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: header.box_type,
                    expected: payload_len as u64,
                    actual: bc.remaining() as u64,
                });
            }
            let start = base + (initial - bc.remaining());
            bc.sub_bytes(payload_scope, payload_len, |sub| {
                on_child(header, sub, start..start + payload_len)
            })
        })?;
        idx = idx.saturating_add(1);
    }
    Ok(false)
}

/// Ensure a child box sub-cursor consumed all bytes inside its bounded payload.
#[inline]
pub(crate) fn finish_exact_sub<C: ByteCursor>(sub: &C) -> Mp4FormatResult<()> {
    if sub.has_remaining() {
        return Err(WireCodecError::TrailingBytes(sub.remaining()).into());
    }
    Ok(())
}

/// Parse all child boxes sequentially within a bounded container payload (`Bytes`).
pub fn parse_child_boxes(data: Bytes) -> Mp4FormatResult<Vec<RawBox>> {
    let mut reader = ByteReader::from_bytes(data);
    let mut boxes = Vec::new();
    while reader.has_remaining() {
        let header = BoxHeader::decode_child(&mut reader)?;
        let payload_len = header.child_payload_len()?;
        if reader.remaining() < payload_len {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: header.box_type,
                expected: payload_len as u64,
                actual: reader.remaining() as u64,
            });
        }
        let payload = reader.read_bytes(payload_len)?;
        boxes.push(RawBox { header, payload });
    }
    Ok(boxes)
}

/// Encode any [`WireEncode`] body wrapped in a standard ISO BMFF box header.
pub fn encode_box<T: WireEncode>(box_type: FourCC, body: &T) -> Mp4FormatResult<Bytes>
where
    Mp4FormatError: From<T::Error>,
{
    let payload = body.encode_to_bytes()?;
    encode_raw_box(box_type, &payload)
}

/// Encode raw payload bytes wrapped in a standard ISO BMFF box header.
pub fn encode_raw_box(box_type: FourCC, payload: &[u8]) -> Mp4FormatResult<Bytes> {
    let header = BoxHeader {
        box_type,
        user_type: None,
        header_size: 8,
        payload_size: Some(payload.len() as u64),
    };
    let mut out = BytesMut::with_capacity(16 + payload.len());
    {
        let mut writer = ByteWriter::new(&mut out);
        header.encode(&mut writer)?;
        writer.write_slice(payload);
    }
    Ok(out.freeze())
}
