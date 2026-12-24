//! Annex E.1.2.2 mixing metadata. Even when no downmix is requested
//! the optional controls determine the start of the audio frame.
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::Eac3StreamType;
use crate::{Ac3Error, config::checked, trailer::remaining};

#[derive(WireSchema)]
#[wire_transient(dmixmod)]
#[wire_transient(ltrtcmixlev)]
#[wire_transient(lorocmixlev)]
#[wire_transient(ltrtsurmixlev)]
#[wire_transient(lorosurmixlev)]
#[wire_transient(lfemixlevcode)]
#[wire_transient(lfemixlevcod)]
#[wire_transient(pgmscle)]
#[wire_transient(pgmscl)]
#[wire_transient(pgmscl2e)]
#[wire_transient(pgmscl2)]
#[wire_transient(extpgmscle)]
#[wire_transient(extpgmscl)]
#[wire_transient(mixdef)]
#[wire_transient(premixcmpsel)]
#[wire_transient(drcsrc)]
#[wire_transient(premixcmpscl)]
#[wire_transient(mixdata)]
#[wire_transient(mixdeflen)]
#[wire_transient(mixdata2e)]
#[wire_transient(extpgmlscle)]
#[wire_transient(extpgmlscl)]
#[wire_transient(extpgmcscle)]
#[wire_transient(extpgmcscl)]
#[wire_transient(extpgmrscle)]
#[wire_transient(extpgmrscl)]
#[wire_transient(extpgmlsscle)]
#[wire_transient(extpgmlsscl)]
#[wire_transient(extpgmrsscle)]
#[wire_transient(extpgmrsscl)]
#[wire_transient(extpgmlfescle)]
#[wire_transient(extpgmlfescl)]
#[wire_transient(dmixscle)]
#[wire_transient(dmixscl)]
#[wire_transient(addche)]
#[wire_transient(extpgmaux1scle)]
#[wire_transient(extpgmaux1scl)]
#[wire_transient(extpgmaux2scle)]
#[wire_transient(extpgmaux2scl)]
#[wire_transient(mixdata3e)]
#[wire_transient(spchdat)]
#[wire_transient(addspchdate)]
#[wire_transient(spchdat1)]
#[wire_transient(spchan1att)]
#[wire_transient(addspchdat1e)]
#[wire_transient(spchdat2)]
#[wire_transient(spchan2att)]
#[wire_transient(mixdatafill)]
#[wire_transient(paninfoe)]
#[wire_transient(panmean)]
#[wire_transient(paninfo)]
#[wire_transient(frmmixcfginfoe)]
#[wire_transient(blkmixcfginfoe)]
#[wire_transient(blkmixcfginfo)]
#[wire_scope(pan)]
#[wire_scope(block)]
#[wire_scope(additional)]
struct Mixing;

fn optional(
    b: &mut impl BitCursor,
    flag: FieldSpec,
    data: FieldSpec,
    bits: u32,
) -> Result<(), Ac3Error> {
    if b.bit(flag)? {
        b.u8_bits(data, bits)?;
    }
    Ok(())
}

pub(super) fn metadata(
    b: &mut impl BitCursor,
    kind: Eac3StreamType,
    mode: u8,
    lfe: bool,
    blocks: u8,
) -> Result<(), Ac3Error> {
    let f = Mixing::F;
    if mode > 2 {
        b.u8_bits(f.dmixmod, 2)?;
        if mode % 2 == 1 {
            b.u8_bits(f.ltrtcmixlev, 3)?;
            b.u8_bits(f.lorocmixlev, 3)?;
        }
    }
    if mode >= 4 {
        b.u8_bits(f.ltrtsurmixlev, 3)?;
        b.u8_bits(f.lorosurmixlev, 3)?;
    }
    if lfe {
        optional(b, f.lfemixlevcode, f.lfemixlevcod, 5)?;
    }
    if kind != Eac3StreamType::Independent {
        return Ok(());
    }
    optional(b, f.pgmscle, f.pgmscl, 6)?;
    if mode == 0 {
        optional(b, f.pgmscl2e, f.pgmscl2, 6)?;
    }
    optional(b, f.extpgmscle, f.extpgmscl, 6)?;
    match b.u8_bits(f.mixdef, 2)? {
        1 => compression(b)?,
        2 => {
            b.u16_bits(f.mixdata, 12)?;
        }
        3 => controls(b)?,
        _ => {}
    }
    if mode < 2 {
        for index in 0..=u32::from(mode == 0) {
            b.scope_indexed(f.pan, index, |b| {
                if b.bit(f.paninfoe)? {
                    b.u8_bits(f.panmean, 8)?;
                    b.u8_bits(f.paninfo, 6)?;
                }
                Ok::<_, Ac3Error>(())
            })?;
        }
    }
    if b.bit(f.frmmixcfginfoe)? {
        for index in 0..blocks {
            b.scope_indexed(f.block, index.into(), |b| {
                if blocks == 1 || b.bit(f.blkmixcfginfoe)? {
                    b.u8_bits(f.blkmixcfginfo, 5)?;
                }
                Ok::<_, Ac3Error>(())
            })?;
        }
    }
    Ok(())
}

fn compression(b: &mut impl BitCursor) -> Result<(), Ac3Error> {
    let f = Mixing::F;
    b.bit(f.premixcmpsel)?;
    b.bit(f.drcsrc)?;
    b.u8_bits(f.premixcmpscl, 3)?;
    Ok(())
}

fn controls(b: &mut impl BitCursor) -> Result<(), Ac3Error> {
    let f = Mixing::F;
    let extent = (usize::from(b.u8_bits(f.mixdeflen, 5)?) + 2) * 8;
    let start = remaining(b);
    if b.bit(f.mixdata2e)? {
        compression(b)?;
        for (enabled, level) in [
            (f.extpgmlscle, f.extpgmlscl),
            (f.extpgmcscle, f.extpgmcscl),
            (f.extpgmrscle, f.extpgmrscl),
            (f.extpgmlsscle, f.extpgmlsscl),
            (f.extpgmrsscle, f.extpgmrsscl),
            (f.extpgmlfescle, f.extpgmlfescl),
            (f.dmixscle, f.dmixscl),
        ] {
            optional(b, enabled, level, 4)?;
        }
        if b.bit(f.addche)? {
            optional(b, f.extpgmaux1scle, f.extpgmaux1scl, 4)?;
            optional(b, f.extpgmaux2scle, f.extpgmaux2scl, 4)?;
        }
    }
    if b.bit(f.mixdata3e)? {
        b.u8_bits(f.spchdat, 5)?;
        if b.bit(f.addspchdate)? {
            b.u8_bits(f.spchdat1, 5)?;
            b.u8_bits(f.spchan1att, 2)?;
            if b.bit(f.addspchdat1e)? {
                b.u8_bits(f.spchdat2, 5)?;
                b.u8_bits(f.spchan2att, 3)?;
            }
        }
    }
    let used = start - remaining(b);
    let extra = extent.checked_sub(used).ok_or_else(|| {
        b.field_error(
            f.mixdeflen,
            Ac3Error::EnhancedExtent {
                field: "mixdeflen",
                value: extent,
            },
        )
    })?;
    for i in 0..extra / 8 {
        b.scope_indexed(f.additional, i as u32, |b| b.u8_bits(f.mixdata, 8))?;
    }
    if !extra.is_multiple_of(8) {
        b.try_map_bits(f.mixdatafill, (extra % 8) as u32, |v| {
            checked("mixdatafill", v as u8, 0)
        })?;
    }
    Ok(())
}
