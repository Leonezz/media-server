//! Two independent, separately addressed subpictures for syntax-only tests.
use super::{Bytes, VvcAnnexB, VvcNalUnit, VvcNaluHeader, VvcNaluType};
use VvcNaluType::*;
use wire_codec::WireDecode;

const VTM: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");

// VTM SPS with two 2x1-CTU regions, explicit IDs 3 and 1. Subpicture
// IDs are intentionally not in index order. Each slice spans two tiles.
// These framing vectors use synthetic entropy bytes, as in the SH tests.
pub fn sps(reorder: bool) -> VvcNalUnit {
    let mut data = VvcAnnexB::decode_exact(VTM).unwrap().units()[1]
        .nal
        .payload()
        .to_vec();
    data[1] = 0x0b; // 64-sample CTUs
    data[6] |= 0x80; // enable GDR
    data[18] &= 0xef;
    if reorder {
        data[12] = 0xd7; // capacity 3, reorder 1
    }
    data[10] |= 0x80;
    data.splice(10..10, [0xae, 0x5e]); // subpicture layout at RBSP bit 80
    VvcNalUnit::try_new(VvcNaluHeader::new(SpsNut), data.into()).unwrap()
}

pub fn pair(ph: &'static [u8], kinds: [VvcNaluType; 2]) -> [VvcNalUnit; 4] {
    let mut pps = [0, 0, 0x20, 0x40, 0xc2, 0x07, 0xd9, 0x84, 0, 0x80];
    if kinds[0] != kinds[1] {
        pps[1] |= 0x20;
    }
    let slice = |i: usize| {
        let kind = kinds[i];
        let [prefix, controls] = match kind {
            IdrNLp | IdrWRadl => [0x24, 0xf0],
            CraNut | GdrNut => [0x23, 0x9e],
            _ => [0x27, 0x3c],
        };
        let id_bits = if i == 0 { 0x40 } else { 0 };
        let data = [prefix | id_bits, controls, 0xab, 0xcd, 0xef, 0x80];
        VvcNalUnit::try_new(VvcNaluHeader::new(kind), Bytes::copy_from_slice(&data)).unwrap()
    };
    [
        VvcNalUnit::try_new(VvcNaluHeader::new(PpsNut), Bytes::copy_from_slice(&pps)).unwrap(),
        VvcNalUnit::try_new(VvcNaluHeader::new(PhNut), Bytes::from_static(ph)).unwrap(),
        slice(0),
        slice(1),
    ]
}
