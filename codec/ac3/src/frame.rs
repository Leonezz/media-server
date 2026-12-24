use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, MsbBitReader, StructSchema, SyntaxValue, WireDecode,
    WireFrame, WireInspect, WireSchema,
};

use crate::{
    Ac3Config, Ac3Error, BitStreamInfo,
    config::{KBPS, check_bsid, checked},
};

/// AC-3 syncinfo header plus the fixed-width leading BSI byte (bsid and bsmod).
///
/// The bsid field sits at the same offset in E-AC-3, whose earlier size fields
/// use a different layout, so bsid is validated before fscod and frmsizecod.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.1",
    semantics = "4.4.1"
)]
#[wire_transient(
    syncword,
    hex,
    doc = "16-bit AC-3 sync frame start word.",
    constraint = "4.4.1",
    note = "Must be 0x0b77."
)]
#[wire_scope(
    codes,
    local,
    doc = "Bit-packed two-byte reader scope holding fscod, frmsizecod, bsid, and bsmod."
)]
pub(crate) struct Header {
    /// 16-bit CRC covering the first 5/8 of the sync frame (rounded in 16-bit words), excluding syncword.
    #[wire(hex, semantics = "4.4.1", constraint = "6.10.1")]
    pub(crate) crc1: u16,
    /// Sample rate code (0 = 48 kHz, 1 = 44.1 kHz, 2 = 32 kHz; 3 is reserved).
    #[wire(
        table = "Table 4.1",
        constraint = "4.4.1",
        note = "Valid values are 0..=2; validated after bsid so E-AC-3 frames are diagnosed by bsid first."
    )]
    fscod: u8,
    /// Frame size code indexing nominal bit rate (frmsizecod / 2, 32..=640 kbit/s) and frame size in 16-bit words; low bit selects the +1 word length at 44.1 kHz.
    #[wire(
        table = "Table 4.13",
        constraint = "4.4.1",
        note = "Valid values are 0..=37."
    )]
    frmsizecod: u8,
    /// Bit stream identification version code.
    #[wire(
        direct_only,
        syntax = "4.3.2",
        semantics = "4.4.2",
        constraint = "4.4.2",
        note = "Standard AC-3 parser accepts 0..=8; 6 selects Annex D alternate BSI and values above 8 (such as E-AC-3 bsid 16) are rejected."
    )]
    pub(crate) bsid: u8,
    /// Bit stream mode identifying the audio service type.
    #[wire(direct_only, syntax = "4.3.2", semantics = "4.4.2")]
    bsmod: u8,
}

impl Header {
    fn read<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        let f = Self::F;
        c.try_map_u16_be(f.syncword, |value| match value {
            0x0b77 => Ok(value),
            _ => Err(Ac3Error::SyncWord(value)),
        })?;
        let crc1 = c.u16_be(f.crc1)?;
        c.msb_bits(f.codes, c.remaining().min(2), |b| {
            let fscod = b.u8_bits(f.fscod, 2)?;
            let frmsizecod = b.u8_bits(f.frmsizecod, 6)?;
            let bsid = b.try_map_bits(f.bsid, 5, |v| check_bsid(v as u8))?;
            checked("fscod", fscod, 2).map_err(|e| b.field_error(f.fscod, e))?;
            checked("frmsizecod", frmsizecod, 37).map_err(|e| b.field_error(f.frmsizecod, e))?;
            let bsmod = b.u8_bits(f.bsmod, 3)?;
            Ok(Self {
                crc1,
                fscod,
                frmsizecod,
                bsid,
                bsmod,
            })
        })
    }

    pub(crate) fn config(&self, bsi: &BitStreamInfo) -> Result<Ac3Config, Ac3Error> {
        Ac3Config::try_new(
            self.fscod,
            self.bsid,
            self.bsmod,
            bsi.acmod,
            bsi.lfeon,
            self.frmsizecod / 2,
        )
    }

    /// ETSI TS 102 366 table 4.13. At 44.1 kHz the low bit selects the
    /// shorter/longer whole-word representation of a fractional frame size.
    pub(crate) fn frame_size(&self) -> usize {
        let kbps = usize::from(KBPS[usize::from(self.frmsizecod / 2)]);
        let words = match self.fscod {
            0 => kbps * 2,
            1 => kbps * 320 / 147 + usize::from(self.frmsizecod & 1),
            _ => kbps * 3,
        };
        words * 2
    }
}

/// Bounded AC-3 sync frame containing syncinfo, BSI, six audio blocks, optional auxiliary data, and trailing CRC-2.
///
/// Compressed audio blocks remain in the caller's input in frame-only mode.
/// Integrity is available separately so damaged records stay inspectable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    name = "ac3_syncframe",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3",
    semantics = "4.4"
)]
#[wire_scope(
    body,
    local,
    doc = "Frame body envelope spanning bytes between the 6-byte header and trailing 2-byte crc2, shared by frame-only and block-level parsers."
)]
#[wire_scope(
    bsi_bytes,
    local,
    doc = "Byte-aligned bit-reader scope spanning the variable-length BSI remainder and any trailing bits of its final byte."
)]
#[wire_transient(
    audio_start,
    local,
    doc = "Frame-only split of leading audblk[0] bits sharing the final byte of bsi_bytes when BSI is not byte-aligned."
)]
#[wire_transient(
    audio_blocks_and_auxbits,
    local,
    doc = "Frame-only unparsed byte span covering the six coded audio blocks and any preceding auxiliary fill before the final two bytes of auxdata/errorcheck."
)]
#[wire_scope(
    auxdata,
    doc = "Auxiliary data trailer and crcrsv bit located immediately before crc2.",
    syntax = "4.3.4",
    semantics = "4.4.4"
)]
#[wire_transient(
    audio_end,
    local,
    doc = "Frame-only 14-bit span immediately preceding auxdatae when auxdatae is clear, belonging to coded audio blocks or fill rather than auxdatal."
)]
#[wire_transient(
    auxdatae,
    doc = "Auxiliary data exists flag indicating whether the preceding 14 bits encode auxdatal.",
    syntax = "4.3.4",
    semantics = "4.4.4"
)]
#[wire_transient(
    crcrsv,
    doc = "CRC reserved bit immediately preceding crc2.",
    syntax = "4.3.5",
    semantics = "4.4.5"
)]
#[wire_computed(
    crc1_valid,
    doc = "Whether CRC-1 over the first 5/8 of the sync frame (rounded in 16-bit words, excluding syncword) yields a zero residue with polynomial x^16 + x^15 + x^2 + 1.",
    semantics = "6.10.1"
)]
#[wire_computed(
    crc2_valid,
    doc = "Whether CRC-2 over the full sync frame (excluding syncword) yields a zero residue with polynomial x^16 + x^15 + x^2 + 1.",
    semantics = "6.10.1"
)]
pub struct Ac3Frame {
    /// Syncinfo fields and the fixed-width leading byte of BSI (bsid and bsmod).
    #[wire(syntax = "4.3.1", semantics = "4.4.1")]
    header: Header,
    /// Remaining bit stream information fields following bsmod.
    #[wire(syntax = "4.3.2", semantics = "4.4.2")]
    bsi: BitStreamInfo,
    /// Length of user auxiliary data in bits, stored immediately before auxdatae when auxdatae is set.
    #[wire(
        unit = "bits",
        syntax = "4.3.4",
        semantics = "4.4.4",
        constraint = "4.4.4",
        note = "Must not exceed the available bits between BSI (or block 5 when decoding) and auxdatal."
    )]
    auxdatal: Option<u16>,
    /// 16-bit CRC covering the entire sync frame excluding syncword.
    #[wire(hex, syntax = "4.3.5", semantics = "4.4.5", constraint = "6.10.1")]
    crc2: u16,
    #[wire(skip)]
    config: Ac3Config,
    #[wire(skip)]
    residues: [u16; 2],
}

impl Ac3Frame {
    pub const fn config(&self) -> Ac3Config {
        self.config
    }
    pub fn frame_size(&self) -> usize {
        self.header.frame_size()
    }
    pub const fn frmsizecod(&self) -> u8 {
        self.header.frmsizecod
    }
    pub const fn bsi(&self) -> &BitStreamInfo {
        &self.bsi
    }
    pub const fn crc1(&self) -> u16 {
        self.header.crc1
    }
    pub const fn crc2(&self) -> u16 {
        self.crc2
    }
    pub const fn auxiliary_bits(&self) -> Option<u16> {
        self.auxdatal
    }

    /// Check the first 5/8 and the complete frame, excluding the sync word.
    pub fn validate_crc(&self) -> Result<(), Ac3Error> {
        for (part, residue) in [1, 2].into_iter().zip(self.residues) {
            if residue != 0 {
                return Err(Ac3Error::Crc { part, residue });
            }
        }
        Ok(())
    }
}

impl WireFrame for Ac3Frame {
    fn peek_frame_len(input: &[u8]) -> Result<Option<usize>, Ac3Error> {
        if input.len() < 6 {
            if let [hi, lo, ..] = input
                && [*hi, *lo] != [0x0b, 0x77]
            {
                return Err(Ac3Error::SyncWord(u16::from_be_bytes([*hi, *lo])));
            }
            return Ok(None);
        }
        Ok(Some(
            Header::read(&mut ByteReader::from_slice(input))?.frame_size(),
        ))
    }
}

impl WireDecode for Ac3Frame {
    type Error = Ac3Error;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Ac3Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for Ac3Frame {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let (frame, ()) = Self::read_with(c, |c, header| {
            let frame_size = header.frame_size();
            // BSI has no byte count. Probe its extent with the same grammar on
            // a bounded prefix (two programmes, two time codes, up to 64 extra
            // octets). Even the smallest frame is 128 bytes. Keep the first bits
            // of the coded block that share the last BSI byte distinct from BSI.
            let mut prefix = [0u8; 80];
            let available = c.peek_up_to(&mut prefix);
            let mut probe = MsbBitReader::new(&prefix[..available]);
            let complete = BitStreamInfo::read(&mut probe, header.bsid).is_ok();
            let bsi_bits = probe.position_bits();
            let bsi_bytes = if complete {
                bsi_bits.div_ceil(8)
            } else {
                available
            };
            let audio_start_bits = bsi_bytes * 8 - bsi_bits;
            let bsi = c.msb_bits(f.bsi_bytes, bsi_bytes, |b| {
                let bsi = b.scope(f.bsi, |b| BitStreamInfo::read(b, header.bsid))?;
                if audio_start_bits != 0 {
                    b.u8_bits(f.audio_start, audio_start_bits as u32)?;
                }
                Ok::<_, Ac3Error>(bsi)
            })?;

            // Only a block decoder can locate the boundary between coded mantissas
            // and auxiliary fill. The auxiliary length and CRC fields can be located
            // from the end without decoding audio (clauses 4.4.4 and 4.4.5).
            let audio = c.bytes(f.audio_blocks_and_auxbits, frame_size - 6 - bsi_bytes - 4)?;
            let mut tail = [0u8; 2];
            c.peek_up_to(&mut tail);
            let auxdatal = c.msb_fields::<2, _, _, Ac3Error, _>(f.auxdata, |b| {
                let length = if tail[1] & 2 != 0 {
                    let available = audio_start_bits + audio.len() * 8;
                    Some(b.try_map_bits(f.auxdatal, 14, |n| {
                        let bits = n as u16;
                        if usize::from(bits) > available {
                            return Err(Ac3Error::InvalidAuxLength { bits, available });
                        }
                        Ok(bits)
                    })?)
                } else {
                    b.u16_bits(f.audio_end, 14)?;
                    None
                };
                b.bit(f.auxdatae)?;
                b.bit(f.crcrsv)?;
                Ok(length)
            })?;
            Ok((bsi, auxdatal, ()))
        })?;
        Ok(frame)
    }
}

impl Ac3Frame {
    /// Both inspection depths have exactly the same root and body envelope.
    /// The audio reader can expand the entire unaligned body, including BSI
    /// and auxiliary fill, without moving the adjacent header or CRC nodes.
    pub(crate) fn read_with<C: ByteCursor, T>(
        c: &mut C,
        read_body: impl FnOnce(&mut C::Sub, Header) -> Result<(BitStreamInfo, Option<u16>, T), Ac3Error>,
    ) -> Result<(Self, T), Ac3Error> {
        let f = Self::F;
        let header = c.scope(f.header, Header::read)?;
        // Preserve complete fields from short inputs for the diagnostic tree.
        let len = (header.frame_size() - 8).min(c.remaining());
        let (raw, (bsi, auxdatal, value)) =
            c.sub_bytes_with_raw(f.body, len, |body| read_body(body, header))?;
        let crc2 = c.u16_be(f.crc2)?;
        let config = header.config(&bsi)?;

        // Clause 6.10.1 rounds the 5/8 boundary in 16-bit words. The second
        // CRC field is readable only when the entire body was present.
        let words = header.frame_size() / 2;
        let (before, after) = raw.split_at(2 * (words / 2 + words / 8) - 6);
        let mut crc = crc16(0, &header.crc1.to_be_bytes());
        crc = crc16(
            crc,
            &[
                header.fscod << 6 | header.frmsizecod,
                header.bsid << 3 | header.bsmod,
            ],
        );
        let first = crc16(crc, before);
        let full = crc16(crc16(first, after), &crc2.to_be_bytes());
        c.computed(f.crc1_valid, || (SyntaxValue::Bool(first == 0), None));
        c.computed(f.crc2_valid, || (SyntaxValue::Bool(full == 0), None));
        Ok((
            Self {
                header,
                bsi,
                auxdatal,
                crc2,
                config,
                residues: [first, full],
            },
            value,
        ))
    }
}

/// MSB-first polynomial x^16 + x^15 + x^2 + 1.
fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    const TABLE: [u16; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < table.len() {
            let mut v = (i as u16) << 8;
            let mut n = 0;
            while n < 8 {
                v = (v << 1) ^ if v & 0x8000 != 0 { 0x8005 } else { 0 };
                n += 1;
            }
            table[i] = v;
            i += 1;
        }
        table
    };
    for &byte in data {
        crc = (crc << 8) ^ TABLE[usize::from((crc >> 8) as u8 ^ byte)];
    }
    crc
}
