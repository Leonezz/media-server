//! Annex E.1.2.2, including the independent, dependent and converted
//! stream branches. Both indexing and decoding use this grammar.
use wire_codec::{BitCursor, WireSchema};

use super::{Eac3StreamType, bitstream_id, mixing};
use crate::{
    Ac3Error,
    config::{FULL_BAND_CHANNELS, SAMPLE_RATES, checked},
};

const BLOCK_COUNTS: [u8; 4] = [1, 2, 3, 6];

pub(super) struct Coding {
    fscod: u8,
    numblkscod: u8,
    acmod: u8,
    lfeon: bool,
    bsid: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire_transient(compre)]
#[wire_transient(compr2e)]
#[wire_transient(chanmape)]
#[wire_transient(mixmdate)]
#[wire_transient(infomdate)]
#[wire_transient(copyrightb)]
#[wire_transient(origbs)]
#[wire_transient(dsurmod)]
#[wire_transient(dheadphonmod)]
#[wire_transient(dsurexmod)]
#[wire_transient(audprodie)]
#[wire_transient(mixlevel)]
#[wire_transient(roomtyp)]
#[wire_transient(adconvtyp)]
#[wire_transient(sourcefscod)]
#[wire_transient(blkid)]
#[wire_transient(frmsizecod)]
#[wire_transient(addbsie)]
#[wire_transient(addbsil)]
#[wire_transient(reserved)]
#[wire_transient(flag_ec3_extension_type_a)]
#[wire_transient(addbsi_byte)]
#[wire_scope(mixing)]
#[wire_scope(production)]
#[wire_scope(addbsi)]
#[wire_scope(extra)]
pub struct EnhancedBitStreamInfo {
    fscod: u8,
    numblkscod: u8,
    acmod: u8,
    pub lfeon: bool,
    pub bsid: u8,
    pub dialnorm: u8,
    pub compr: Option<u8>,
    pub dialnorm2: Option<u8>,
    pub compr2: Option<u8>,
    pub chanmap: Option<u16>,
    pub bsmod: Option<u8>,
    pub convsync: Option<bool>,
    pub complexity_index_type_a: Option<u8>,
}

impl EnhancedBitStreamInfo {
    /// Compare the fields that select synthesis history and speaker order.
    /// Short sync frames of different lengths may belong to the same run.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        self.decoder_config() == other.decoder_config()
    }
    pub(crate) fn decoder_config(&self) -> crate::config::DecoderConfig {
        crate::config::DecoderConfig {
            fscod: self.fscod,
            bsid: self.bsid,
            acmod: self.acmod,
            lfeon: self.lfeon,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        SAMPLE_RATES[self.fscod as usize]
    }
    pub fn blocks(&self) -> u8 {
        BLOCK_COUNTS[self.numblkscod as usize]
    }
    pub fn acmod(&self) -> u8 {
        self.acmod
    }
    pub fn channels(&self) -> u8 {
        FULL_BAND_CHANNELS[self.acmod as usize] + u8::from(self.lfeon)
    }

    pub(super) fn coding(b: &mut impl BitCursor) -> Result<Coding, Ac3Error> {
        let f = Self::F;
        Ok(Coding {
            fscod: b.try_map_bits(f.fscod, 2, |v| checked("fscod", v as u8, 2))?,
            numblkscod: b.u8_bits(f.numblkscod, 2)?,
            acmod: b.u8_bits(f.acmod, 3)?,
            lfeon: b.bit(f.lfeon)?,
            bsid: b.try_map_bits(f.bsid, 5, bitstream_id)?,
        })
    }

    pub(super) fn read(b: &mut impl BitCursor, kind: Eac3StreamType) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let Coding {
            fscod,
            numblkscod,
            acmod,
            lfeon,
            bsid,
        } = Self::coding(b)?;
        let dialnorm = b.u8_bits(f.dialnorm, 5)?;
        let compr = b
            .bit(f.compre)?
            .then(|| b.u8_bits(f.compr, 8))
            .transpose()?;
        let (dialnorm2, compr2) = if acmod == 0 {
            (
                Some(b.u8_bits(f.dialnorm2, 5)?),
                b.bit(f.compr2e)?
                    .then(|| b.u8_bits(f.compr2, 8))
                    .transpose()?,
            )
        } else {
            (None, None)
        };
        let chanmap = if kind == Eac3StreamType::Dependent && b.bit(f.chanmape)? {
            let expected = FULL_BAND_CHANNELS[acmod as usize] + u8::from(lfeon);
            Some(b.try_map_bits(f.chanmap, 16, |v| {
                let map = v as u16;
                // Table E.1.4. Lc/Rc, Lrs/Rrs, Lsd/Rsd, Lw/Rw, Vhl/Vhr
                // and Lts/Rts each occupy one bit but identify two channels.
                const PAIRS: u16 = 0x0674;
                let actual = (map.count_ones() + (map & PAIRS).count_ones()) as u8;
                if actual == expected {
                    Ok(map)
                } else {
                    Err(Ac3Error::ChannelMap {
                        map,
                        actual,
                        expected,
                    })
                }
            })?)
        } else {
            None
        };
        if b.bit(f.mixmdate)? {
            b.scope(f.mixing, |b| {
                mixing::metadata(b, kind, acmod, lfeon, BLOCK_COUNTS[numblkscod as usize])
            })?;
        }
        let bsmod = if b.bit(f.infomdate)? {
            let mode = b.u8_bits(f.bsmod, 3)?;
            b.bit(f.copyrightb)?;
            b.bit(f.origbs)?;
            if acmod == 2 {
                b.u8_bits(f.dsurmod, 2)?;
                b.u8_bits(f.dheadphonmod, 2)?;
            }
            if acmod >= 6 {
                b.u8_bits(f.dsurexmod, 2)?;
            }
            for i in 0..=u32::from(acmod == 0) {
                b.scope_indexed(f.production, i, |b| {
                    if b.bit(f.audprodie)? {
                        b.u8_bits(f.mixlevel, 5)?;
                        b.u8_bits(f.roomtyp, 2)?;
                        b.bit(f.adconvtyp)?;
                    }
                    Ok::<_, Ac3Error>(())
                })?;
            }
            b.bit(f.sourcefscod)?;
            Some(mode)
        } else {
            None
        };
        let convsync = if kind == Eac3StreamType::Independent && numblkscod != 3 {
            Some(b.bit(f.convsync)?)
        } else {
            None
        };
        if kind == Eac3StreamType::Converted && (numblkscod == 3 || b.bit(f.blkid)?) {
            b.try_map_bits(f.frmsizecod, 6, |v| checked("frmsizecod", v as u8, 37))?;
        }
        let complexity_index_type_a = if b.bit(f.addbsie)? {
            b.scope(f.addbsi, Self::additional)?
        } else {
            None
        };
        Ok(Self {
            fscod,
            numblkscod,
            acmod,
            lfeon,
            bsid,
            dialnorm,
            compr,
            dialnorm2,
            compr2,
            chanmap,
            bsmod,
            convsync,
            complexity_index_type_a,
        })
    }

    fn additional(b: &mut impl BitCursor) -> Result<Option<u8>, Ac3Error> {
        // TS 103 420 §8.3 assigns the first two bytes when type A is
        // signalled. Other bytes remain part of the original extension.
        let f = Self::F;
        let size = usize::from(b.u8_bits(f.addbsil, 6)?) + 1;
        let mut consumed = 0;
        let mut complexity = None;
        if size >= 2 {
            b.u8_bits(f.reserved, 7)?;
            let present = b.bit(f.flag_ec3_extension_type_a)?;
            consumed += 1;
            if present {
                complexity = Some(b.try_map_bits(f.complexity_index_type_a, 8, |v| {
                    checked("complexity_index_type_a", v as u8, 16)
                })?);
                consumed += 1;
            }
        }
        for i in consumed..size {
            b.scope_indexed(f.extra, i as u32, |b| b.u8_bits(f.addbsi_byte, 8))?;
        }
        Ok(complexity)
    }
}
