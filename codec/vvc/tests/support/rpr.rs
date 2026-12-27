// PPS scaling offsets [1,-1,0,0] verified with FFmpeg trace_headers.
// The resulting Q14 scale is unity, but the left edge moves by two samples.
pub const SHIFTED: &[u8] = &[
    0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0xa7, 0xa9, 0x08, 0, 0x81, 0xec, 0x85, 0x96, 0x58, 0x80,
];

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
