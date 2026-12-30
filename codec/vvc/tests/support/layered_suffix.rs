//! VTM 24.0, OLS 1. Reuse the encoded LMCS models and original DPH SEIs.
//! With all required sublayers retained, DecoderApp reports 12/12 matching
//! hashes for each pair of sequences below.
use super::{ILRP, MIXED_ILRP};
use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcNaluType};
use wire_codec::WireEncode;

pub fn lmcs(prefix: &[u8], layer: u8, id: u8, tid: u8) -> Vec<u8> {
    let mut header = VvcNaluHeader::new(VvcNaluType::SuffixApsNut);
    header.nuh_layer_id = layer.try_into().unwrap();
    header.nuh_temporal_id_plus1 = (tid + 1).try_into().unwrap();
    let mut payload = prefix[6..].to_vec();
    assert_eq!(payload[0] >> 5, 1); // LMCS_APS
    payload[0] = 0x20 | id;
    let nal = VvcNalUnit::try_new(header, payload.into()).unwrap();
    [&[0, 0, 0, 1][..], &nal.encode_to_vec().unwrap()].concat()
}

/// The last hidden PU of the first CVS supplies a model for layer 1.
/// Either the very next PU and the new IDR use it, or the first use
/// is at POC 1 of the next CVS (after a self-contained IDR).
pub fn from_hidden(delayed: bool) -> Vec<u8> {
    let suffix = lmcs(&ILRP[430..448], 0, if delayed { 2 } else { 1 }, 0);
    let mut next = ILRP.to_vec();
    if delayed {
        assert_eq!(next[670], 0xb5);
        next[670] = 0xd5; // ph_lmcs_aps_id = 2
    } else {
        next.drain(430..448);
    }
    [&ILRP[..866], &suffix, &ILRP[866..], &next].concat()
}

/// Preserve both headers, the lower suffix and the upper hash, but cut
/// the enhancement CABAC in the AU delivering the suffix (VTM: FIFO exceeded).
pub fn damaged_producer() -> Vec<u8> {
    let mut data = from_hidden(false);
    data.drain(902..921);
    data
}

/// Switch from OLS 1 T0 to OLS 1 T4. The first group supplies slot 2
/// for POC 4. A T2 suffix is excluded from the first projection.
pub fn temporal_switch(tid: u8) -> [Vec<u8>; 2] {
    let prefix = &MIXED_ILRP[511..529];
    let mut first = MIXED_ILRP[..753].to_vec();
    assert_eq!(first[13], 0xd5);
    first[13] = 0xd1;
    first.extend(lmcs(prefix, 1, 2, tid));
    let mut next = MIXED_ILRP.to_vec();
    assert_eq!(next[901], 0xb1);
    next[901] = 0xd1; // ph_lmcs_aps_id = 2
    [first, next]
}
