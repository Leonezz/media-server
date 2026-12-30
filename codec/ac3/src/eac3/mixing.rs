//! Annex E.1.2.2 mixing metadata. Even when no downmix is requested
//! the optional controls determine the start of the audio frame.
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::Eac3StreamType;
use crate::{
    Ac3Error,
    config::{AudioCodingMode, checked},
    trailer::remaining,
};

wire_codec::value_table! {
    ProgrammeScale, "eac3.programme_scale", media_standards::ETSI_TS_102_366_V141, "Annex E.1.3.1.13",
    [
        (Exact(0), Assigned, "Mute", "Silence this programme."),
        (Range(1, 63), Assigned, "Programme gain", "Gain in dB is the raw value minus 51, from -50 to +12 dB."),
    ]
}

wire_codec::value_table! {
    MixDefinition, "eac3.mixdef", media_standards::ETSI_TS_102_366_V141, "Table E.1.5",
    [
        (Exact(0), Assigned, "No mix data", "No additional controls follow."),
        (Exact(1), Assigned, "Premix controls", "Five bits select premix compression and dynamic range control."),
        (Exact(2), Assigned, "Reserved data", "Twelve reserved bits follow."),
        (Exact(3), Assigned, "Variable controls", "The mixdeflen field selects a payload of 2 through 33 bytes."),
    ]
}

// The V1.4.1 table skips binary 110. Leave it unresolved.
wire_codec::value_table! {
    PremixScale, "eac3.premixcmpscl", media_standards::ETSI_TS_102_366_V141, "Table E.1.6",
    [
        (Exact(0), Assigned, "0%", "Disable premix compression."),
        (Exact(1), Assigned, "16.7%", "Apply one sixth of the selected compression."),
        (Exact(2), Assigned, "33.3%", "Apply one third of the selected compression."),
        (Exact(3), Assigned, "50%", "Apply half of the selected compression."),
        (Exact(4), Assigned, "66.7%", "Apply two thirds of the selected compression."),
        (Exact(5), Assigned, "83.3%", "Apply five sixths of the selected compression."),
        (Exact(7), Assigned, "100%", "Apply the full selected compression."),
    ]
}

wire_codec::value_table! {
    ExternalChannelScale, "eac3.external_channel_scale", media_standards::ETSI_TS_102_366_V141, "Table E.1.7",
    [
        (Exact(0), Assigned, "-1 dB", "Add this attenuation to the external programme gain."),
        (Exact(1), Assigned, "-2 dB", "Add this attenuation to the external programme gain."),
        (Exact(2), Assigned, "-3 dB", "Add this attenuation to the external programme gain."),
        (Exact(3), Assigned, "-4 dB", "Add this attenuation to the external programme gain."),
        (Exact(4), Assigned, "-5 dB", "Add this attenuation to the external programme gain."),
        (Exact(5), Assigned, "-6 dB", "Add this attenuation to the external programme gain."),
        (Exact(6), Assigned, "-8 dB", "Add this attenuation to the external programme gain."),
        (Exact(7), Assigned, "-10 dB", "Add this attenuation to the external programme gain."),
        (Exact(8), Assigned, "-12 dB", "Add this attenuation to the external programme gain."),
        (Exact(9), Assigned, "-14 dB", "Add this attenuation to the external programme gain."),
        (Exact(10), Assigned, "-16 dB", "Add this attenuation to the external programme gain."),
        (Exact(11), Assigned, "-19 dB", "Add this attenuation to the external programme gain."),
        (Exact(12), Assigned, "-22 dB", "Add this attenuation to the external programme gain."),
        (Exact(13), Assigned, "-25 dB", "Add this attenuation to the external programme gain."),
        (Exact(14), Assigned, "-28 dB", "Add this attenuation to the external programme gain."),
        (Exact(15), Assigned, "Mute", "Silence the selected external channel or downmix."),
    ]
}

wire_codec::value_table! {
    PanDirection, "eac3.panmean", media_standards::ETSI_TS_102_366_V141, "Annex E.1.3.1.54",
    [
        (Range(0, 239), Assigned, "Clockwise angle", "Multiply by 1.5 degrees clockwise from the centre speaker."),
        (Range(240, 255), Reserved, "Reserved", "No panning angle is assigned."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.2", semantics = "Annex E.1.3.1", semantics = "Annex E.2.10")]
#[wire_transient(
    dmixmod,
    values = crate::bsi::DownmixMode,
    semantics = "Annex D.1",
    doc = "Preferred mode for reducing the programme to a stereo pair."
)]
#[wire_transient(
    ltrtcmixlev,
    values = crate::bsi::ExtendedCentreLevel,
    semantics = "Annex D.1",
    doc = "Centre channel gain for a matrix-compatible Lt/Rt downmix."
)]
#[wire_transient(
    lorocmixlev,
    values = crate::bsi::ExtendedCentreLevel,
    table = "Table D.1.4",
    semantics = "Annex D.1",
    doc = "Centre channel gain for a conventional Lo/Ro downmix."
)]
#[wire_transient(
    ltrtsurmixlev,
    values = crate::bsi::ExtendedSurroundLevel,
    semantics = "Annex D.1",
    doc = "Surround channel gain for a matrix-compatible Lt/Rt downmix."
)]
#[wire_transient(
    lorosurmixlev,
    values = crate::bsi::ExtendedSurroundLevel,
    table = "Table D.1.5",
    semantics = "Annex D.1",
    doc = "Surround channel gain for a conventional Lo/Ro downmix."
)]
#[wire_transient(
    lfemixlevcode,
    domain = Flag,
    semantics = "Annex E.1.3.1.10",
    doc = "Indicates that a low-frequency effects mixing level follows."
)]
#[wire_transient(
    lfemixlevcod,
    domain = Numeric,
    semantics = "Annex E.1.3.1.11",
    doc = "Downmix LFE gain in dB is 10 minus this value."
)]
#[wire_transient(
    pgmscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.12",
    doc = "Signals a scale factor for the programme or first mono channel."
)]
#[wire_transient(
    pgmscl,
    values = ProgrammeScale,
    semantics = "Annex E.1.3.1.13",
    doc = "Programme gain used during decoding, with zero indicating mute."
)]
#[wire_transient(
    pgmscl2e,
    domain = Flag,
    semantics = "Annex E.1.3.1.14",
    doc = "Signals a scale factor for the second dual-mono programme."
)]
#[wire_transient(
    pgmscl2,
    values = ProgrammeScale,
    semantics = "Annex E.1.3.1.15",
    doc = "Gain applied to the second dual-mono programme."
)]
#[wire_transient(
    extpgmscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.16",
    doc = "Indicates a scale factor for the external programme."
)]
#[wire_transient(
    extpgmscl,
    values = ProgrammeScale,
    semantics = "Annex E.1.3.1.17",
    doc = "Overall gain applied to the external programme before mixing."
)]
#[wire_transient(
    mixdef,
    values = MixDefinition,
    semantics = "Annex E.1.3.1.18",
    doc = "Selects the layout and size of the programme mixing control data."
)]
#[wire_transient(
    premixcmpsel,
    domain = Flag,
    semantics = "Annex E.1.3.1.19",
    doc = "Use compr for premix compression when set, dynrng when clear."
)]
#[wire_transient(
    drcsrc,
    domain = Flag,
    semantics = "Annex E.1.3.1.20",
    doc = "Use dynamic range control from this substream when set, from the external programme when clear."
)]
#[wire_transient(
    premixcmpscl,
    values = PremixScale,
    semantics = "Annex E.1.3.1.21",
    doc = "Scale applied to the selected compression word before mixing."
)]
#[wire_transient(
    mixdata,
    domain = Reserved,
    semantics = "Annex E.1.3.1.23",
    doc = "Reserved twelve bits for mixdef 2 or remaining whole octets after the mixdef 3 controls."
)]
#[wire_transient(
    mixdeflen,
    domain = Numeric,
    semantics = "Annex E.1.3.1.22",
    doc = "Size of the variable-length mixing parameter field in bytes minus two."
)]
#[wire_transient(
    mixdata2e,
    domain = Flag,
    semantics = "Annex E.1.3.1.24",
    doc = "Signals individual channel scaling and premix compression controls."
)]
#[wire_transient(
    extpgmlscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.25",
    doc = "Indicates an individual gain for the left channel of the external programme."
)]
#[wire_transient(
    extpgmlscl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.26",
    doc = "Scale factor applied to the external programme's left channel before mixing."
)]
#[wire_transient(
    extpgmcscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.27",
    doc = "Indicates an individual gain for the centre channel of the external programme."
)]
#[wire_transient(
    extpgmcscl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.28",
    doc = "Scale factor applied to the external programme's centre channel before mixing."
)]
#[wire_transient(
    extpgmrscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.29",
    doc = "Indicates an individual gain for the right channel of the external programme."
)]
#[wire_transient(
    extpgmrscl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.30",
    doc = "Scale factor applied to the external programme's right channel before mixing."
)]
#[wire_transient(
    extpgmlsscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.31",
    doc = "Indicates an individual gain for the left surround channel of the external programme."
)]
#[wire_transient(
    extpgmlsscl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.32",
    doc = "Scale factor applied to the external programme's left surround channel before mixing."
)]
#[wire_transient(
    extpgmrsscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.33",
    doc = "Indicates an individual gain for the right surround channel of the external programme."
)]
#[wire_transient(
    extpgmrsscl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.34",
    doc = "Scale factor applied to the external programme's right surround channel before mixing."
)]
#[wire_transient(
    extpgmlfescle,
    domain = Flag,
    semantics = "Annex E.1.3.1.35",
    doc = "Indicates an individual gain for the low-frequency effects channel of the external programme."
)]
#[wire_transient(
    extpgmlfescl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.36",
    doc = "Scale factor applied to the external programme's low-frequency effects channel before mixing."
)]
#[wire_transient(
    dmixscle,
    domain = Flag,
    semantics = "Annex E.1.3.1.37",
    doc = "Indicates a scale factor for an external programme already downmixed to stereo."
)]
#[wire_transient(
    dmixscl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.38",
    doc = "Gain applied to the stereo downmix of the external programme."
)]
#[wire_transient(
    addche,
    domain = Flag,
    semantics = "Annex E.1.3.1.39",
    doc = "Signals scaling information for additional external programme channels."
)]
#[wire_transient(
    extpgmaux1scle,
    domain = Flag,
    semantics = "Annex E.1.3.1.40",
    doc = "Indicates an individual gain for the first auxiliary channel of the external programme."
)]
#[wire_transient(
    extpgmaux1scl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.41",
    doc = "Scale factor applied to the external programme's first auxiliary channel before mixing."
)]
#[wire_transient(
    extpgmaux2scle,
    domain = Flag,
    semantics = "Annex E.1.3.1.42",
    doc = "Indicates an individual gain for the second auxiliary channel of the external programme."
)]
#[wire_transient(
    extpgmaux2scl,
    values = ExternalChannelScale,
    semantics = "Annex E.1.3.1.43",
    doc = "Scale factor applied to the external programme's second auxiliary channel before mixing."
)]
#[wire_transient(
    mixdata3e,
    domain = Flag,
    semantics = "Annex E.1.3.1.44",
    doc = "Signals the presence of speech enhancement parameters."
)]
#[wire_transient(
    spchdat,
    domain = Numeric,
    semantics = "Annex E.1.3.1.45",
    doc = "Speech dominance parameter for the first channel or pair. This edition defines no scale."
)]
#[wire_transient(
    addspchdate,
    domain = Flag,
    semantics = "Annex E.1.3.1.46",
    doc = "Signals further speech enhancement settings."
)]
#[wire_transient(
    spchdat1,
    domain = Numeric,
    semantics = "Annex E.1.3.1.47",
    doc = "Speech dominance parameter for the second channel or pair. This edition defines no scale."
)]
#[wire_transient(
    spchan1att,
    domain = Contextual,
    semantics = "Annex E.1.3.1.48",
    doc = "Speech channel assignment and permission to attenuate other channels for the second channel or pair. The layout determines which channels are available."
)]
#[wire_transient(
    addspchdat1e,
    domain = Flag,
    semantics = "Annex E.1.3.1.49",
    doc = "Signals a further set of speech channel parameters."
)]
#[wire_transient(
    spchdat2,
    domain = Numeric,
    semantics = "Annex E.1.3.1.50",
    doc = "Speech dominance parameter for the third channel or pair. This edition defines no scale."
)]
#[wire_transient(
    spchan2att,
    domain = Contextual,
    semantics = "Annex E.1.3.1.51",
    doc = "Speech channel assignment and permission to attenuate other channels for the third channel or pair. The layout determines which channels are available."
)]
#[wire_transient(
    mixdatafill,
    domain = Reserved,
    semantics = "Annex E.1.3.1.52",
    doc = "Zero bits rounding the mixing parameter field up to an integral number of bytes."
)]
#[wire_transient(
    paninfoe,
    domain = Flag,
    semantics = "Annex E.1.3.1.53",
    semantics = "Annex E.1.3.1.56",
    doc = "Indicates a panning direction for the indexed mono programme."
)]
#[wire_transient(
    panmean,
    values = PanDirection,
    semantics = "Annex E.1.3.1.54",
    semantics = "Annex E.1.3.1.57",
    doc = "Index of the mean angle of the mono source relative to the centre position."
)]
#[wire_transient(
    paninfo,
    domain = Reserved,
    semantics = "Annex E.1.3.1.55",
    semantics = "Annex E.1.3.1.58",
    doc = "Six reserved bits following the mono panning direction."
)]
#[wire_transient(
    frmmixcfginfoe,
    domain = Flag,
    semantics = "Annex E.1.3.1.59",
    doc = "Signals mixing configuration information for the audio blocks of the frame."
)]
#[wire_transient(
    blkmixcfginfoe,
    domain = Flag,
    semantics = "Annex E.1.3.1.60",
    doc = "Indicates that the indexed block carries mixing configuration information."
)]
#[wire_transient(
    blkmixcfginfo,
    domain = Contextual,
    semantics = "Annex E.1.3.1.61",
    doc = "Mixing control for the indexed audio block. This edition provides no independent code assignments."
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
    if AudioCodingMode::stereo_downmix(mode) {
        b.u8_bits(f.dmixmod, 2)?;
    }
    if AudioCodingMode::three_front(mode) {
        b.u8_bits(f.ltrtcmixlev, 3)?;
        b.u8_bits(f.lorocmixlev, 3)?;
    }
    if AudioCodingMode::surround(mode) {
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
