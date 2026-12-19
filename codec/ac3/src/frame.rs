use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, MsbBitReader, StructSchema, SyntaxValue, WireDecode,
    WireFrame, WireInspect, WireSchema,
};

use crate::{
    Ac3Config, Ac3Error, BitStreamInfo,
    config::{KBPS, check_bsid, checked},
};

/// Syncinfo plus the first (fixed-width) byte of BSI. The bsid field is at
/// the same offset in E-AC-3, whose earlier size fields have a different layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire_transient(syncword, hex)]
#[wire_scope(codes)]
struct Header {
    #[wire(hex)]
    crc1: u16,
    fscod: u8,
    frmsizecod: u8,
    bsid: u8,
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

    /// ETSI TS 102 366 table 4.13. At 44.1 kHz the low bit selects the
    /// shorter/longer whole-word representation of a fractional frame size.
    fn frame_size(&self) -> usize {
        let kbps = usize::from(KBPS[usize::from(self.frmsizecod / 2)]);
        let words = match self.fscod {
            0 => kbps * 2,
            1 => kbps * 320 / 147 + usize::from(self.frmsizecod & 1),
            _ => kbps * 3,
        };
        words * 2
    }
}

/// A bounded AC-3 sync frame. Compressed audio blocks remain in the caller's
/// input. Integrity is available separately so damaged records stay inspectable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "ac3_syncframe")]
#[wire_scope(bsi_bytes)]
#[wire_transient(audio_start)]
#[wire_transient(audio_blocks_and_auxbits)]
#[wire_scope(auxdata)]
#[wire_transient(audio_end)]
#[wire_transient(auxdatae)]
#[wire_transient(crcrsv)]
#[wire_computed(crc1_valid)]
#[wire_computed(crc2_valid)]
pub struct Ac3Frame {
    header: Header,
    bsi: BitStreamInfo,
    auxdatal: Option<u16>,
    #[wire(hex)]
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
        let header = c.scope(f.header, Header::read)?;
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
        let config = Ac3Config::try_new(
            header.fscod,
            header.bsid,
            header.bsmod,
            bsi.acmod,
            bsi.lfeon,
            header.frmsizecod / 2,
        )?;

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
        let crc2 = c.u16_be(f.crc2)?;

        // CRC-1 is transmitted *before* the data it protects. The correct
        // check is a zero residue over the complete protected region. The
        // partition boundary is rounded in 16-bit words (clause 6.10.1).
        let words = frame_size / 2;
        let partition = 2 * (words / 2 + words / 8);
        // Even a maximal addbsi in the smallest frame must not make a
        // malformed input underflow at the partition boundary.
        let first_len = partition - 6;
        let (first_prefix, rest_prefix) = prefix[..bsi_bytes].split_at(bsi_bytes.min(first_len));
        let (first, rest) = audio.split_at(first_len - first_prefix.len());
        let mut crc = crc16(0, &header.crc1.to_be_bytes());
        crc = crc16(
            crc,
            &[
                header.fscod << 6 | header.frmsizecod,
                header.bsid << 3 | header.bsmod,
            ],
        );
        crc = crc16(crc, first_prefix);
        let first_residue = crc16(crc, first);
        let mut full_residue = crc16(first_residue, rest_prefix);
        for bytes in [rest, &tail, &crc2.to_be_bytes()] {
            full_residue = crc16(full_residue, bytes);
        }
        c.computed(f.crc1_valid, || {
            (SyntaxValue::Bool(first_residue == 0), None)
        });
        c.computed(f.crc2_valid, || {
            (SyntaxValue::Bool(full_residue == 0), None)
        });
        Ok(Self {
            header,
            bsi,
            auxdatal,
            crc2,
            config,
            residues: [first_residue, full_residue],
        })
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
