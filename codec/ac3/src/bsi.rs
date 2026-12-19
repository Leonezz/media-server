use wire_codec::{BitCursor, WireSchema};

use crate::Ac3Error;

/// Programme-dependent metadata. Dual mono has two independent programmes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire_transient(compre)]
#[wire_transient(langcode)]
#[wire_transient(audprodie)]
pub struct ProgramInfo {
    /// Raw five-bit dialogue normalization code. Zero is interpreted as 31.
    pub dialnorm: u8,
    pub compr: Option<u8>,
    pub langcod: Option<u8>,
    pub mixlevel: Option<u8>,
    pub roomtyp: Option<u8>,
}

impl ProgramInfo {
    fn read<B: BitCursor>(b: &mut B) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let dialnorm = b.u8_bits(f.dialnorm, 5)?;
        let compr = b
            .bit(f.compre)?
            .then(|| b.u8_bits(f.compr, 8))
            .transpose()?;
        let langcod = b
            .bit(f.langcode)?
            .then(|| b.u8_bits(f.langcod, 8))
            .transpose()?;
        let (mixlevel, roomtyp) = if b.bit(f.audprodie)? {
            (
                Some(b.u8_bits(f.mixlevel, 5)?),
                Some(b.u8_bits(f.roomtyp, 2)?),
            )
        } else {
            (None, None)
        };
        Ok(Self {
            dialnorm,
            compr,
            langcod,
            mixlevel,
            roomtyp,
        })
    }
}

/// AC-3 BSI following the fixed-length bitstream id and service mode.
/// Optional encodings are retained as raw codes, including reserved mix levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire_scope(program)]
#[wire_transient(copyrightb)]
#[wire_transient(origbs)]
#[wire_transient(timecod1e)]
#[wire_transient(timecod1)]
#[wire_transient(timecod2e)]
#[wire_transient(timecod2)]
#[wire_transient(xbsi1e)]
#[wire_transient(dmixmod)]
#[wire_transient(ltrtcmixlev)]
#[wire_transient(ltrtsurmixlev)]
#[wire_transient(lorocmixlev)]
#[wire_transient(lorosurmixlev)]
#[wire_transient(xbsi2e)]
#[wire_transient(dsurexmod)]
#[wire_transient(dheadphonmod)]
#[wire_transient(adconvtyp)]
#[wire_transient(xbsi2)]
#[wire_transient(encinfo)]
#[wire_transient(addbsie)]
#[wire_transient(addbsil)]
#[wire_scope(addbsi)]
#[wire_transient(octet)]
pub struct BitStreamInfo {
    pub acmod: u8,
    pub cmixlev: Option<u8>,
    pub surmixlev: Option<u8>,
    pub dsurmod: Option<u8>,
    pub lfeon: bool,
    #[wire(skip)]
    pub primary: ProgramInfo,
    #[wire(skip)]
    pub secondary: Option<ProgramInfo>,
}

impl BitStreamInfo {
    pub(crate) fn read<B: BitCursor>(b: &mut B, bsid: u8) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let acmod = b.u8_bits(f.acmod, 3)?;
        let cmixlev = matches!(acmod, 3 | 5 | 7)
            .then(|| b.u8_bits(f.cmixlev, 2))
            .transpose()?;
        let surmixlev = (acmod >= 4)
            .then(|| b.u8_bits(f.surmixlev, 2))
            .transpose()?;
        let dsurmod = (acmod == 2).then(|| b.u8_bits(f.dsurmod, 2)).transpose()?;
        let lfeon = b.bit(f.lfeon)?;
        let primary = b.scope_indexed(f.program, 0, ProgramInfo::read)?;
        let secondary = (acmod == 0)
            .then(|| b.scope_indexed(f.program, 1, ProgramInfo::read))
            .transpose()?;
        b.bit(f.copyrightb)?;
        b.bit(f.origbs)?;
        if bsid == 6 {
            // Annex D replaces the two time codes by two 14-bit metadata groups.
            if b.bit(f.xbsi1e)? {
                b.u8_bits(f.dmixmod, 2)?;
                b.u8_bits(f.ltrtcmixlev, 3)?;
                b.u8_bits(f.ltrtsurmixlev, 3)?;
                b.u8_bits(f.lorocmixlev, 3)?;
                b.u8_bits(f.lorosurmixlev, 3)?;
            }
            if b.bit(f.xbsi2e)? {
                b.u8_bits(f.dsurexmod, 2)?;
                b.u8_bits(f.dheadphonmod, 2)?;
                b.bit(f.adconvtyp)?;
                b.u8_bits(f.xbsi2, 8)?;
                b.bit(f.encinfo)?;
            }
        } else {
            if b.bit(f.timecod1e)? {
                b.u16_bits(f.timecod1, 14)?;
            }
            if b.bit(f.timecod2e)? {
                b.u16_bits(f.timecod2, 14)?;
            }
        }
        if b.bit(f.addbsie)? {
            let last = b.u8_bits(f.addbsil, 6)?;
            for idx in 0..=last {
                b.scope_indexed(f.addbsi, u32::from(idx), |b| b.u8_bits(f.octet, 8))?;
            }
        }
        Ok(Self {
            acmod,
            cmixlev,
            surmixlev,
            dsurmod,
            lfeon,
            primary,
            secondary,
        })
    }
}
