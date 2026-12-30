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

#[derive(wire_codec::InspectLabel)]
#[repr(u8)]
#[inspect(table = "id3v2.major")]
enum MajorVersion {
    /// Header with unsynchronisation and compression flags.
    #[inspect(label = "ID3v2.2", spec = media_standards::ID3V2_2, clause = "3.1")]
    V22 = 2,
    /// Header with extended header and experimental flags.
    #[inspect(label = "ID3v2.3", spec = media_standards::ID3V2_3, clause = "3.1")]
    V23 = 3,
    /// Header with an optional mirrored footer.
    #[inspect(label = "ID3v2.4", spec = media_standards::ID3V2_4, clause = "3.1")]
    V24 = 4,
    /// Neither version octet may contain this value.
    #[inspect(status = forbidden, spec = media_standards::ID3V2_4, clause = "3.1")]
    Forbidden = 0xff,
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
    domain = Reserved,
    doc = "Trailing reserved flag bits (6 bits in v2.2, 5 in v2.3, 4 in v2.4).",
    note = "All undefined flag bits must be zero."
)]
pub struct Id3v2Flags {
    /// Indicates whether tag-level unsynchronisation was applied (bit 7).
    #[wire(domain = Flag)]
    pub unsynchronisation: bool,
    /// Set when ID3v2.2 tag compression is indicated (bit 6).
    #[wire(domain = Flag, direct_only, spec = media_standards::ID3V2_2, syntax = "3.1")]
    pub compression: bool,
    /// Indicates whether an extended header precedes the frames (bit 6 in v2.3 and v2.4).
    #[wire(
        domain = Flag,
        direct_only,
        reference(spec = media_standards::ID3V2_4, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax)
    )]
    pub extended_header: bool,
    /// Marks the tag as experimental (bit 5 in v2.3 and v2.4).
    #[wire(
        domain = Flag,
        direct_only,
        reference(spec = media_standards::ID3V2_4, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax)
    )]
    pub experimental: bool,
    /// Indicates whether a 10-byte mirrored footer follows the tag body (bit 4 in v2.4 only).
    #[wire(
        domain = Flag,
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
        let compression = major == MajorVersion::V22 as u8 && flag(f.compression, None)?;
        let extended_header = major >= MajorVersion::V23 as u8
            && flag(f.extended_header, mirror.map(|m| m.extended_header))?;
        let experimental = major >= MajorVersion::V23 as u8
            && flag(f.experimental, mirror.map(|m| m.experimental))?;
        let footer = major == MajorVersion::V24 as u8 && flag(f.footer, mirror.map(|m| m.footer))?;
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
    domain = Fixed,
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
    domain = Fixed,
    doc = "Most significant bit (bit 7) of a synchsafe size octet.",
    constraint = "6.2",
    note = "Must be zero to prevent false MPEG frame synchronization patterns."
)]
#[wire_transient(
    part,
    domain = Numeric,
    doc = "7-bit big-endian payload digit contributing to the 28-bit synchsafe tag body size.",
    reference(spec = media_standards::ID3V2_4, clause = "6.2", role = semantics)
)]
#[wire_computed(
    body_size,
    domain = Numeric,
    unit = "bytes",
    doc = "Derived 28-bit physical tag body byte length assembled from the four 7-bit synchsafe size parts, excluding the 10-byte header and optional 10-byte v2.4 footer.",
    semantics = "3.1",
    reference(spec = media_standards::ID3V2_4, clause = "6.2", role = semantics)
)]
pub struct Id3v2Header {
    /// ID3v2 major version number identifying the tag structure.
    #[wire(values = MajorVersion, note = "The major version byte must not be 255.")]
    pub major: u8,
    /// Minor revision of the ID3v2 tag format.
    #[wire(domain = Numeric, note = "Must never be 255.")]
    pub revision: u8,
    /// Version-dependent 8-bit header or footer flags bitfield.
    #[wire(domain = Bitmask)]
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
            if !(MajorVersion::V22 as u8..=MajorVersion::V24 as u8).contains(&v) {
                return Err(Id3Error::Major(v));
            }
            mirrored(f.major, v, mirror.map(|header| header.major))
        })?;
        let revision = c.try_map_u8(f.revision, |v| {
            if v == MajorVersion::Forbidden as u8 {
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
        domain = Structure,
        direct_only,
        reference(spec = media_standards::ID3V2_4, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_3, clause = "3.1", role = syntax),
        reference(spec = media_standards::ID3V2_2, clause = "3.1", role = syntax)
    )]
    pub header: Id3v2Header,
    /// Raw tag body bytes of length header.body_size (including any extended header, frames, unsynchronisation bytes, and padding).
    #[wire(domain = Opaque)]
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

// Appendix A separates the 80 original genre codes from the Winamp extension.
// Codes beyond this edition are retained without assuming a later vendor list.
macro_rules! genres {
    (standard { $($code:literal => $name:literal),+ $(,)? }
     winamp { $($ext:literal => $extra:literal),+ $(,)? }) => {
        wire_codec::value_table! {
            Genre, "id3v1.genre", media_standards::ID3V2_3, "Appendix A",
            [
                $((Exact($code), Assigned, $name, "Original ID3v1 genre."),)+
                $((Exact($ext), Private, $extra, "Winamp extension to the ID3v1 genre list."),)+
            ]
        }
    };
}

genres! {
    standard {
        0 => "Blues", 1 => "Classic Rock", 2 => "Country", 3 => "Dance", 4 => "Disco",
        5 => "Funk", 6 => "Grunge", 7 => "Hip-Hop", 8 => "Jazz", 9 => "Metal",
        10 => "New Age", 11 => "Oldies", 12 => "Other", 13 => "Pop", 14 => "R&B",
        15 => "Rap", 16 => "Reggae", 17 => "Rock", 18 => "Techno", 19 => "Industrial",
        20 => "Alternative", 21 => "Ska", 22 => "Death Metal", 23 => "Pranks",
        24 => "Soundtrack", 25 => "Euro-Techno", 26 => "Ambient", 27 => "Trip-Hop",
        28 => "Vocal", 29 => "Jazz+Funk", 30 => "Fusion", 31 => "Trance",
        32 => "Classical", 33 => "Instrumental", 34 => "Acid", 35 => "House",
        36 => "Game", 37 => "Sound Clip", 38 => "Gospel", 39 => "Noise",
        40 => "AlternRock", 41 => "Bass", 42 => "Soul", 43 => "Punk", 44 => "Space",
        45 => "Meditative", 46 => "Instrumental Pop", 47 => "Instrumental Rock",
        48 => "Ethnic", 49 => "Gothic", 50 => "Darkwave", 51 => "Techno-Industrial",
        52 => "Electronic", 53 => "Pop-Folk", 54 => "Eurodance", 55 => "Dream",
        56 => "Southern Rock", 57 => "Comedy", 58 => "Cult", 59 => "Gangsta",
        60 => "Top 40", 61 => "Christian Rap", 62 => "Pop/Funk", 63 => "Jungle",
        64 => "Native American", 65 => "Cabaret", 66 => "New Wave", 67 => "Psychadelic",
        68 => "Rave", 69 => "Showtunes", 70 => "Trailer", 71 => "Lo-Fi", 72 => "Tribal",
        73 => "Acid Punk", 74 => "Acid Jazz", 75 => "Polka", 76 => "Retro",
        77 => "Musical", 78 => "Rock & Roll", 79 => "Hard Rock",
    }
    winamp {
        80 => "Folk", 81 => "Folk-Rock", 82 => "National Folk", 83 => "Swing",
        84 => "Fast Fusion", 85 => "Bebob", 86 => "Latin", 87 => "Revival",
        88 => "Celtic", 89 => "Bluegrass", 90 => "Avantgarde", 91 => "Gothic Rock",
        92 => "Progressive Rock", 93 => "Psychedelic Rock", 94 => "Symphonic Rock",
        95 => "Slow Rock", 96 => "Big Band", 97 => "Chorus", 98 => "Easy Listening",
        99 => "Acoustic", 100 => "Humour", 101 => "Speech", 102 => "Chanson",
        103 => "Opera", 104 => "Chamber Music", 105 => "Sonata", 106 => "Symphony",
        107 => "Booty Bass", 108 => "Primus", 109 => "Porn Groove", 110 => "Satire",
        111 => "Slow Jam", 112 => "Club", 113 => "Tango", 114 => "Samba",
        115 => "Folklore", 116 => "Ballad", 117 => "Power Ballad", 118 => "Rhythmic Soul",
        119 => "Freestyle", 120 => "Duet", 121 => "Punk Rock", 122 => "Drum Solo",
        123 => "Acapella", 124 => "Euro-House", 125 => "Dance Hall",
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
    domain = Fixed,
    doc = "3-byte ASCII magic signature identifying the 128-byte ID3v1 trailer.",
    note = "Must be the three ASCII bytes TAG."
)]
#[wire_transient(
    separator,
    domain = Fixed,
    doc = "Zero separator byte at offset 125 delimiting the 28-byte ID3v1.1 comment from the track number.",
    note = "Present only in ID3v1.1 when byte 125 is 0x00 and byte 126 is nonzero."
)]
pub struct Id3v1Tag {
    /// 30-byte fixed-width song title field retaining raw code-page bytes and trailing padding.
    #[wire(domain = Text)]
    pub title: Bytes,
    /// 30-byte fixed-width artist name field retaining raw code-page bytes and trailing padding.
    #[wire(domain = Text)]
    pub artist: Bytes,
    /// 30-byte fixed-width album title field retaining raw code-page bytes and trailing padding.
    #[wire(domain = Text)]
    pub album: Bytes,
    /// 4-byte fixed-width ASCII release year field.
    #[wire(domain = Text)]
    pub year: Bytes,
    /// Fixed-width comment field: 30 bytes in ID3v1, or 28 bytes in ID3v1.1 when a nonzero track follows a zero separator.
    #[wire(domain = Text)]
    pub comment: Bytes,
    /// 1-based album track number at offset 126, present only in ID3v1.1 when preceded by a zero separator and nonzero.
    #[wire(domain = Numeric, note = "Present only in ID3v1.1 (1..=255).")]
    pub track: Option<u8>,
    /// ID3v1 genre code. The conventional unknown marker 255 is outside the published list.
    #[wire(values = Genre)]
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
