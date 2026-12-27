//! Small independent controls shared by codec, analysis and replay tests.
const VTM: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");

// VVenC 1.14.0, the 12 synthetic 128x96 checkerboards from vvenc-b.vvc
// repeated to 37 pictures. --preset faster -t 1 -r 30 -q 28 -rt cra
// -ip 16 --additional GOPSize=16. The second SPS precedes CRA POC 31.
pub const VVENC: &[u8] = include_bytes!("../vvenc-cra.vvc");
pub const CRA_START: usize = 2540;

/// Convert the VTM IDR to an intra-coded GDR. Enable GDR in the SPS, set
/// ph_gdr_pic_flag, code ph_recovery_poc_cnt and two empty inline RPLs,
/// then realign. The original CABAC, SEI hashes and both P pictures remain.
pub fn intra_gdr(count: u32) -> Vec<u8> {
    let header: &[u8] = match count {
        0 => &[0, 0x51, 0xd4, 0x03, 0x2a, 0x78, 0x31, 0xbe],
        1 => &[0, 0x51, 0xd4, 0x01, 0x4a, 0x9e, 0x0c, 0x6f, 0x80],
        2 => &[0, 0x51, 0xd4, 0x01, 0xca, 0x9e, 0x0c, 0x6f, 0x80],
        _ => panic!("unsupported fixture recovery count"),
    };
    let mut bytes = [&VTM[..190], header, &VTM[198..]].concat();
    bytes[19] |= 0x80;
    bytes
}

/// Start directly on a P-coded GDR (POC 1, recovery POC 2). Keep the
/// original active L0 reference to POC 0, outside this recording.
pub fn inter_gdr() -> Vec<u8> {
    let mut bytes = [
        &VTM[7..187],
        &[
            0, 0, 0, 1, 0, 0x51, 0xda, 0x02, 0xa5, 0x14, 0x50, 0x37, 0x80,
        ],
        &VTM[382..404],
    ]
    .concat();
    bytes[19 - 7] |= 0x80;
    bytes
}
