use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ScopeSpec, StructSchema, SyntaxValue, WireDecode, WireFrame,
    WireInspect, WireSchema,
};

use super::EnhancedBitStreamInfo;
use crate::{Ac3Error, config::checked, trailer::read_aux};
use wire_codec::crc::crc16_8005 as crc16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Eac3StreamType {
    Independent = 0,
    Dependent = 1,
    Converted = 2,
}

wire_codec::value_table! {
    StreamTypeCode, "eac3.strmtyp", media_standards::ETSI_TS_102_366_V141, "Table E.1.1",
    [
        (Exact(Eac3StreamType::Independent as u64), Assigned, "Independent", "Independently decodable substream."),
        (Exact(Eac3StreamType::Dependent as u64), Assigned, "Dependent", "Decode with the associated independent substream."),
        (Exact(Eac3StreamType::Converted as u64), Assigned, "Converted", "Independent programme converted from AC-3, without dependent substreams."),
        (Exact(3), Reserved, "Reserved", "No stream type is assigned."),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.1", id = "eac3_header", syntax = "Annex E.1.2.2")]
#[wire_transient(
    syncword,
    domain = Fixed,
    hex,
    semantics = "4.4.1.1",
    doc = "Fixed 16-bit synchronization pattern 0x0B77 at the beginning of a syncframe."
)]
#[wire_scope(
    codes,
    doc = "First sixteen bits of bitstream information giving stream type, substream number and frame extent."
)]
struct Header {
    /// Identifies an independent substream, a dependent substream or a stream converted from AC-3.
    #[wire(values = StreamTypeCode, semantics = "Annex E.1.3.1.1")]
    strmtyp: u8,
    /// Three-bit substream identifier interpreted in the context of the stream type.
    #[wire(domain = Identifier, semantics = "Annex E.1.3.1.2")]
    substreamid: u8,
    /// Syncframe size in 16-bit words minus one, including the syncword and checksum.
    #[wire(domain = Numeric, semantics = "Annex E.1.3.1.3")]
    frmsiz: u16,
}

impl Header {
    fn read(c: &mut impl ByteCursor) -> Result<Self, Ac3Error> {
        let f = Self::F;
        c.try_map_u16_be(f.syncword, |word| match word {
            0x0b77 => Ok(word),
            other => Err(Ac3Error::SyncWord(other)),
        })?;
        c.msb_prefix::<2, _, _, Ac3Error, _>(f.codes, |b| {
            let strmtyp = b.try_map_bits(f.strmtyp, 2, |v| checked("strmtyp", v as u8, 2))?;
            let substreamid = b.u8_bits(f.substreamid, 3)?;
            let frmsiz = b.try_map_bits(f.frmsiz, 11, |v| {
                // A frame needs at least the 32-bit envelope, mandatory
                // bitstream information and the 16-bit checksum.
                if v < 4 {
                    return Err(Ac3Error::EnhancedExtent {
                        field: "frmsiz",
                        value: (v as usize + 1) * 16,
                    });
                }
                Ok(v as u16)
            })?;
            Ok(Self {
                strmtyp,
                substreamid,
                frmsiz,
            })
        })
    }

    fn frame_size(self) -> usize {
        2 * (usize::from(self.frmsiz) + 1)
    }

    fn is_primary(self) -> bool {
        self.stream_type() != Eac3StreamType::Dependent && self.substreamid == 0
    }

    fn stream_type(self) -> Eac3StreamType {
        match self.strmtyp {
            0 => Eac3StreamType::Independent,
            1 => Eac3StreamType::Dependent,
            _ => Eac3StreamType::Converted,
        }
    }
}

/// An Enhanced AC-3 syncframe. A syncframe has its own CRC and block
/// count. One MP4 sample can contain several such frames.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.0")]
#[wire(name = "eac3_syncframe")]
#[wire_scope(
    body,
    local,
    doc = "Bytes between the frame size and the final checksum."
)]
#[wire_scope(
    bits,
    local,
    doc = "Bitstream information, audio data and trailer preceding the checksum."
)]
#[wire_scope(
    audio_blocks_and_fill,
    local,
    doc = "Coded audio and any fill preceding user auxiliary data or the auxiliary trailer."
)]
#[wire_scope(
    auxdata,
    syntax = "Annex E.1.2.5",
    semantics = "4.4.4",
    doc = "Optional auxiliary data, its length and presence information before the error check."
)]
#[wire_transient(
    encinfo,
    domain = Reserved,
    syntax = "Annex E.1.2.6",
    semantics = "Annex D.1.3.12",
    doc = "Bit reserved for the encoder immediately before the frame checksum."
)]
#[wire_computed(
    crc2_valid,
    domain = Flag,
    semantics = "Annex E.2.2",
    doc = "Whether the CRC of the entire syncframe after the syncword has a zero remainder."
)]
pub struct Eac3Frame {
    /// Synchronization word and initial bitstream fields identifying the substream and frame size.
    #[wire(domain = Structure, syntax = "Annex E.1.2.1", syntax = "Annex E.1.2.2")]
    header: Header,
    /// Stream parameters and optional metadata following the frame size.
    #[wire(domain = Structure, syntax = "Annex E.1.2.2", semantics = "Annex E.1.3.1")]
    bsi: EnhancedBitStreamInfo,
    #[wire(skip)]
    auxdatal: Option<u16>,
    /// Sixteen-bit error detection word covering the syncframe after the synchronization word.
    #[wire(hex, domain = Bytes, syntax = "Annex E.1.2.6", semantics = "Annex E.2.2")]
    crc2: u16,
    #[wire(skip)]
    residue: u16,
}

impl Eac3Frame {
    /// Bound per-frame lookahead (in particular the CRC dither seed) to one
    /// syncframe. An incomplete or invalid envelope is re-read in its own
    /// scope so the original field and physical position carry the error.
    /// In a bounded aggregate, leave the next primary and all its siblings
    /// untouched if their duration would exceed the remaining block budget.
    pub(super) fn window(
        c: &impl ByteCursor,
        remaining_blocks: Option<u8>,
    ) -> Option<(usize, bool)> {
        let mut prefix = [0; 6];
        let count = c.peek_up_to(&mut prefix);
        let mut reader = ByteReader::from_slice(&prefix[..count]);
        let Ok(header) = Header::read(&mut reader) else {
            return Some((count.min(4), false));
        };
        if let Some(left) = remaining_blocks
            && header.is_primary()
            && (left == 0 || Self::prefix_blocks(&mut reader).is_ok_and(|blocks| blocks > left))
        {
            return None;
        }
        Some((header.frame_size().min(c.remaining()), header.is_primary()))
    }

    /// Independent (including converted) substream zero.
    pub fn is_primary(&self) -> bool {
        self.header.is_primary()
    }

    pub fn frame_size(&self) -> usize {
        self.header.frame_size()
    }
    pub fn stream_type(&self) -> Eac3StreamType {
        self.header.stream_type()
    }
    pub fn substream_id(&self) -> u8 {
        self.header.substreamid
    }
    pub fn bsi(&self) -> &EnhancedBitStreamInfo {
        &self.bsi
    }
    pub fn blocks(&self) -> u8 {
        self.bsi.blocks()
    }
    pub fn sample_rate(&self) -> u32 {
        self.bsi.sample_rate()
    }
    pub fn samples_per_frame(&self) -> u32 {
        u32::from(self.blocks()) * 256
    }
    pub fn channels(&self) -> u8 {
        self.bsi.channels()
    }
    pub fn crc2(&self) -> u16 {
        self.crc2
    }
    pub fn auxiliary_bits(&self) -> Option<u16> {
        self.auxdatal
    }

    pub fn validate_crc(&self) -> Result<(), Ac3Error> {
        if self.residue != 0 {
            return Err(Ac3Error::Crc {
                part: 2,
                residue: self.residue,
            });
        }
        Ok(())
    }

    pub(crate) fn read_with<C: ByteCursor, T>(
        c: &mut C,
        before_aux: ScopeSpec,
        read_audio: impl FnOnce(
            &mut <C::Sub as ByteCursor>::MsbSlice,
            Eac3StreamType,
            u8,
            &EnhancedBitStreamInfo,
            usize,
        ) -> Result<T, Ac3Error>,
    ) -> Result<(Self, T), Ac3Error> {
        let f = Self::F;
        let header = c.scope(f.header, Header::read)?;
        let expected = header.frame_size() - 6;
        let available = expected.min(c.remaining());
        let (raw, (bsi, auxdatal, output)) = c.sub_bytes_with_raw(f.body, available, |body| {
            let mut tail = [0; 2];
            body.peek_tail(&mut tail);
            body.msb_bits(f.bits, available, |b| {
                let kind = header.stream_type();
                let bsi = b.scope(f.bsi, |b| EnhancedBitStreamInfo::read(b, kind))?;
                let output = read_audio(b, kind, header.substreamid, &bsi, header.frame_size())?;
                let auxdatal = b.scope(f.auxdata, |b| {
                    read_aux(
                        b,
                        available == expected,
                        u16::from_be_bytes(tail),
                        before_aux,
                        f.encinfo,
                    )
                })?;
                Ok::<_, Ac3Error>((bsi, auxdatal, output))
            })
        })?;
        let crc2 = c.u16_be(f.crc2)?;
        // Annex E protects everything after syncword with a single CRC.
        let codes =
            u16::from(header.strmtyp) << 14 | u16::from(header.substreamid) << 11 | header.frmsiz;
        let residue = crc16(
            crc16(crc16(0, &codes.to_be_bytes()), &raw),
            &crc2.to_be_bytes(),
        );
        c.computed(f.crc2_valid, || (SyntaxValue::Bool(residue == 0), None));
        Ok((
            Self {
                header,
                bsi,
                auxdatal,
                crc2,
                residue,
            },
            output,
        ))
    }
}

impl Eac3Frame {
    fn prefix_blocks(reader: &mut impl ByteCursor) -> Result<u8, Ac3Error> {
        reader.msb_prefix::<2, _, _, Ac3Error, _>(Self::F.bits, |b| {
            Ok(EnhancedBitStreamInfo::coding(b)?.blocks())
        })
    }

    pub(super) fn prefix(input: &[u8]) -> Result<Option<(usize, bool)>, Ac3Error> {
        if input.len() < 6 {
            if let [hi, lo, ..] = input
                && [*hi, *lo] != [0x0b, 0x77]
            {
                return Err(Ac3Error::SyncWord(u16::from_be_bytes([*hi, *lo])));
            }
            return Ok(None);
        }
        let mut reader = ByteReader::from_slice(input);
        let header = Header::read(&mut reader)?;
        Self::prefix_blocks(&mut reader)?;
        Ok(Some((header.frame_size(), header.is_primary())))
    }
}

impl WireFrame for Eac3Frame {
    fn peek_frame_len(input: &[u8]) -> Result<Option<usize>, Ac3Error> {
        Ok(Self::prefix(input)?.map(|(size, _)| size))
    }
}

impl WireDecode for Eac3Frame {
    type Error = Ac3Error;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, Ac3Error> {
        Self::decode_wire(c)
    }
}

impl WireInspect for Eac3Frame {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        let (frame, ()) =
            Self::read_with(c, Self::F.audio_blocks_and_fill, |_, _, _, _, _| Ok(()))?;
        Ok(frame)
    }
}
