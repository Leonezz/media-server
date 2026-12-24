//! ID3v2.2–v2.4 envelopes and fixed-size ID3v1/1.1 trailers.
//! The v2 body is kept exactly as stored, including any extended header,
//! unsynchronisation bytes, frames and padding. No text or frame decoding
//! is necessary to locate the next record.

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, StructSchema, SyntaxValue, WireCodecError,
    WireDecode, WireFrame, WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, thiserror::Error)]
pub enum Id3Error {
    #[error("could not read ID3 field")]
    Wire(#[from] WireCodecError),
    #[error("invalid ID3 signature, expected {expected}")]
    Signature { expected: &'static str },
    #[error("unsupported ID3v2 major version {0}")]
    Major(u8),
    #[error("reserved ID3v2 revision 255")]
    Revision,
    #[error("nonzero ID3v2.{major} reserved flag bits {value:#x}")]
    ReservedFlags { major: u8, value: u8 },
    #[error("bit 7 is set in ID3 synchsafe size octet {index}")]
    Synchsafe { index: u32 },
    #[error("ID3v2.4 footer {field} is {actual}, expected {expected}")]
    FooterMismatch {
        field: &'static str,
        expected: u8,
        actual: u8,
    },
}

impl Diagnostic for Id3Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::Signature { expected } => reason!("id3.signature", expected),
            Self::Major(major) => reason!("id3.major", major),
            Self::Revision => reason!("id3.revision"),
            Self::ReservedFlags { major, value } => reason!("id3.reserved_flags", major, value),
            Self::Synchsafe { index } => reason!("id3.synchsafe", index),
            Self::FooterMismatch {
                field,
                expected,
                actual,
            } => reason!("id3.footer_mismatch", field, expected, actual),
        })
    }
}

fn signature(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    expected: &'static str,
) -> Result<(), Id3Error> {
    c.try_map_array::<3, _, _, _>(field, |value| {
        if value == expected.as_bytes() {
            Ok(value)
        } else {
            Err(Id3Error::Signature { expected })
        }
    })?;
    c.annotate_field(field, || (SyntaxValue::Text(expected.into()), None));
    Ok(())
}

// ID3v2.4 §3.4 mirrors every header field except the signature. Validate
// while reading each field so a discrepancy belongs to its own wire span.
fn mirrored(field: FieldSpec, actual: u8, expected: Option<u8>) -> Result<u8, Id3Error> {
    if let Some(expected) = expected
        && actual != expected
    {
        return Err(Id3Error::FooterMismatch {
            field: field.descriptor().name,
            expected,
            actual,
        });
    }
    Ok(actual)
}

/// Version-dependent 8-bit ID3v2 header or footer flags bitfield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "id3v2_flags",
    spec = media_standards::ID3V2_4,
    syntax = "3.1",
    reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax),
    reference(spec = media_standards::ID3V2_2, clause = "3.1", role = syntax)
)]
#[wire_transient(
    reserved,
    doc = "Trailing reserved flag bits (6 bits in v2.2, 5 in v2.3, 4 in v2.4).",
    note = "All undefined flag bits must be zero."
)]
pub struct Id3v2Flags {
    /// Indicates whether tag-level unsynchronisation was applied (bit 7).
    pub unsynchronisation: bool,
    /// Defined only in v2.2 (bit 6). The body remains opaque when this flag is set.
    #[wire(direct_only, spec = media_standards::ID3V2_2, syntax = "3.1")]
    pub compression: bool,
    /// Indicates whether an extended header precedes the frames (bit 6 in v2.3 and v2.4).
    #[wire(
        direct_only,
        reference(spec = media_standards::ID3V2_4, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax)
    )]
    pub extended_header: bool,
    /// Marks the tag as experimental (bit 5 in v2.3 and v2.4).
    #[wire(
        direct_only,
        reference(spec = media_standards::ID3V2_4, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax)
    )]
    pub experimental: bool,
    /// Indicates whether a 10-byte mirrored footer follows the tag body (bit 4 in v2.4 only).
    #[wire(
        direct_only,
        spec = media_standards::ID3V2_4,
        syntax = "3.1",
        semantics = "3.4"
    )]
    pub footer: bool,
}

impl Id3v2Flags {
    fn read<B: BitCursor>(b: &mut B, major: u8, mirror: Option<Self>) -> Result<Self, Id3Error> {
        let f = Self::F;
        let mut flag = |field, expected: Option<bool>| {
            b.try_map_bit(field, |bit| {
                mirrored(field, u8::from(bit), expected.map(u8::from))?;
                Ok::<_, Id3Error>(bit)
            })
        };
        let unsynchronisation = flag(f.unsynchronisation, mirror.map(|m| m.unsynchronisation))?;
        let compression = major == 2 && flag(f.compression, None)?;
        let extended_header =
            major >= 3 && flag(f.extended_header, mirror.map(|m| m.extended_header))?;
        let experimental = major >= 3 && flag(f.experimental, mirror.map(|m| m.experimental))?;
        let footer = major == 4 && flag(f.footer, mirror.map(|m| m.footer))?;
        b.try_map_bits(f.reserved, 8 - u32::from(major), |raw| {
            if raw == 0 {
                Ok(0u8)
            } else {
                Err(Id3Error::ReservedFlags {
                    major,
                    value: raw as u8,
                })
            }
        })?;
        Ok(Self {
            unsynchronisation,
            compression,
            extended_header,
            experimental,
            footer,
        })
    }
}

/// 10-byte ID3v2 header (or mirrored ID3v2.4 footer) framing an ID3v2 tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "id3v2_header",
    spec = media_standards::ID3V2_4,
    syntax = "3.1",
    reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax),
    reference(spec = media_standards::ID3V2_2, clause = "3.1", role = syntax)
)]
#[wire_transient(
    signature,
    doc = "3-byte ASCII identifier: ID3 for a tag header or 3DI for a mirrored v2.4 footer.",
    note = "Must be ID3 at the tag start or 3DI in an ID3v2.4 footer.",
    reference(spec = media_standards::ID3V2_4, clause = "3.4", role = syntax)
)]
#[wire_scope(
    synchsafe_size,
    doc = "Four 7-bit synchsafe octets encoding the 28-bit physical tag body size.",
    reference(spec = media_standards::ID3V2_4, clause = "6.2", role = semantics)
)]
#[wire_scope(
    octet,
    doc = "Indexed byte inside the 4-byte synchsafe tag size field (0..=3, big-endian)."
)]
#[wire_transient(
    high_bit,
    doc = "Most significant bit (bit 7) of a synchsafe size octet.",
    constraint = "6.2",
    note = "Must be zero to prevent false MPEG frame synchronization patterns."
)]
#[wire_transient(
    part,
    doc = "7-bit big-endian payload digit contributing to the 28-bit synchsafe tag body size.",
    reference(spec = media_standards::ID3V2_4, clause = "6.2", role = semantics)
)]
#[wire_computed(
    body_size,
    unit = "bytes",
    doc = "Derived 28-bit physical tag body byte length assembled from the four 7-bit synchsafe size parts, excluding the 10-byte header and optional 10-byte v2.4 footer.",
    semantics = "3.1",
    reference(spec = media_standards::ID3V2_4, clause = "6.2", role = semantics)
)]
pub struct Id3v2Header {
    /// ID3v2 major version number (supported values: 2, 3, or 4).
    #[wire(note = "Must never be 255; this envelope parser accepts versions 2, 3, and 4.")]
    pub major: u8,
    /// ID3v2 minor revision number (0xFF is reserved and rejected).
    #[wire(note = "Must never be 255.")]
    pub revision: u8,
    /// Version-dependent 8-bit header or footer flags bitfield.
    pub flags: Id3v2Flags,
    /// Physical size excluding the header and optional footer.
    #[wire(skip)]
    pub body_size: u32,
}

impl Id3v2Header {
    pub const LEN: usize = 10;

    pub const fn tag_len(&self) -> usize {
        Self::LEN + self.body_size as usize + if self.flags.footer { Self::LEN } else { 0 }
    }

    fn read(c: &mut impl ByteCursor, mirror: Option<Self>) -> Result<Self, Id3Error> {
        let f = Self::F;
        signature(c, f.signature, if mirror.is_some() { "3DI" } else { "ID3" })?;
        let major = c.try_map_u8(f.major, |v| {
            if !(2..=4).contains(&v) {
                return Err(Id3Error::Major(v));
            }
            mirrored(f.major, v, mirror.map(|header| header.major))
        })?;
        let revision = c.try_map_u8(f.revision, |v| {
            if v == 0xff {
                return Err(Id3Error::Revision);
            }
            mirrored(f.revision, v, mirror.map(|header| header.revision))
        })?;
        let flags = c.msb_fields::<1, _, _, _, _>(f.flags, |b| {
            Id3v2Flags::read(b, major, mirror.map(|header| header.flags))
        })?;
        let body_size = c.msb_fields::<4, _, _, Id3Error, _>(f.synchsafe_size, |b| {
            let mut size = 0u32;
            for index in 0..4 {
                let part = b.scope_indexed(f.octet, index, |b| {
                    b.try_map_bit(f.high_bit, |bit| {
                        if bit {
                            Err(Id3Error::Synchsafe { index })
                        } else {
                            Ok(false)
                        }
                    })?;
                    b.try_map_bits(f.part, 7, |value| {
                        let expected = mirror
                            .map(|header| ((header.body_size >> (21 - index * 7)) & 0x7f) as u8);
                        mirrored(f.part, value as u8, expected)
                    })
                })?;
                size = (size << 7) | u32::from(part);
            }
            Ok(size)
        })?;
        c.computed(f.body_size, || (SyntaxValue::UInt(body_size.into()), None));
        Ok(Self {
            major,
            revision,
            flags,
            body_size,
        })
    }
}

impl WireInspect for Id3v2Header {
    type Error = Id3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Id3Error> {
        Self::read(c, None)
    }
}

impl WireDecode for Id3v2Header {
    type Error = Id3Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Id3Error> {
        Self::decode_wire(reader)
    }
}

/// Complete ID3v2 tag envelope consisting of a 10-byte header, raw body bytes, and optional v2.4 footer.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "id3v2_tag",
    spec = media_standards::ID3V2_4,
    syntax = "3",
    reference(spec = media_standards::ID3V2_3, clause = "3", role = syntax),
    reference(spec = media_standards::ID3V2_2, clause = "3", role = syntax)
)]
#[wire_scope(
    footer,
    direct_only,
    doc = "Optional 10-byte ID3v2.4 footer mirroring the header with signature 3DI when flags.footer is set.",
    spec = media_standards::ID3V2_4,
    syntax = "3.4"
)]
pub struct Id3v2Tag {
    /// Leading 10-byte ID3v2 header declaring version, flags, and synchsafe body size.
    #[wire(
        direct_only,
        reference(spec = media_standards::ID3V2_4, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_2, clause = "3.1", role = syntax)
    )]
    pub header: Id3v2Header,
    /// Raw tag body bytes of length header.body_size (including any extended header, frames, unsynchronisation bytes, and padding).
    pub body: Bytes,
}

impl WireInspect for Id3v2Tag {
    type Error = Id3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Id3Error> {
        let f = Self::F;
        let header = c.scope(f.header, Id3v2Header::decode_wire)?;
        let body = c.bytes(f.body, header.body_size as usize)?;
        if header.flags.footer {
            c.scope(f.footer, |c| Id3v2Header::read(c, Some(header)))?;
        }
        Ok(Self { header, body })
    }
}

impl WireDecode for Id3v2Tag {
    type Error = Id3Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Id3Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for Id3v2Tag {
    fn peek_frame_len(input: &[u8]) -> Result<Option<usize>, Id3Error> {
        match Id3v2Header::decode(&mut ByteReader::from_slice(input)) {
            Ok(header) => Ok(Some(header.tag_len())),
            Err(Id3Error::Wire(WireCodecError::UnexpectedEof { .. })) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Fixed 128-byte ID3v1 / ID3v1.1 metadata trailer retaining original code page and padding.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "id3v1_tag",
    reference(spec = media_standards::ID3V1, role = syntax)
)]
#[wire_transient(
    signature,
    doc = "3-byte ASCII magic signature identifying the 128-byte ID3v1 trailer.",
    note = "Must be the three ASCII bytes TAG."
)]
#[wire_transient(
    separator,
    doc = "Zero separator byte at offset 125 delimiting the 28-byte ID3v1.1 comment from the track number.",
    note = "Present only in ID3v1.1 when byte 125 is 0x00 and byte 126 is nonzero."
)]
pub struct Id3v1Tag {
    /// 30-byte fixed-width song title field retaining raw code-page bytes and trailing padding.
    pub title: Bytes,
    /// 30-byte fixed-width artist name field retaining raw code-page bytes and trailing padding.
    pub artist: Bytes,
    /// 30-byte fixed-width album title field retaining raw code-page bytes and trailing padding.
    pub album: Bytes,
    /// 4-byte fixed-width ASCII release year field.
    pub year: Bytes,
    /// Fixed-width comment field: 30 bytes in ID3v1, or 28 bytes in ID3v1.1 when a nonzero track follows a zero separator.
    pub comment: Bytes,
    /// 1-based album track number at offset 126, present only in ID3v1.1 when preceded by a zero separator and nonzero.
    #[wire(note = "Present only in ID3v1.1 (1..=255).")]
    pub track: Option<u8>,
    /// Single-byte numeric genre index (0..=255; 255 conventionally indicates none or unknown).
    pub genre: u8,
}

impl Id3v1Tag {
    pub const LEN: usize = 128;
}

impl WireInspect for Id3v1Tag {
    type Error = Id3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Id3Error> {
        let f = Self::F;
        signature(c, f.signature, "TAG")?;
        let title = c.bytes(f.title, 30)?;
        let artist = c.bytes(f.artist, 30)?;
        let album = c.bytes(f.album, 30)?;
        let year = c.bytes(f.year, 4)?;
        let mut probe = [0; 30];
        let v11 = c.peek_up_to(&mut probe) == 30 && probe[28] == 0 && probe[29] != 0;
        let comment = c.bytes(f.comment, if v11 { 28 } else { 30 })?;
        let track = if v11 {
            c.u8(f.separator)?;
            Some(c.u8(f.track)?)
        } else {
            None
        };
        let genre = c.u8(f.genre)?;
        Ok(Self {
            title,
            artist,
            album,
            year,
            comment,
            track,
            genre,
        })
    }
}

impl WireDecode for Id3v1Tag {
    type Error = Id3Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Id3Error> {
        Self::decode_wire(reader)
    }
}
