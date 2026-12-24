use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{Ac3Error, SAMPLES_PER_FRAME};

// ETSI TS 102 366, tables 4.1, 4.3 and F.4.1, ordered by syntax index.
pub(crate) const SAMPLE_RATES: [u32; 3] = [48_000, 44_100, 32_000];
pub(crate) const FULL_BAND_CHANNELS: [u8; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
pub(crate) const KBPS: [u16; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// Only these fields affect window history and speaker ordering. Bit rates,
/// service flags and E-AC-3 block counts may change between sync frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DecoderConfig {
    pub fscod: u8,
    pub bsid: u8,
    pub acmod: u8,
    pub lfeon: bool,
}
impl DecoderConfig {
    pub const fn channels(self) -> u8 {
        FULL_BAND_CHANNELS[self.acmod as usize] + self.lfeon as u8
    }
}

/// The three-byte AC3SpecificBox body (Annex F.4), excluding the MP4 box header.
/// The raw channel mode distinguishes e.g. dual mono (0) and stereo (2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "ac3_specific_box")]
#[wire_scope(dac3)]
#[wire_transient(reserved)]
pub struct Ac3Config {
    fscod: u8,
    bsid: u8,
    bsmod: u8,
    acmod: u8,
    lfeon: bool,
    bit_rate_code: u8,
}

pub(crate) fn checked(field: &'static str, value: u8, max: u8) -> Result<u8, Ac3Error> {
    if value > max {
        return Err(Ac3Error::InvalidField { field, value, max });
    }
    Ok(value)
}

pub(crate) fn check_bsid(value: u8) -> Result<u8, Ac3Error> {
    if value > 8 {
        return Err(Ac3Error::UnsupportedBsid(value));
    }
    Ok(value)
}

impl Ac3Config {
    pub fn try_new(
        fscod: u8,
        bsid: u8,
        bsmod: u8,
        acmod: u8,
        lfeon: bool,
        bit_rate_code: u8,
    ) -> Result<Self, Ac3Error> {
        Ok(Self {
            fscod: checked("fscod", fscod, 2)?,
            bsid: check_bsid(bsid)?,
            bsmod: checked("bsmod", bsmod, 7)?,
            acmod: checked("acmod", acmod, 7)?,
            lfeon,
            bit_rate_code: checked("bit_rate_code", bit_rate_code, 18)?,
        })
    }

    pub const fn fscod(&self) -> u8 {
        self.fscod
    }
    pub const fn bsid(&self) -> u8 {
        self.bsid
    }
    pub const fn bsmod(&self) -> u8 {
        self.bsmod
    }
    pub const fn acmod(&self) -> u8 {
        self.acmod
    }
    pub const fn lfeon(&self) -> bool {
        self.lfeon
    }
    pub const fn bit_rate_code(&self) -> u8 {
        self.bit_rate_code
    }
    pub const fn sample_rate(&self) -> u32 {
        SAMPLE_RATES[self.fscod as usize]
    }
    pub const fn samples_per_frame(&self) -> u32 {
        SAMPLES_PER_FRAME
    }
    pub const fn channels(&self) -> u8 {
        self.decoder_config().channels()
    }

    /// Nominal rate in bits per second.
    pub const fn bit_rate(&self) -> u32 {
        KBPS[self.bit_rate_code as usize] as u32 * 1000
    }

    /// Service type and transport bitrate affect a muxer's declaration independently
    /// of the decoder's clock and speaker topology. Compare the entire record for dac3.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        self.decoder_config() == other.decoder_config()
    }

    pub(crate) const fn decoder_config(self) -> DecoderConfig {
        DecoderConfig {
            fscod: self.fscod,
            bsid: self.bsid,
            acmod: self.acmod,
            lfeon: self.lfeon,
        }
    }
}

impl WireInspect for Ac3Config {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        let f = Self::F;
        // A short input still exposes all complete leading fields.
        c.msb_bits(f.dac3, c.remaining().min(3), |b| {
            let fscod = b.try_map_bits(f.fscod, 2, |v| checked("fscod", v as u8, 2))?;
            let bsid = b.try_map_bits(f.bsid, 5, |v| check_bsid(v as u8))?;
            let bsmod = b.u8_bits(f.bsmod, 3)?;
            let acmod = b.u8_bits(f.acmod, 3)?;
            let lfeon = b.bit(f.lfeon)?;
            let bit_rate_code = b.try_map_bits(f.bit_rate_code, 5, |v| {
                checked("bit_rate_code", v as u8, 18)
            })?;
            b.try_map_bits(f.reserved, 5, |v| checked("reserved", v as u8, 0))?;
            Ok(Self {
                fscod,
                bsid,
                bsmod,
                acmod,
                lfeon,
                bit_rate_code,
            })
        })
    }
}

impl WireDecode for Ac3Config {
    type Error = Ac3Error;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Ac3Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Ac3Config {
    type Error = Ac3Error;
    fn encoded_size_hint(&self) -> usize {
        3
    }
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Ac3Error> {
        let record = (u32::from(self.fscod) << 22)
            | (u32::from(self.bsid) << 17)
            | (u32::from(self.bsmod) << 14)
            | (u32::from(self.acmod) << 11)
            | (u32::from(self.lfeon) << 10)
            | (u32::from(self.bit_rate_code) << 5);
        writer.write_u24_be(record)?;
        Ok(())
    }
}
