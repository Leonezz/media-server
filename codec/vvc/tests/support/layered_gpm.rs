//! Shared changes to the VTM 24.0 three-layer OLS. All ranges are in bytes.
pub const CHAIN_COL: &[u8] = include_bytes!("../vtm-ilrp-chain-col.vvc");

pub fn scaled_gpm_chain() -> Vec<u8> {
    // Change only the base PPS left scaling offset to +1 (62×64).
    let mut data = CHAIN_COL.to_vec();
    data.splice(
        152..160,
        [0x0a, 0xba, 0xe0, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88],
    );
    data
}

// VTM 24.0, disable upper TMVP and use a 62×64 scaling window.
// Retain all CABAC bytes and signal a weight table in each B slice.
pub fn weighted_gpm_upper(explicit: bool) -> Vec<u8> {
    let (first, later): (&[u8], &[u8]) = if explicit {
        (
            &[
                0x68, 0x91, 0x6b, 0x37, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xee, 0x40, 0xfb, 0x03, 0x2a,
                0x03, 0x90, 0xff,
            ],
            &[
                0xd1, 0x25, 0xac, 0xde, 0xc2, 0x48, 0x0c, 0xcc, 0x0b, 0xb9, 0x03, 0xec, 0x0c, 0xa8,
                0x0e, 0x46, 0xf0,
            ],
        )
    } else {
        (
            &[0x68, 0x91, 0x6b, 0x36, 0x03, 0xfc],
            &[0xd1, 0x25, 0xac, 0xd8, 0x1b, 0xc0],
        )
    };
    let mut data = CHAIN_COL.to_vec();
    data[531] = 0x7a;
    for start in [1172, 882] {
        data.splice(start..start + 5, later.iter().copied());
    }
    data.splice(582..587, first.iter().copied());
    data.splice(
        549..557,
        [0x0a, 0xba, 0xe4, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88],
    );
    data
}

pub fn weighted_ciip_upper(explicit: bool) -> Vec<u8> {
    let mut data = weighted_gpm_upper(explicit);
    // VTM 24.0 BinEncoder_Std, B slice, QP 35. Recode (24,0) as
    // CIIP with merge_idx 0. Omit the GPM indices and cu_sbt_flag
    // per §§7.3.11.5 and 7.3.11.7. Keep the residual bins.
    let start = if explicit { 610 } else { 599 };
    data.splice(
        start..start + 25,
        [
            0xae, 0x98, 0xb9, 0xf2, 0xfd, 0x28, 0x05, 0x30, 0xed, 0xab, 0x8f, 0xa0, 0x1e, 0xb6,
            0xf2, 0x03, 0x72, 0x03, 0xd1, 0x14, 0x90, 0xd9, 0x0d, 0xe0,
        ],
    );
    data
}

// VTM 24.0. Make the base a second direct reference of layer 3.
// At POC 0 L0 names layer 2 and L1 names layer 0, both resampled.
pub fn multi_layer_ciip_upper() -> Vec<u8> {
    let mut data = weighted_ciip_upper(true);
    data[25] = 0x67;
    data.splice(
        583..600,
        [
            0x68, 0x91, 0x52, 0xcd, 0xec, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x90, 0x3e, 0xc0, 0xca,
            0x80, 0xe4, 0x3f, 0xc0,
        ],
    );
    data
}
