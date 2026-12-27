// VTM 24.0 encoder_lowdelay_P_vtm.cfg, synthetic moving checkerboards
// and chroma gradients. 192x128 4:2:0 8-bit, 30 Hz, QP 35, three frames,
// RPR=1, ScalingRatioHor=ScalingRatioVer=2, SwitchPocPeriod=1,
// LMCSEnable=1, SEIDecodedPictureHash=1, Level=4. Disable UpscaledOutput,
// SBT, MTS, Affine, PROF, IBC, CIIP, Geo, ALF, CCALF and TMVPMode.
pub const RESOLUTION_SWITCH: &[u8] = include_bytes!("../vtm-rpr-p.vvc");

// Same encoder and synthetic source family. Each sequence switches
// to half resolution on POC 1 and restores the original size on POC 2.
// 192x288, QP 35, SAO=0. All three pictures span multiple CTU rows.
pub const ROWS: &[u8] = include_bytes!("../vtm-rpr-rows.vvc");
// 128x192, QP 38, SAO=0, WaveFrontSynchro=1, EntryPointsPresent=1.
pub const WPP: &[u8] = include_bytes!("../vtm-rpr-wpp.vvc");
// 128x288, QP 38, SAO=1, WaveFrontSynchro=0.
pub const SAO: &[u8] = include_bytes!("../vtm-rpr-sao.vvc");

// VTM 24.0 encoder_lowdelay_vtm.cfg. Same switches as ROWS with
// 128x128, QP 26, BIO=DMVR=0, BCW=1. The last source picture blends
// two different checkerboards at several ratios with a spatial shift.
pub const BI: &[u8] = include_bytes!("../vtm-rpr-b.vvc");
// Keep the same source and use one active reference per list on Frame2.
// L0 deltas 2 1 10 18 select POC 0, L1 deltas 1 2 4 26 select POC 1.
pub const LIST_ONE: &[u8] = include_bytes!("../vtm-rpr-l1.vvc");

// VTM 24.0 low-delay P/B, 96x96 fading checkerboards and chroma ramps,
// QP 31, RPR=1, WeightedPredP or WeightedPredB=1. Disable SAO, LMCS,
// DMVR, BIO, BCW and the tools disabled for RESOLUTION_SWITCH. Insert
// a PPS before each inter picture with scaling window offsets
// (3, -2, 1, 2) and (1, 3, 2, -1), respectively. The three 10-bit
// decoded-picture hashes match DecoderApp with UpscaledOutput=0.
// The P stream signals weights in each SH.
pub const WEIGHTED_P: &[u8] = include_bytes!("../vtm-rpr-wp-p.vvc");
// B signals a single tile explicitly with EnablePicPartitioning=1
// and weights in a separate PH (SliceLevelRpl=SliceLevelWeightedPrediction=0).
pub const WEIGHTED_B: &[u8] = include_bytes!("../vtm-rpr-wp-b.vvc");
// Same PH placement for P, CTUSize=MaxBTNonISlice=64,
// TileColumnWidthArray=1, RectSlicePositions="0 3". Two tiles, one slice.
pub const WEIGHTED_TILES: &[u8] = include_bytes!("../vtm-rpr-wp-tiles.vvc");

// VTM 24.0 low-delay P, 128x128 synthetic modulated checkerboard and
// chroma ramps. QP 31, ScalingList=2, LMCSEnable=1. Same windows as
// WEIGHTED_P. Each asymmetric matrix uses 9 + (2*x + 3*y + 5*cIdx +
// 4*isInter + 2*(1+log2(size))) % 17, DC = 10 + cIdx + 3*isInter.
pub const SCALING_LIST: &[u8] = include_bytes!("../vtm-rpr-scaling.vvc");

// PPS scaling offsets [1,-1,0,0] verified with FFmpeg trace_headers.
// The resulting Q14 scale is unity, but the left edge moves by two samples.
pub const SHIFTED: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0xa7, 0xa9, 0x08, 0, 0x81, 0xec, 0x85, 0x96, 0x58, 0x80,
];

// Scaling offsets [1,1,1,1] alter both window dimensions.
pub const SCALED: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0xa4, 0x92, 0x90, 0x80, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88,
];

// [0,0,1,-1], [3,-3,2,-2] and [-1,1,0,0] respectively.
pub const VERTICAL: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0xe9, 0xa9, 0x08, 0, 0x81, 0xec, 0x85, 0x96, 0x58, 0x80,
];
pub const BOTH: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0x98, 0xe4, 0x2a, 0x90, 0x80, 0x08, 0x1e, 0xc8, 0x59, 0x65,
    0x88,
];
pub const REVERSE: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0xb5, 0xa9, 0x08, 0, 0x81, 0xec, 0x85, 0x96, 0x58, 0x80,
];
// [-1,1,-1,1], accessing both the right and the bottom edges.
pub const REVERSE_BOTH: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0xb4, 0xd2, 0x90, 0x80, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88,
];

/// POC 9 with ALF, a scaled PPS and TMVP disabled as below. VTM 24.0
/// decodes this combination but the public CTU traversal lacks ALF syntax.
pub fn alf() -> Vec<u8> {
    let b = include_bytes!("../vtm-gdr-p.vvc");
    [
        &b[..776],
        &[0, 0, 0, 1],
        SCALED,
        &b[776..786],
        &[0x10, 0x2a, 0x7f, 0xc8, 0x8b, 0xf0],
        &b[792..893],
    ]
    .concat()
}

/// VTM 24.0 GDR POC 5..11. Disable TMVP on the last P slice and remove
/// sh_collocated_ref_idx, realign its CABAC payload, and omit its old DPH.
pub fn gdr(pps: Option<&[u8]>) -> Vec<u8> {
    let b = include_bytes!("../vtm-gdr-p.vvc");
    let mut bytes = b[..1102].to_vec();
    if let Some(pps) = pps {
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(pps);
    }
    bytes.extend_from_slice(&b[1102..1112]);
    bytes.extend_from_slice(&[0x10, 0x29, 0x11, 0x7e]);
    bytes.extend_from_slice(&b[1116..1162]);
    bytes
}

/// Repeat the final slice as POC 12. Its L0 contains POCs 11, 10, 9, 8.
/// Only 11 was coded after the first PPS replacement.
pub fn following(pps: Option<&[u8]>) -> Vec<u8> {
    let mut bytes = gdr(Some(SHIFTED));
    let mut tail = gdr(pps);
    let poc = tail.len() - (1162 - 1102) + 7;
    assert_eq!(tail[poc], 0x2e);
    tail[poc] = 0x32;
    bytes.extend_from_slice(&tail[1095..]); // AUD, optional PPS and P slice
    bytes
}

/// Native POC 11 and translated POCs 10..8. Disable the only remaining
/// per-reference tool, PROF, at bit 57 of the POC 12 NAL.
pub fn mixed_without_prof() -> Vec<u8> {
    let mut bytes = following(None);
    let nal = bytes.len() - (1162 - 1102) + 4;
    bytes[nal + 7] |= 0x40;
    bytes
}

/// First two VTM pictures, replacing the PPS before the P slice.
/// Disable TMVP for the translated collocated picture and omit its old DPH.
pub fn idr(pps: &[u8]) -> Vec<u8> {
    let b = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
    let mut tail = b[371..404].to_vec();
    tail[378 - 371] &= !0x10;
    [&b[..371], &[0, 0, 0, 1], pps, &tail].concat()
}
