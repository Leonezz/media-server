//! Annex E.1.2.2 mixing metadata. Even when no downmix is requested
//! the optional controls determine the start of the audio frame.
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::Eac3StreamType;
use crate::{Ac3Error, config::checked, trailer::remaining};

#[derive(WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.2", semantics = "Annex E.1.3.1", semantics = "Annex E.2.10")]
#[wire_transient(
    dmixmod,
    semantics = "Annex D.1",
    doc = "Preferred mode for reducing the programme to a stereo pair."
)]
#[wire_transient(
    ltrtcmixlev,
    semantics = "Annex D.1",
    doc = "Centre channel gain for a matrix-compatible Lt/Rt downmix."
)]
#[wire_transient(
    lorocmixlev,
    semantics = "Annex D.1",
    doc = "Centre channel gain for a conventional Lo/Ro downmix."
)]
#[wire_transient(
    ltrtsurmixlev,
    semantics = "Annex D.1",
    doc = "Surround channel gain for a matrix-compatible Lt/Rt downmix."
)]
#[wire_transient(
    lorosurmixlev,
    semantics = "Annex D.1",
    doc = "Surround channel gain for a conventional Lo/Ro downmix."
)]
#[wire_transient(
    lfemixlevcode,
    semantics = "Annex E.1.3.1.10",
    doc = "Indicates that a low-frequency effects mixing level follows."
)]
#[wire_transient(
    lfemixlevcod,
    semantics = "Annex E.1.3.1.11",
    doc = "Level at which to include the low-frequency effects channel in a downmix."
)]
#[wire_transient(
    pgmscle,
    semantics = "Annex E.1.3.1.12",
    doc = "Signals a scale factor for the programme or first mono channel."
)]
#[wire_transient(
    pgmscl,
    semantics = "Annex E.1.3.1.13",
    doc = "Programme gain used during decoding, with zero indicating mute."
)]
#[wire_transient(
    pgmscl2e,
    semantics = "Annex E.1.3.1.14",
    doc = "Signals a scale factor for the second dual-mono programme."
)]
#[wire_transient(
    pgmscl2,
    semantics = "Annex E.1.3.1.15",
    doc = "Gain applied to the second dual-mono programme."
)]
#[wire_transient(
    extpgmscle,
    semantics = "Annex E.1.3.1.16",
    doc = "Indicates a scale factor for the external programme."
)]
#[wire_transient(
    extpgmscl,
    semantics = "Annex E.1.3.1.17",
    doc = "Overall gain applied to the external programme before mixing."
)]
#[wire_transient(
    mixdef,
    semantics = "Annex E.1.3.1.18",
    doc = "Selects the layout and size of the programme mixing control data."
)]
#[wire_transient(
    premixcmpsel,
    semantics = "Annex E.1.3.1.19",
    doc = "Selects the dynamic range or compression gain word for premix compression."
)]
#[wire_transient(
    drcsrc,
    semantics = "Annex E.1.3.1.20",
    doc = "Identifies the programme supplying dynamic range control for the mixed output."
)]
#[wire_transient(
    premixcmpscl,
    semantics = "Annex E.1.3.1.21",
    doc = "Scale applied to the selected compression word before mixing."
)]
#[wire_transient(
    mixdata,
    semantics = "Annex E.1.3.1.23",
    doc = "Mixing parameter data carried within the extent selected by the mix definition."
)]
#[wire_transient(
    mixdeflen,
    semantics = "Annex E.1.3.1.22",
    doc = "Size of the variable-length mixing parameter field in bytes minus two."
)]
#[wire_transient(
    mixdata2e,
    semantics = "Annex E.1.3.1.24",
    doc = "Signals individual channel scaling and premix compression controls."
)]
#[wire_transient(
    extpgmlscle,
    semantics = "Annex E.1.3.1.25",
    doc = "Indicates an individual gain for the left channel of the external programme."
)]
#[wire_transient(
    extpgmlscl,
    semantics = "Annex E.1.3.1.26",
    doc = "Scale factor applied to the external programme's left channel before mixing."
)]
#[wire_transient(
    extpgmcscle,
    semantics = "Annex E.1.3.1.27",
    doc = "Indicates an individual gain for the centre channel of the external programme."
)]
#[wire_transient(
    extpgmcscl,
    semantics = "Annex E.1.3.1.28",
    doc = "Scale factor applied to the external programme's centre channel before mixing."
)]
#[wire_transient(
    extpgmrscle,
    semantics = "Annex E.1.3.1.29",
    doc = "Indicates an individual gain for the right channel of the external programme."
)]
#[wire_transient(
    extpgmrscl,
    semantics = "Annex E.1.3.1.30",
    doc = "Scale factor applied to the external programme's right channel before mixing."
)]
#[wire_transient(
    extpgmlsscle,
    semantics = "Annex E.1.3.1.31",
    doc = "Indicates an individual gain for the left surround channel of the external programme."
)]
#[wire_transient(
    extpgmlsscl,
    semantics = "Annex E.1.3.1.32",
    doc = "Scale factor applied to the external programme's left surround channel before mixing."
)]
#[wire_transient(
    extpgmrsscle,
    semantics = "Annex E.1.3.1.33",
    doc = "Indicates an individual gain for the right surround channel of the external programme."
)]
#[wire_transient(
    extpgmrsscl,
    semantics = "Annex E.1.3.1.34",
    doc = "Scale factor applied to the external programme's right surround channel before mixing."
)]
#[wire_transient(
    extpgmlfescle,
    semantics = "Annex E.1.3.1.35",
    doc = "Indicates an individual gain for the low-frequency effects channel of the external programme."
)]
#[wire_transient(
    extpgmlfescl,
    semantics = "Annex E.1.3.1.36",
    doc = "Scale factor applied to the external programme's low-frequency effects channel before mixing."
)]
#[wire_transient(
    dmixscle,
    semantics = "Annex E.1.3.1.37",
    doc = "Indicates a scale factor for an external programme already downmixed to stereo."
)]
#[wire_transient(
    dmixscl,
    semantics = "Annex E.1.3.1.38",
    doc = "Gain applied to the stereo downmix of the external programme."
)]
#[wire_transient(
    addche,
    semantics = "Annex E.1.3.1.39",
    doc = "Signals scaling information for additional external programme channels."
)]
#[wire_transient(
    extpgmaux1scle,
    semantics = "Annex E.1.3.1.40",
    doc = "Indicates an individual gain for the first auxiliary channel of the external programme."
)]
#[wire_transient(
    extpgmaux1scl,
    semantics = "Annex E.1.3.1.41",
    doc = "Scale factor applied to the external programme's first auxiliary channel before mixing."
)]
#[wire_transient(
    extpgmaux2scle,
    semantics = "Annex E.1.3.1.42",
    doc = "Indicates an individual gain for the second auxiliary channel of the external programme."
)]
#[wire_transient(
    extpgmaux2scl,
    semantics = "Annex E.1.3.1.43",
    doc = "Scale factor applied to the external programme's second auxiliary channel before mixing."
)]
#[wire_transient(
    mixdata3e,
    semantics = "Annex E.1.3.1.44",
    doc = "Signals the presence of speech enhancement parameters."
)]
#[wire_transient(
    spchdat,
    semantics = "Annex E.1.3.1.45",
    doc = "Enhancement parameters for the first speech channel or channel pair."
)]
#[wire_transient(
    addspchdate,
    semantics = "Annex E.1.3.1.46",
    doc = "Signals further speech enhancement settings."
)]
#[wire_transient(
    spchdat1,
    semantics = "Annex E.1.3.1.47",
    doc = "Enhancement parameters for the second speech channel or channel pair."
)]
#[wire_transient(
    spchan1att,
    semantics = "Annex E.1.3.1.48",
    doc = "Identifies speech channels and attenuation of the other channels."
)]
#[wire_transient(
    addspchdat1e,
    semantics = "Annex E.1.3.1.49",
    doc = "Signals a further set of speech channel parameters."
)]
#[wire_transient(
    spchdat2,
    semantics = "Annex E.1.3.1.50",
    doc = "Enhancement parameters for the third speech channel or channel pair."
)]
#[wire_transient(
    spchan2att,
    semantics = "Annex E.1.3.1.51",
    doc = "Selects additional speech channels and attenuation of other channels."
)]
#[wire_transient(
    mixdatafill,
    semantics = "Annex E.1.3.1.52",
    doc = "Zero bits rounding the mixing parameter field up to an integral number of bytes."
)]
#[wire_transient(
    paninfoe,
    semantics = "Annex E.1.3.1.53",
    semantics = "Annex E.1.3.1.56",
    doc = "Indicates a panning direction for the indexed mono programme."
)]
#[wire_transient(
    panmean,
    semantics = "Annex E.1.3.1.54",
    semantics = "Annex E.1.3.1.57",
    doc = "Index of the mean angle of the mono source relative to the centre position."
)]
#[wire_transient(
    paninfo,
    semantics = "Annex E.1.3.1.55",
    semantics = "Annex E.1.3.1.58",
    doc = "Six reserved bits following the mono panning direction."
)]
#[wire_transient(
    frmmixcfginfoe,
    semantics = "Annex E.1.3.1.59",
    doc = "Signals mixing configuration information for the audio blocks of the frame."
)]
#[wire_transient(
    blkmixcfginfoe,
    semantics = "Annex E.1.3.1.60",
    doc = "Indicates that the indexed block carries mixing configuration information."
)]
#[wire_transient(
    blkmixcfginfo,
    semantics = "Annex E.1.3.1.61",
    doc = "Mixing configuration for the designated audio block."
)]
#[wire_scope(pan, doc = "Panning metadata for one mono programme.")]
#[wire_scope(block, doc = "Mixing configuration controls for one audio block.")]
#[wire_scope(
    additional,
    doc = "One additional byte within the declared mixing parameter field."
)]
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
