//! VTM 24.0 EncoderApp and DecoderApp, synthetic uncompressed inputs.
//! Flags follow CABAC context 76 in coding order, including inferred
//! zeros in the expected CU list. The independent digests cover every
//! visible plane in decode order, with samples widened to little-endian u16.

use super::{
    BUDGET, BlockMapError, Decoder, HashCheck, HashMethod, alongside, without_suffix_sei_from,
};
use codec_vvc::VvcChromaFormat;
use sha2::{Digest, Sha256};

fn verify(stream: &[u8], depth: u8, flags: &[&str], expected: &str) {
    let pictures = alongside(stream, BUDGET);
    let stripped = without_suffix_sei_from(stream, 0);
    assert_eq!(pictures.len(), flags.len());
    assert_eq!(stripped.len(), pictures.len());
    let mut bounded = Decoder::with_block_maps(0);
    let mut digest = Sha256::new();
    for ((picture, flags), au) in pictures.iter().zip(flags).zip(stripped) {
        let bare = bounded.decode(&au).unwrap().unwrap();
        assert_eq!(bare.block_map(), Err(BlockMapError::BudgetExceeded));
        assert_eq!(bare.hash_checks().count(), 0);
        assert_eq!(picture.bit_depth(), depth);
        assert_eq!(picture.poc(), bare.poc());
        assert_eq!(picture.size(), bare.size());
        let colour = picture.chroma_format() != VvcChromaFormat::Monochrome;
        assert!(picture.hash_checks().eq([HashCheck::Compared {
            method: HashMethod::Md5,
            y: true,
            chroma: colour.then_some([true, true]),
        }]));
        let units = picture.block_map().unwrap().units();
        assert!(
            units
                .iter()
                .map(|cu| b'0' + u8::from(cu.cu_act_enabled_flag))
                .eq(flags.bytes())
        );
        for plane in 0..3 {
            assert!(picture.rows(plane).eq(bare.rows(plane)));
            for &sample in picture.rows(plane).flatten() {
                digest.update(sample.to_le_bytes());
            }
        }
    }
    assert_eq!(format!("{:x}", digest.finalize()), expected);
}

#[test]
fn inverse_act_uses_the_coded_planes_before_colour_conversion() {
    // The palette IDR has no ACT. Its P picture codes just the first plane.
    // The other cases have no coded luma, joint chroma, or an SBT partition
    // with one or two coded planes. The last also enables luma mapping.
    verify(
        include_bytes!("../../vtm-act-palette-inter.vvc"),
        8,
        &["0", "1"],
        "ed507563faad54af87651f45d16bcd0cac91ae887e966881d682f721188e3b3f",
    );
    verify(
        include_bytes!("../../vtm-act-chroma-only.vvc"),
        10,
        &["1", "1", "0"],
        "c4e98756999703ca55b582e61c01d5951d30bb271a7532e59692b7bb048244e2",
    );
    verify(
        include_bytes!("../../vtm-act-joint.vvc"),
        10,
        &["11", "10", "10"],
        "d165f63c1c4f67a8a2b773e562d04d7655836be86e61f5938ab0c6d0fdea38b7",
    );
    verify(
        include_bytes!("../../vtm-act-sbt-cr.vvc"),
        10,
        &["1", "1", "0"],
        "fb56c95914012c5a56fe0da4b58964c51283c3beabcaf81c4edd3261f8ddd693",
    );
    verify(
        include_bytes!("../../vtm-act-sbt-mts-lmcs.vvc"),
        10,
        &["1", "1", "0"],
        "f4a058a7ad47c22a3f3b9b1478fe6baf825ee7e57ff597927781362ee99e1fa9",
    );
}

#[test]
fn act_uses_each_transform_units_geometry_and_scaling() {
    // Four 32x32 TUs within one CU, LFNST on small transforms, 12-bit
    // residuals, ISP followed by an ACT CU, MIP, and signalled scaling lists.
    verify(
        include_bytes!("../../vtm-act-tiled.vvc"),
        10,
        &["1", "1", "0"],
        "ac5b27719cc8892c8819083f8144b34cdfad5aef37877e44c76b4c347ea66738",
    );
    verify(
        include_bytes!("../../vtm-act-lfnst.vvc"),
        10,
        &["1111111111111111"],
        "f6730ddc236aa88a054896d88bacd43a178111f5d31a5cab3e724296ffe9cfaf",
    );
    verify(
        include_bytes!("../../vtm-act-12bit.vvc"),
        12,
        &["11", "10", "00"],
        "05246777f0ccf27e53a68686c54613974c31feb2b80d88ae5480e8e2c982c3f7",
    );
    verify(
        include_bytes!("../../vtm-act-mixed-isp.vvc"),
        10,
        &["01", "00", "00"],
        "90ea116f2630b590ac4a311fcc04a6949ddcfd9c48abc40e26af0706d1f4a633",
    );
    verify(
        include_bytes!("../../vtm-act-mip.vvc"),
        10,
        &["11111111111111111111111111111111"],
        "79af106b9e891ad230c36a88b2a29fa64845be513a4ed58edf4d983b17a2d390",
    );
    verify(
        include_bytes!("../../vtm-act-scaling-list.vvc"),
        10,
        &["01", "00"],
        "869e82313be1de3309f2e791d296a2babc8d9fcb8d3da38955db43ca6dbdffa2",
    );
}

#[test]
fn act_survives_filtering_wavefront_restarts_and_refresh() {
    // Cover ALF, a non-CTU-aligned conformance window, a CRA in the
    // second GOP and per-group QP deltas in the wavefront reader.
    verify(
        include_bytes!("../../vtm-act-alf.vvc"),
        10,
        &["111111", "000000"],
        "442d69d41dec0c43f35a979b9c925aab31fbb8f0ccbca777d173d0a9c38ab30f",
    );
    verify(
        include_bytes!("../../vtm-act-wpp-crop.vvc"),
        10,
        &["11111111111111111111111111111111111", "00000000000000"],
        "0dc2da62676181a07a6fe8cdd25436014ec3a03b6cff51edcb8bd4b547ec8e70",
    );
    verify(
        include_bytes!("../../vtm-act-wpp-cra.vvc"),
        10,
        &["1111", "1110", "1111", "1110"],
        "9a1fabadc75dfd859739dc2045f70f5324d3e50c55c1e13864c761b1996cba3e",
    );
    verify(
        include_bytes!("../../vtm-act-wpp-qp.vvc"),
        10,
        &["1111", "1110", "0000"],
        "577c065d2e6b24cfd95f6cd8b3f9cba3dc423c652e2b51c0ac3a5a896a1bbe88",
    );
}

#[test]
fn wavefront_bdpcm_and_ibc_keep_act_local_to_each_cu() {
    // The two BDPCM cases code transform-skip residuals differently.
    // In the third, two IBC blocks differ in their use of ACT. Monochrome
    // and 4:2:2 wavefront rows must also retain block maps without ACT.
    verify(
        include_bytes!("../../vtm-act-wpp-bdpcm-rrc.vvc"),
        8,
        &["1010", "1100"],
        "66c3000a3f142dd0e154909e167a28b7ffc16a6bae64d26aa8ee96f61c25b4d1",
    );
    verify(
        include_bytes!("../../vtm-act-wpp-bdpcm.vvc"),
        8,
        &["1101", "1100"],
        "00719d6a47a73a5c80736071c451fc142c3a92e7aa0ece9dcc37036e28f70b9f",
    );
    verify(
        include_bytes!("../../vtm-act-wpp-ibc.vvc"),
        10,
        &["1011", "1100"],
        "994c90841f5aeb03e5f3841a4b090bd71fbdd72dc5335304f074283debb33f46",
    );
    verify(
        include_bytes!("../../vtm-wpp-ibc-400.vvc"),
        10,
        &["0000", "0000"],
        "e32a0935b9cf0ef6ad68b001d1d94d678e001cd51c4b4c28ca1b35a6dbdd7f41",
    );
    verify(
        include_bytes!("../../vtm-wpp-ibc-422.vvc"),
        10,
        &["0000", "0000"],
        "c64a5968bcdecbc4a8758c2bd5426ed84357c9082a4790ffd94c829b32f986f7",
    );
    verify(
        include_bytes!("../../vtm-wpp-bdpcm-422.vvc"),
        8,
        &["0000", "0000"],
        "93e6fec0528f767a4c9423e74c2a6a94cf7f64edfe71f4aaa3affef0ac68964a",
    );
}

#[test]
fn resampled_inter_uses_the_scaling_list_for_the_actual_cu_colour_space() {
    // Each pair changes only the designated colour space. In the first
    // pair the SPS permits ACT but every CU uses the original planes.
    // The next pair also has ACT and non-ACT blocks in the same picture.
    verify(
        include_bytes!("../../vtm-act-rpr-matrix-zero.vvc"),
        10,
        &["0000", "0", "0000"],
        "cc7f4dc2221618683aa1306658f1007ec3b091fb680adfa110dc97de63e883da",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-matrix-zero-designated.vvc"),
        10,
        &["0000", "0", "0000"],
        "18c479b0ad5f3640dc1883d399d1694a5f3ae57e092c4af32416c280f62a2f05",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-matrix-active.vvc"),
        10,
        &["1111", "1", "1110"],
        "8b91e6ed2251437de979e79d5280c9af893449b711f9df88c0fb15d723ff67ab",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-matrix-active-designated.vvc"),
        10,
        &["1111", "1", "1110"],
        "277d8c5e92c64ea7399a56717140bc5ee90c4da2d92691b84e3e6c49999ed51d",
    );
}

#[test]
fn resampled_inter_applies_residual_tools_before_inverse_act() {
    // 64x64 -> 32x32 -> 64x64. Exercise mixed full-size and scaled B
    // references, SBT, joint CbCr, transform skip and SBT with LMCS.
    verify(
        include_bytes!("../../vtm-act-rpr-bi.vvc"),
        10,
        &["0000", "1", "1111"],
        "c53761274c0f7a66c30514d50362048357e6e1120774f4855b33c7f00b6bfe5b",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-sbt.vvc"),
        10,
        &["0000", "1", "0000"],
        "917c0cf9a88bfa2aa759a1a2484edbd2827a13e79f253c8d6cacc843cd303e02",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-joint.vvc"),
        10,
        &["0000", "1", "0000"],
        "167705d759eb09ac708f1dccb3b8d5e51e18f43a701ae38925c117004611609c",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-ts-cg.vvc"),
        10,
        &["0000", "1", "1111"],
        "05ecdedaf3512db5786b794454fb189f6f3c92e1577fe7d36cd6ff2c8d0c98bf",
    );
    verify(
        include_bytes!("../../vtm-act-rpr-sbt-lmcs.vvc"),
        10,
        &["0000", "1", "0000"],
        "b901db51e34f3a1bf7cab99224b54b4974ab7fb78b35337addcfc05c7fded7f3",
    );
}
