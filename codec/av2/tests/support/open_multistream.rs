//! AVM 1.0.0 and SVT pictures with the original coded tiles. Rewrite
//! the layer identifier in each OBU header, keeping TD unextended.
use codec_av2::obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind};
use wire_codec::{WireDecode, WireEncode};

pub const RAMP: &[u8] = include_bytes!("../data/avm-leading-tip-sef.obu");
pub const TD: &[u8] = &[1, 8];
pub const MSDO: &[u8] = &[8, 0x50, 0x1f, 0x24, 0x40, 0, 2, 0x42, 0x70];
pub const SWAPPED: &[u8] = &[8, 0x50, 0x1f, 0x24, 0x42, 0, 0, 0x42, 0x70];

// Set the output picture's order hint to its peer's in this TU (§7.3.7).
pub fn closed(hint: u8) -> Vec<u8> {
    let mut data = RAMP[2..76].to_vec();
    data[69 - 2] = hint << 3;
    data
}

pub fn upper(data: &[u8]) -> Vec<u8> {
    let mut stream = Av2ObuStream::decode_exact(data).unwrap();
    for obu in &mut stream.obus {
        let h = obu.header();
        if h.obu_type != Kind::TemporalDelimiter {
            let h =
                Av2ObuHeader::try_new(h.obu_type, h.tlayer_id(), Some((h.mlayer_id(), 1))).unwrap();
            *obu = Av2Obu::try_new(h, obu.payload().clone()).unwrap();
        }
    }
    stream.encode_to_vec().unwrap()
}

pub fn mixed() -> Vec<u8> {
    [
        TD,
        MSDO,
        &RAMP[78..206],
        TD,
        MSDO,
        &RAMP[208..253],
        &upper(&closed(1)),
        &RAMP[253..],
    ]
    .concat()
}

pub fn swapped() -> Vec<u8> {
    [
        TD,
        MSDO,
        &RAMP[78..206],
        &upper(&closed(8)),
        &RAMP[206..325],
        TD,
        SWAPPED,
        &closed(1),
        &upper(&RAMP[325..]),
    ]
    .concat()
}

pub fn join_inter() -> Vec<u8> {
    const INPUT: &[u8] = include_bytes!("../data/avm-x-restart.obu");
    [
        TD,
        MSDO,
        &INPUT[11..251],
        TD,
        MSDO,
        &upper(&RAMP[78..]),
        &INPUT[291..523],
        &INPUT[1045..],
    ]
    .concat()
}
