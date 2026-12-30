//! VTM 24.0, OLS 1. The hidden ILRP base is also decoded independently
//! at OLS 0 to compare every sample of both layers.
use super::*;
use codec_vvc::{
    access::{
        VvcAccessUnitSplitter, VvcLayerSurvey, VvcLayeredAccessUnit, VvcLayeredAccessUnitAssembler,
        VvcOlsSelection,
    },
    decode::{BlockMap, LayeredDecodeError, LayeredDecodeSupport, LayeredDecoder},
    output::{VvcLayeredOutputOrder, VvcOrderSignal, VvcPictureOutputBatch},
};

const GROUPED: &[u8] = include_bytes!("../vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../vtm-ilrp.vvc");
// VTM 24.0, low-delay B, three 64² layers, OLS 2 outputs layers 2 and 3.
// Layer 2 uses layer 0. Layer 3 selects layer 2 alone, then both lower
// layers in the second stream, or layer 2 as ColPic in the third. The
// initial AUD permits the dependent B slices in each stream.
const CHAIN: &[u8] = include_bytes!("../vtm-ilrp-chain.vvc");
const CHAIN_MULTI: &[u8] = include_bytes!("../vtm-ilrp-chain-multi.vvc");
// VTM 24.0, QP 30, same OLS. The upper layer copies the left half
// from layer 0 and the right half from layer 2. ALF, SAO and LMCS off.
const CHAIN_DBF: &[u8] = include_bytes!("../vtm-ilrp-chain-dbf.vvc");
// VTM 24.0, same OLS and QP. Two different sinusoidal luma planes.
// Layer 3 rotates their left/right halves by ±1/16 displacement per
// orthogonal sample. Log2ParMrgLevel = 6, affine and PROF on, TMVP off.
const AFFINE_MER: &[u8] = include_bytes!("../vtm-ilrp-affine-mer.vvc");
// Same input, Log2ParMrgLevel = 2. The next frame shifts each luma
// plane four samples left. Layers 2 and 3 enable TMVP, layer 3 also
// enables SbTMVP. Both select layer 0 as ColPic in both AUs.
const MULTI_TMVP: &[u8] = include_bytes!("../vtm-ilrp-chain-multi-tmvp.vvc");
// VTM 24.0, same layers with alternating ±4-pixel motion in eight-row
// bands. Log2ParMrgLevel = 5, affine off. The base SPS and POC 1 slice
// header signal an LTRP by LSB. Original CABAC, no DPH. DecoderApp -p 2.
const MULTI_SBCOL: &[u8] = include_bytes!("../vtm-ilrp-chain-multi-sbcol.vvc");
#[path = "../support/layered_gpm.rs"]
mod gpm;
use gpm::{CHAIN_COL, scaled_gpm_chain, weighted_ciip_upper, weighted_gpm_upper};
// Same OLS. QP 34, phase-shifted quadrants, 64² merge regions on
// layer 3. The middle layer's pairwise averages include −5/16 and
// 9/16. QP 27 uses a vertical shear and allows affine and SbTMVP.
const CHAIN_SBCOL: &[u8] = include_bytes!("../vtm-ilrp-chain-sbcol.vvc");
const CHAIN_AFFINE: &[u8] = include_bytes!("../vtm-ilrp-chain-affine.vvc");
// Same shear at QP 24 uses subblock index 1. At QP 31 a slightly
// smaller shear selects zero at index 2, after SbCol and Const6.
const AFFINE_SHIFT: &[u8] = include_bytes!("../vtm-ilrp-chain-affine-shift.vvc");
const AFFINE_LATER: &[u8] = include_bytes!("../vtm-ilrp-chain-affine-later.vvc");
// Same VTM setup. QP 26, different rotation rates above and below
// the middle row, six parameters disabled. QP 31 horizontal shear
// gives a genuine inherited neighbour instead of a constructed pair.
const AFFINE_PAIRS: &[u8] = include_bytes!("../vtm-ilrp-chain-affine-pairs.vvc");
const AFFINE_INHERITED: &[u8] = include_bytes!("../vtm-ilrp-chain-affine-inherited.vvc");
// VTM 24.0, same OLS, QP 22, AffineType, ALF, CCALF, CIIP and Geo off.
// At POC 0, sample the middle layer with clipped offsets (floor(r*y/64),
// −floor(r*x/64)) about each plane's centre. Use r=−12 above the midline
// and 0 below, or +14 throughout. POCs 1 and 2 copy the middle layer.
const AFFINE_ABOVE: &[u8] = include_bytes!("../vtm-ilrp-chain-affine-above.vvc");
const AFFINE_PROJECTED: &[u8] = include_bytes!("../vtm-ilrp-chain-affine-projected.vvc");
const NATIVE_FOUR_PICTURE_MIDDLE: &str =
    "1bad6913d43a2018649acfb45ea7cb64d4cc1fb66b777715bf5c85a0484f7dba";
const CHAIN_LOWER: [&str; 2] = [
    "0db981f9b4189d89761da697204be77b29a4fc85cb9936e9f6c7c9ecf83ee25b",
    "f6960ad7f48ae23fb5c7e88ef29d61137f7180043f2c5c4c4467efdbba434e04",
];
// VTM 24.0, same OLS, QP 36. With affine, SbTMVP, CIIP, GPM,
// MMVD, DMVR, BDOF and ALF off, layer 3 selects L1[0]. At POC > 0
// that slot is local in the first stream. The second uses an explicit
// RPL with the ILRP first on L1 only.
const CHAIN_TMVP: &[u8] = include_bytes!("../vtm-ilrp-chain-tmvp.vvc");
const CHAIN_LISTS: &[u8] = include_bytes!("../vtm-ilrp-chain-lists.vvc");
// VTM 24.0 low-delay B, two_layers_ELonlyILP, 64² → 96². Layer 0's
// scaling window starts at (2, 4) luma samples. ALF, CIIP, affine and
// Geo are off. The first AUD allows the B slice in the enhancement layer.
const SCALED_ILRP: &[u8] = include_bytes!("../vtm-scaled-ilrp.vvc");
// VTM 24.0 random-access GOP16, two_layers_max_tid_ref_pic, 64×64 / 96×96,
// OLS 1:4. ALF, affine, Geo, CIIP, TMVP, MMVD, DMVR and BDOF off. The
// first AUD permits the B slice. The projected base keeps only POCs 0, 4.
const MIXED_ILRP: &[u8] = include_bytes!("../vtm-mixed-ilrp.vvc");
// Same 64² / 96² GOP, TMVP enabled, MaxTidILRefPicsPlusOneLayerId1=1.
// Only the first AU retains the base. Its scaled ILRP motion is not a
// short-term temporal candidate for the next picture (§8.5.2.12).
const TMVP_LOCAL: &[u8] = include_bytes!("../vtm-tmvp-local.vvc");
// VTM 24.0, same input with TMVP and MMVD, both layers at all five
// temporal levels. QP 36 and SbTMVP off, then QP 31 and SbTMVP on.
const TMVP_MIXED: &[u8] = include_bytes!("../vtm-tmvp-mixed.vvc");
const TMVP_SUBBLOCK: &[u8] = include_bytes!("../vtm-tmvp-subblock.vvc");
// VTM 24.0 with SbTMVP. The QP 31 upper layer has alternating
// horizontal velocities in eight-row bands. QP 20 uses the original
// motion and selects a scaled ILRP for subblock prediction at POC 4.
const TMVP_GRID: &[u8] = include_bytes!("../vtm-tmvp-grid.vvc");
const TMVP_SB_ILRP: &[u8] = include_bytes!("../vtm-tmvp-sb-ilrp.vvc");
// VTM 24.0 explicit ILRP GOP16. QP 19 puts the ILRP first on
// L0 only. QP 31 uses the alternating bands with a 32×32 parallel
// merge region. QP 46 puts the ILRP first on L1.
const TMVP_SB_L0: &[u8] = include_bytes!("../vtm-tmvp-sb-l0.vvc");
const TMVP_SB_MER: &[u8] = include_bytes!("../vtm-tmvp-sb-mer.vvc");
const TMVP_SB_SPLIT: &[u8] = include_bytes!("../vtm-tmvp-sb-split.vvc");
// Same QP 46 encoder settings, this time with DeblockingFilterDisable=1.
const TMVP_SB_QUARTER: &[u8] = include_bytes!("../vtm-tmvp-sb-quarter.vvc");
// QP 46, 16×16 merge regions, beta/tC offsets (div2) −8 on all
// components. A sixth AU follows the sub-quarter motion at POC 3.
const TMVP_SB_PRECISION: &[u8] = include_bytes!("../vtm-tmvp-sb-precision.vvc");
// Same input, with POC 3 retained in both lists for POC 5. The final
// four skip CUs use the scaled base and the corrected upper POC 3.
const TMVP_SB_FOLLOW: &[u8] = include_bytes!("../vtm-tmvp-sb-follow.vvc");
// VTM 24.0, same input at QP 48 with beta/tC offsets (div2) −2/0.
const TMVP_SB_PROJECTION: &[u8] = include_bytes!("../vtm-tmvp-sb-projection.vvc");
// Same VTM configuration with MMVD enabled. Different synthetic motion
// drives the enhancement CU to select two ILRPs or an ILRP and an STRP.
const MMVD_ILRP: &[u8] = include_bytes!("../vtm-mmvd-ilrp.vvc");
const MMVD_MIXED: &[u8] = include_bytes!("../vtm-mmvd-mixed.vvc");
// Two 64×64 layers with RPR disabled. The bottom 64×32 CU uses
// vertical MMVD at POC 4. The result also affects POCs 2 and 1.
const MMVD_NATIVE: &[u8] = include_bytes!("../vtm-mmvd-native.vvc");
// Two moving regions at POC 4, AllowDisFracMMVD=0. The first stream
// uses both MMVD bases across five CUs. The second inherits a half-pel
// filter and adds a quarter-sample offset at (64,0).
const MMVD_HISTORY: &[u8] = include_bytes!("../vtm-mmvd-history.vvc");
const MMVD_HPEL: &[u8] = include_bytes!("../vtm-mmvd-hpel.vvc");
const SPATIAL: &[u8] = include_bytes!("../vtm-spatial.vvc");

#[path = "../support/layered_suffix.rs"]
mod suffix;

fn projected(data: &[u8]) -> Vec<VvcLayeredAccessUnit> {
    seeded(data, &[])
}

fn seeded(data: &[u8], sets: &[codec_vvc::VvcNalUnit]) -> Vec<VvcLayeredAccessUnit> {
    let stream = VvcAnnexB::decode_exact(Bytes::copy_from_slice(data)).unwrap();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut survey = VvcLayerSurvey::default();
    let mut input = Vec::new();
    for unit in stream.units() {
        survey.observe(unit.nal.header());
        input.extend(splitter.push(unit.nal.clone(), ()).unwrap());
    }
    input.extend(splitter.finish().unwrap());
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&input[0], None, None).unwrap() else {
        panic!()
    };
    let mut assembler =
        VvcLayeredAccessUnitAssembler::try_with_parameter_sets(plan.clone(), sets).unwrap();
    let mut output = Vec::new();
    for au in input {
        for (nal, _) in plan.extract_au(au).unwrap() {
            output.extend(assembler.push(nal, ()).unwrap());
        }
    }
    output.extend(assembler.finish().unwrap());
    output
}

fn failure<T>(result: Result<T, LayeredDecodeError>, expected_index: Option<usize>) -> DecodeError {
    let Err(error) = result else {
        panic!("unexpected partial or complete AU")
    };
    assert_eq!(error.picture_index, expected_index);
    error.source
}

fn preflight<T: Copy + Eq>(
    support: &mut LayeredDecodeSupport<T>,
    au: &VvcLayeredAccessUnit,
    ids: &[T],
) -> Vec<VvcPictureOutputBatch<T>> {
    let status = support
        .advance(au, ids, |_, _| panic!("unexpected order failure"))
        .unwrap();
    status.support.unwrap();
    status.batches
}

fn preflight_three_layers(aus: &[VvcLayeredAccessUnit]) -> Vec<Vec<VvcPictureOutputBatch<usize>>> {
    let mut support = LayeredDecodeSupport::default();
    aus.iter()
        .enumerate()
        .map(|(i, au)| preflight(&mut support, au, &[3 * i, 3 * i + 1, 3 * i + 2]))
        .collect()
}

#[test]
fn vtm_native_samples_and_hashes_match_each_pu_including_hidden_layers() {
    for (data, sides, expected) in [
        (
            GROUPED,
            [64, 64],
            [
                "45cb6628ff9f6cba68b907e7c29bf9df045ee182f20688570d05ce0c5e706ff8",
                "d0b732ac9df9a799354c1d053e93e9019e352c106294dcfff925726f69f826ba",
            ],
        ),
        (
            ILRP,
            [64, 64],
            [
                "1bac7175cd8b58079f60abcb897c3f36f2831f368a02b605c23622577d35e795",
                "3d07adade822a3a9654df8e64b4c389a8b4c4b66d80a16404a7105f5be6a7c33",
            ],
        ),
        (
            SCALED_ILRP,
            [64, 96],
            [
                "3edc37597d74f4fb8a80c2e7b2651b0a30a87b17a6ce112155f662248b1fddfa",
                "169818df3d0d23f77e81c4e0329ca69721c3b40ffe400af16d5bae5b6e4001a7",
            ],
        ),
        // VTM DecoderApp -p 0 / -p 1, 10-bit LE Y/Cb/Cr. Hash the
        // retained PUs in decoding order, including the hidden base.
        (
            MIXED_ILRP,
            [64, 96],
            [
                "ec059b1eedad0af38ca38ef57af3c646d1283e09b9ab9f23095de8fc9a2f0a29",
                "91725e9a055a35332cf3fa18a83d836666bd2bdff685333b20b787a803b951a3",
            ],
        ),
        (
            TMVP_LOCAL,
            [64, 96],
            [
                "bfc2f4a541595af21298095079bfc3e5322553d7936c81f22a2493343b351496",
                "e0dc873a086674271c64fb7c218f9e0d79188d70db8c89546c814b6e319f699a",
            ],
        ),
        (
            TMVP_MIXED,
            [64, 96],
            [
                "758349c61a3c8a7d132b1ec694290a3a263ea7248b190b8b51629f739a474a9d",
                "2c90634d8722cad0ffeaa77f737f4a03e20feba1035795a33f517f28d3dd821e",
            ],
        ),
        (
            TMVP_SUBBLOCK,
            [64, 96],
            [
                "8d5be2027b9c2a2c28b6f78f45123e86625d5f17ee6e21bc6f75f38dec2da74b",
                "f601ed1fcbcaaaae4eaebabf3fefa6255beaaf0fb9d90ebc413ebb7bc677fc4b",
            ],
        ),
        (
            TMVP_GRID,
            [64, 96],
            [
                "8d5be2027b9c2a2c28b6f78f45123e86625d5f17ee6e21bc6f75f38dec2da74b",
                "10124968104fa864b052ca9281587b12cd7920c08752c0fdd24d4614352f01cb",
            ],
        ),
        (
            TMVP_SB_ILRP,
            [64, 96],
            [
                "5eb0ed0482ec327c0728dc8289f7499f7278b6f6329041645ef445c3c8cdd375",
                "aa59235d5088f399edcb9a43a68567d595fe8d31eb47b1e8fc1160c2f926348f",
            ],
        ),
        (
            TMVP_SB_L0,
            [64, 96],
            [
                "e02f568a0404ee0ee1b5e2e2926bc6cd524213333707ebcd5bf98d0c9bf268bd",
                "42a756cc9cde958b615ff4d297edffa7ed91945389647195e32669aa190108f3",
            ],
        ),
        (
            TMVP_SB_MER,
            [64, 96],
            [
                "a5ca682b2ebae581814eef7626e019f10dcf098140b7e7e9fe7b9581b3c49291",
                "72ddb8b01f54500593fb954a4304047c7d1742a61358a9fa3d8913176d698c35",
            ],
        ),
        (
            TMVP_SB_SPLIT,
            [64, 96],
            [
                "8e7417540a29ce51845d5178a5b2fa2449e156d5dff6e02436e5ea8c5b449e99",
                "1d9c716203cac1242021d00a5fb6a145ec164f32f7a28289a8e4d2f962b20db4",
            ],
        ),
        (
            TMVP_SB_QUARTER,
            [64, 96],
            [
                "052fe57722b7b256dc67baa6ca7c413ba3a2339f3ef7950c6cc288d83b3e1517",
                "162aadc1e0eff9b1d783c85c5f8cb37566016a16cb52ad637f2ed120900ef838",
            ],
        ),
        (
            TMVP_SB_PRECISION,
            [64, 96],
            [
                "a24c1335e006362d2b4a4f0d427742870318b774c6536ca2871858ca37894f0c",
                "b97ccece836d8cc9c5033711991d9b12af6148242462076be1743441075b4879",
            ],
        ),
        (
            TMVP_SB_FOLLOW,
            [64, 96],
            [
                "a24c1335e006362d2b4a4f0d427742870318b774c6536ca2871858ca37894f0c",
                "1a50e3b89f5bf03723ea29e631d4319343b18fa86a76089e9ef2219c42481e15",
            ],
        ),
        (
            MMVD_ILRP,
            [64, 96],
            [
                "e1b4f663110a6144f765cfb198b9cf825b47aa449f02f834dc48e93f5d7cd627",
                "75970fa2d8c1d5ca64d142010edd3d6f6f73d53e55891388cc23af00e962164f",
            ],
        ),
        (
            MMVD_MIXED,
            [64, 96],
            [
                "ec059b1eedad0af38ca38ef57af3c646d1283e09b9ab9f23095de8fc9a2f0a29",
                "943450d02bfe9c7139d1b9fc5e432fceb67cb7b0a507060a78829a2fa8f2dba5",
            ],
        ),
        (
            MMVD_NATIVE,
            [64, 64],
            [
                "ec059b1eedad0af38ca38ef57af3c646d1283e09b9ab9f23095de8fc9a2f0a29",
                "d0f65348dfa423f9d6a682bbfcd8d77d8926c766a3c12865a20799c1af9124d8",
            ],
        ),
        (
            MMVD_HISTORY,
            [64, 96],
            [
                "e1b4f663110a6144f765cfb198b9cf825b47aa449f02f834dc48e93f5d7cd627",
                "3d26a993c998d3f9cfd3fa03887bd76d32c9cc5af34a3f5163fe218454ee4b5a",
            ],
        ),
    ] {
        let mut hashes = [Sha256::new(), Sha256::new()];
        let mut pocs = [Vec::new(), Vec::new()];
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let mut support = LayeredDecodeSupport::default();
        let aus = projected(data);
        for (i, au) in aus.iter().enumerate() {
            let ids = [2 * i, 2 * i + 1];
            let count = au.pictures().len();
            let batches = preflight(&mut support, au, &ids[..count]);
            if i == 1 && data == MMVD_NATIVE {
                for pu in au.pictures() {
                    let seq = pu.config().sequence();
                    assert!(!seq.prefix.sps_ref_pic_resampling_enabled_flag);
                    assert!(seq.sps_mmvd_enabled_flag);
                }
                let lists = &batches[1].batch.references[0].lists;
                assert!(
                    lists
                        .iter()
                        .flatten()
                        .filter(|r| r.active)
                        .all(|r| !r.scale.unwrap().constraints_active)
                );
            }
            let pictures = decoder.decode(au).unwrap();
            assert_eq!(pictures.len(), count);
            for (pu, picture) in au.pictures().zip(pictures) {
                let pic = picture.unwrap();
                let layer = usize::from(pu.layer_id().get());
                pocs[layer].push(pic.poc());
                assert_eq!(pic.bit_depth(), 10);
                assert_eq!(pic.size(), (sides[layer], sides[layer]));
                assert_eq!(pic.chroma_format(), VvcChromaFormat::Yuv420);
                assert_eq!(
                    pic.hash_checks().collect::<Vec<_>>(),
                    [HashCheck::Compared {
                        method: HashMethod::Md5,
                        y: true,
                        chroma: Some([true, true]),
                    }]
                );
                if !pu.is_output_layer() {
                    assert_eq!(pic.block_map(), Err(BlockMapError::Disabled));
                } else if i > 0 || !pu.is_independent_layer() {
                    assert!(!pic.block_map().unwrap().units().is_empty());
                }
                hash_samples(&mut hashes[layer], &pic);
            }
        }
        if [
            TMVP_MIXED,
            TMVP_SUBBLOCK,
            TMVP_GRID,
            TMVP_SB_ILRP,
            TMVP_SB_L0,
            TMVP_SB_MER,
            TMVP_SB_SPLIT,
            TMVP_SB_QUARTER,
        ]
        .contains(&data)
        {
            assert_eq!(pocs, [vec![0, 4, 2, 1, 3], vec![0, 4, 2, 1, 3]]);
        } else if [TMVP_SB_PRECISION, TMVP_SB_FOLLOW].contains(&data) {
            assert_eq!(pocs, [vec![0, 4, 2, 1, 3, 5], vec![0, 4, 2, 1, 3, 5]]);
        } else if data == TMVP_LOCAL {
            assert_eq!(pocs, [vec![0], vec![0, 4, 2, 1, 3]]);
        } else if [MIXED_ILRP, MMVD_ILRP, MMVD_MIXED, MMVD_NATIVE, MMVD_HISTORY].contains(&data) {
            assert_eq!(pocs, [vec![0, 4], vec![0, 4, 2, 1, 3]]);
        } else {
            assert_eq!(pocs, [vec![0, 1, 2], vec![0, 1, 2]]);
        }
        assert_eq!(
            hashes.map(|hash| format!("{:x}", hash.finalize())),
            expected
        );
    }
}

fn hash_samples(hash: &mut Sha256, picture: &Picture) {
    for channel in 0..3 {
        for row in picture.rows(channel) {
            for sample in row {
                hash.update(sample.to_le_bytes());
            }
        }
    }
}

fn verified(pictures: Vec<Option<Picture>>) {
    for picture in pictures {
        assert_eq!(
            picture.unwrap().hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]
        );
    }
}

#[test]
fn a_layered_suffix_is_available_after_its_pu_and_survives_an_unrelated_layer() {
    let lower = suffix::lmcs(&ILRP[430..448], 0, 1, 0);
    let upper = suffix::lmcs(&ILRP[430..448], 1, 1, 0);
    // A lower suffix before the upper IDR replaces its prefix. Alternatively
    // the upper IDR delivers its own suffix only after that picture.
    for (bytes, layer) in [
        (
            [&ILRP[..371], &lower, &ILRP[371..430], &ILRP[448..]].concat(),
            0,
        ),
        ([&ILRP[..562], &upper, &ILRP[562..]].concat(), 1),
    ] {
        let aus = projected(&bytes);
        assert_eq!(aus[0].required_suffix_aps().count(), 0);
        let mut decoder = LayeredDecoder::default();
        verified(decoder.decode(&aus[0]).unwrap());
        for au in &aus[1..] {
            let deps: Vec<_> = au
                .required_suffix_aps()
                .map(|(i, set)| (i, set.header().nuh_layer_id.get(), set.parameter_set_id()))
                .collect();
            assert_eq!(deps, [(1, layer, Some(1))]);
            verified(decoder.decode(au).unwrap());
        }
    }
}

#[test]
fn a_hidden_suffix_needs_its_complete_original_au_even_across_an_idr() {
    for delayed in [false, true] {
        let bytes = suffix::from_hidden(delayed);
        let aus = projected(&bytes);
        assert_eq!(aus.len(), 6);
        let first_use = 3 + usize::from(delayed);
        assert!(aus[3].starts_cvs());
        assert_eq!(aus[2].required_suffix_aps().count(), 0);
        assert_eq!(aus[first_use].required_suffix_aps().next().unwrap().0, 1);
        let mut decoder = LayeredDecoder::default();
        for au in &aus {
            verified(decoder.decode_without_block_maps(au).unwrap());
        }
        // A fresh assembler has the same bytes, but no delivery continuity.
        // Explicit reselection also cannot skip the first AUs of a reader.
        let other = projected(&bytes);
        if delayed {
            decoder.reselect(|_, _| true);
            verified(decoder.decode(&other[3]).unwrap());
        }
        assert!(matches!(
            failure(decoder.decode(&other[first_use]), Some(1)),
            DecodeError::MissingReference
        ));
        assert!(matches!(
            failure(decoder.decode(&other[first_use + 1]), None),
            DecodeError::MissingReference
        ));
    }
    let damaged = projected(&suffix::damaged_producer());
    let mut decoder = LayeredDecoder::default();
    for au in &damaged[..2] {
        verified(decoder.decode(au).unwrap());
    }
    assert!(matches!(
        failure(decoder.decode(&damaged[2]), Some(1)),
        DecodeError::Backend(_)
    ));
    assert!(matches!(
        failure(decoder.decode(&damaged[3]), Some(1)),
        DecodeError::MissingReference
    ));
    verified(decoder.decode(&damaged[0]).unwrap());
}

#[test]
fn a_reselected_parameter_snapshot_does_not_establish_suffix_delivery() {
    let [first, next] = suffix::temporal_switch(0);
    let units = VvcAnnexB::decode_exact(first.as_slice()).unwrap();
    let param = &units.units()[13].nal;
    let first = projected(&first);
    let next = seeded(&next, std::slice::from_ref(param));
    for keep in [false, true] {
        let mut decoder = LayeredDecoder::default();
        let mut support = LayeredDecodeSupport::default();
        preflight(&mut support, &first[0], &[0, 1]);
        verified(decoder.decode(&first[0]).unwrap());
        let retained = |kind, id| keep && kind == codec_vvc::VvcApsType::Lmcs && id == 2;
        decoder.reselect(retained);
        support.reselect(retained);
        for (i, au) in next.iter().enumerate() {
            let ids = [2 * i + 2, 2 * i + 3];
            let status = support
                .advance(au, &ids[..au.pictures().len()], |_, _| unreachable!())
                .unwrap();
            if !keep && i == 1 {
                for error in [
                    failure(status.support, Some(1)),
                    failure(decoder.decode(au), Some(1)),
                ] {
                    assert!(matches!(error, DecodeError::MissingReference));
                }
                break;
            }
            status.support.unwrap();
            verified(decoder.decode(au).unwrap());
        }
    }
}

#[test]
fn mixed_prediction_requires_the_base_in_the_same_au_and_resets_on_loss() {
    // Keep the AUD, removing layer 0's VCL and suffix hash at POC 4.
    let damaged = projected(&[&MIXED_ILRP[..760], &MIXED_ILRP[893..]].concat());
    let mut decoder = LayeredDecoder::default();
    decoder.decode(&damaged[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode(&damaged[1]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "missing direct reference layer in this AU"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&damaged[2]), None),
        DecodeError::MissingReference
    ));
    let original = projected(MIXED_ILRP);
    assert!(matches!(
        failure(decoder.decode(&original[1]), None),
        DecodeError::MissingReference
    ));
    for au in &original {
        decoder.decode_without_block_maps(au).unwrap();
    }
}

#[test]
fn an_error_in_the_last_pu_discards_the_first_and_every_reference() {
    // Drop CABAC bytes in layer 1 of AU 1, leaving its actual header and
    // final byte intact. The splitter, assembler and DPB still accept it.
    let broken = projected(&[&GROUPED[..764], &GROUPED[779..]].concat());
    let original = projected(GROUPED);
    let mut decoder = LayeredDecoder::default();
    decoder.decode(&broken[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode(&broken[1]), Some(1)),
        DecodeError::Backend(_)
    ));
    assert!(matches!(
        failure(decoder.decode(&broken[2]), None),
        DecodeError::MissingReference
    ));
    decoder.decode(&original[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode(&broken[1]), None),
        DecodeError::MissingReference
    ));
    assert!(matches!(
        failure(decoder.decode(&original[1]), None),
        DecodeError::MissingReference
    ));
    for au in &original {
        assert_eq!(decoder.decode(au).unwrap().len(), 2);
    }
}

#[test]
fn preflight_and_output_order_reject_a_foreign_assembler_even_with_identical_bytes() {
    let first = projected(GROUPED);
    let other = projected(GROUPED);
    let mut support = LayeredDecodeSupport::default();
    preflight(&mut support, &first[0], &[0, 1]);
    for au in [&other[1], &first[1]] {
        assert!(matches!(
            support.advance(au, &[2, 3], |_, _| unreachable!()),
            Err(VvcCodecError::InvalidPicture {
                reason: "missing initial CVSS AU"
            })
        ));
    }
    let restart = preflight(&mut support, &other[0], &[4, 5]);
    assert!(
        restart
            .iter()
            .all(|p| p.batch.before.is_empty() && p.batch.discarded.is_empty())
    );
    preflight(&mut support, &other[1], &[6, 7]);
}

#[test]
fn clearing_only_preflight_keeps_order_and_next_cvss_recovers() {
    let aus = projected(&[GROUPED, GROUPED].concat());
    let mut support = LayeredDecodeSupport::default();
    let mut order = VvcLayeredOutputOrder::default();
    for (i, au) in aus.iter().enumerate() {
        if i == 1 {
            support.invalidate_preflight();
        }
        let ids = [2 * i, 2 * i + 1];
        let status = support.advance(au, &ids, |_, _| unreachable!()).unwrap();
        assert_eq!(status.batches, order.observe_au(au, &ids).unwrap());
        if (1..3).contains(&i) {
            assert!(matches!(
                failure(status.support, None),
                DecodeError::MissingReference
            ));
        } else {
            status.support.unwrap();
        }
        if i == 3 {
            assert!(au.starts_cvs());
            assert_eq!(status.batches[0].batch.before, [0, 1, 2, 3, 4, 5]);
        }
    }
}

#[test]
fn a_preflight_switch_transfers_pending_displays_but_no_old_references() {
    let mut previous = LayeredDecodeSupport::default();
    for (i, au) in projected(GROUPED).iter().enumerate() {
        preflight(&mut previous, au, &[2 * i, 2 * i + 1]);
    }
    let next = projected(ILRP);
    let mut switched = previous.clone();
    switched.reselect(|_, _| false);
    let mut moved =
        LayeredDecodeSupport::from_pending_output(previous.clone().into_pending_output());
    for support in [&mut switched, &mut moved] {
        let start = preflight(support, &next[0], &[6, 7]);
        assert_eq!(start[0].batch.before, [0, 1, 2, 3, 4, 5]);
        assert_eq!(start[0].retained_references, [(6, false)]);
        assert_eq!(
            start[1].batch.references[0].lists[0][0].source.id(),
            Some(6)
        );
        preflight(support, &next[1], &[8, 9]);
    }

    // A single-layer transition can also take over the pending DPB.
    for discard in [false, true] {
        let mut bytes = VTM[..306].to_vec();
        if discard {
            bytes[194] |= 0x08; // sh_no_output_of_prior_pics_flag
        }
        let mut single =
            VvcOutputOrder::from_pending_output(previous.clone().into_pending_output());
        let row = single.observe(&assemble(&bytes)[0], 6).unwrap();
        if discard {
            assert_eq!(row.discarded, [0, 1, 2, 3, 4, 5]);
            assert!(row.before.is_empty());
        } else {
            assert_eq!(row.before, [0, 1, 2, 3, 4, 5]);
            assert!(row.discarded.is_empty());
        }
        let mut back = LayeredDecodeSupport::from_pending_output(single.into_pending_output());
        let restart = preflight(&mut back, &next[0], &[7, 8]);
        assert!(restart[0].batch.before.is_empty());
    }

    // The inverse switch preserves display order (POCs 3, 7), including
    // when the IDs increase in decoding order.
    let mut single = VvcOutputOrder::default();
    for (id, au) in assemble(VVENC).iter().take(2).enumerate() {
        single.observe(au, id).unwrap();
    }
    let mut back = LayeredDecodeSupport::from_pending_output(single.into_pending_output());
    let restart = preflight(&mut back, &next[0], &[2, 3]);
    assert_eq!(restart[0].batch.before, [1, 0]);
    assert_eq!(restart[0].retained_references, [(2, false)]);

    previous.reselect(|_, _| true);
    assert!(
        previous
            .advance(&next[1], &[6, 7], |_, _| unreachable!())
            .is_err()
    );
    let restart = preflight(&mut previous, &next[0], &[8, 9]);
    assert!(
        restart
            .iter()
            .all(|p| p.batch.before.is_empty() && p.batch.discarded.is_empty())
    );
}

#[test]
fn preflight_forwards_the_order_signal_and_drops_the_failed_au() {
    use codec_vvc::{VvcNaluHeader, VvcNaluType};
    // Add a dependent RAP indication to the last upper P slice.
    // POC 1 in its active list is not the associated IRAP.
    let mut header = VvcNaluHeader::new(VvcNaluType::PrefixSeiNut);
    header.nuh_layer_id = 1.try_into().unwrap();
    let bytes = [
        &GROUPED[..946],
        &[0, 0, 1],
        &header.to_bytes().unwrap(),
        &[145, 0, 0x80],
        &GROUPED[946..],
    ]
    .concat();
    let aus = projected(&bytes);
    let mut support = LayeredDecodeSupport::default();
    preflight(&mut support, &aus[0], &[0, 1]);
    preflight(&mut support, &aus[1], &[2, 3]);
    let mut at = None;
    let result = support.advance(&aus[2], &[4, 5], |id, signal| at = Some((id, signal)));
    assert!(result.is_err());
    assert_eq!(at, Some((5, VvcOrderSignal::DependentRap(3))));
    assert!(
        support
            .advance(&aus[1], &[6, 7], |_, _| unreachable!())
            .is_err()
    );
    let restart = preflight(&mut support, &aus[0], &[8, 9]);
    assert!(restart.iter().all(|p| p.batch.before.is_empty()));
}

#[test]
fn a_cold_cra_keeps_skipped_rasl_ids_in_order_without_returning_pixels() {
    use codec_vvc::{VvcNaluHeader, VvcNaluType};
    // Both IDRs become CRA 2 with an inactive STRP to POC 0. Keep
    // their CABAC and hashes. TRAIL 1 becomes RASL 1 on each layer.
    let header = |kind, layer: u8| {
        let mut nalu = VvcNaluHeader::new(kind);
        nalu.nuh_layer_id = layer.try_into().unwrap();
        nalu.to_bytes().unwrap()
    };
    let data = [
        &GROUPED[..199],
        &header(VvcNaluType::CraNut, 0),
        &[0xc4, 0x0a, 0x40, 0x96, 0x37, 0xc0],
        &GROUPED[206..485],
        &header(VvcNaluType::CraNut, 1),
        &[0xc2, 0x02, 0xb0, 0x25, 0x8d, 0xf0],
        &GROUPED[492..652],
        &header(VvcNaluType::RaslNut, 0),
        &GROUPED[654..682],
        &GROUPED[740..744],
        &header(VvcNaluType::RaslNut, 1),
        &GROUPED[746..780],
    ]
    .concat();
    let aus = projected(&data);
    let mut support = LayeredDecodeSupport::default();
    let mut decoder = LayeredDecoder::default();
    preflight(&mut support, &aus[0], &[0, 1]);
    verified(decoder.decode(&aus[0]).unwrap());
    let rasl = preflight(&mut support, &aus[1], &[2, 3]);
    for pu in &rasl {
        assert!(pu.batch.skipped_rasl);
        assert!(pu.retained_references.contains(&(pu.id, false)));
        assert_eq!(
            pu.batch.references[0].collocated,
            Some(VvcReferenceSource::Generated { poc: 0 })
        );
    }
    assert!(decoder.decode(&aus[1]).unwrap().iter().all(Option::is_none));
}

#[test]
fn a_partial_clvss_at_eob_cannot_reuse_the_previous_clvs_picture() {
    use codec_vvc::{VvcNaluHeader, VvcNaluType};
    // EOS only on layer 1. Enable GDR there and recode its second PH
    // with recovery count 1, keeping the P slice's STRP and CABAC.
    let mut eos = VvcNaluHeader::new(VvcNaluType::EosNut);
    eos.nuh_layer_id = 1.try_into().unwrap();
    let mut gdr = VvcNaluHeader::new(VvcNaluType::GdrNut);
    gdr.nuh_layer_id = eos.nuh_layer_id;
    let mut data = [
        &GROUPED[..642],
        &[0, 0, 1],
        &eos.to_bytes().unwrap(),
        &GROUPED[642..744],
        &gdr.to_bytes().unwrap(),
        &[0xd9, 0, 0xab, 0x41, 0x14, 0x0d, 0xe0],
        &GROUPED[752..780],
    ]
    .concat();
    data[340] |= 0x80;
    for eob in [false, true] {
        if eob {
            data.extend([0, 0, 1]);
            data.extend(VvcNaluHeader::new(VvcNaluType::EobNut).to_bytes().unwrap());
        }
        let aus = projected(&data);
        let mut support = LayeredDecodeSupport::default();
        let mut decoder = LayeredDecoder::default();
        preflight(&mut support, &aus[0], &[0, 1]);
        decoder.decode_without_block_maps(&aus[0]).unwrap();
        let second = preflight(&mut support, &aus[1], &[2, 3]);
        assert!(!aus[1].starts_cvs());
        assert!(!second[0].batch.reset && second[1].batch.reset);
        assert!(second[0].retained_references.contains(&(1, false)));
        let refs = &second[1].batch.references[0];
        assert_eq!(
            refs.collocated,
            Some(VvcReferenceSource::Generated { poc: 0 })
        );
        assert_eq!(refs.collocated, Some(refs.lists[0][0].source));
        assert_eq!(second[1].retained_references.is_empty(), eob);
        assert!(!second[1].retained_references.contains(&(1, false)));
        decoder.decode_without_block_maps(&aus[1]).unwrap();
    }
}

#[test]
fn a_preflight_failure_still_returns_the_complete_committed_order() {
    // ALF in the first scaled PU is unsupported. Indexing must still
    // have exactly the same hidden pictures, references and outputs.
    let scaled = projected(SPATIAL);
    let mut order = VvcLayeredOutputOrder::default();
    let mut support = LayeredDecodeSupport::default();
    for (i, au) in scaled.iter().enumerate() {
        let ids = [2 * i, 2 * i + 1];
        let ids = &ids[..au.pictures().len()];
        let status = support.advance(au, ids, |_, _| unreachable!()).unwrap();
        assert_eq!(status.batches, order.observe_au(au, ids).unwrap());
        if i == 0 {
            assert!(matches!(
                failure(status.support, Some(1)),
                DecodeError::Unsupported("reference picture resampling")
            ));
        } else {
            assert!(matches!(
                failure(status.support, None),
                DecodeError::MissingReference
            ));
        }
    }
    preflight(&mut support, &projected(ILRP)[0], &[47, 2]);
    let mut decoder = LayeredDecoder::default();
    assert!(matches!(
        failure(decoder.decode(&scaled[0]), Some(1)),
        DecodeError::Unsupported("reference picture resampling")
    ));
    assert!(matches!(
        failure(decoder.decode(&scaled[1]), None),
        DecodeError::MissingReference
    ));
}

#[test]
fn a_dependent_ilrp_reads_the_middle_picture_in_this_au_on_both_lists() {
    let aus = projected(CHAIN);
    let mut support = LayeredDecodeSupport::default();
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut hashes = [Sha256::new(), Sha256::new(), Sha256::new()];
    for (i, au) in aus.iter().enumerate() {
        let ids = [i * 3, i * 3 + 1, i * 3 + 2];
        let batches = preflight(&mut support, au, &ids);
        let upper = au.pictures().nth(2).unwrap();
        assert_eq!(upper.direct_reference(0).unwrap().layer_id.get(), 2);
        assert_ne!(
            upper.picture_header().ph_temporal_mvp_enabled_flag,
            Some(true)
        );
        for list in &batches[2].batch.references[0].lists {
            assert_eq!(list.len(), 1);
            assert!(list[0].active);
            assert_eq!(list[0].source.id(), Some(ids[1]));
        }
        let pictures = decoder.decode(au).unwrap();
        assert_eq!(pictures.len(), 3);
        for (picture, hash) in pictures.iter().zip(&mut hashes) {
            hash_samples(hash, picture.as_ref().unwrap());
        }
        verified(pictures);
    }
    // DecoderApp -p 0 for the hidden base and -p 2 for both output layers.
    assert_eq!(
        hashes.map(|h| format!("{:x}", h.finalize())),
        [
            CHAIN_LOWER[0],
            CHAIN_LOWER[1],
            "cdc829ca5a5dbb2723e953bf5c7302d2644dcb8e32cabbd97e3c0c6a65020771",
        ]
    );
}

#[test]
fn dependent_colpic_uses_the_signalled_slot_and_both_direct_layer_bindings() {
    for data in [
        CHAIN_TMVP,
        CHAIN_LISTS,
        CHAIN_COL,
        CHAIN_SBCOL,
        CHAIN_AFFINE,
        AFFINE_SHIFT,
        AFFINE_LATER,
        AFFINE_PAIRS,
        AFFINE_INHERITED,
        AFFINE_ABOVE,
        AFFINE_PROJECTED,
    ] {
        let aus = projected(data);
        let mut support = LayeredDecodeSupport::default();
        for (i, au) in aus.iter().enumerate() {
            let ids = [3 * i, 3 * i + 1, 3 * i + 2];
            let batches = preflight(&mut support, au, &ids);
            let upper = au.pictures().nth(2).unwrap();
            if matches!(
                data,
                AFFINE_LATER | AFFINE_PAIRS | AFFINE_INHERITED | AFFINE_ABOVE | AFFINE_PROJECTED
            ) {
                let seq = upper.config().sequence();
                assert_eq!(seq.sps_sbtmvp_enabled_flag, Some(true));
                assert_eq!(seq.sps_five_minus_max_num_subblock_merge_cand, Some(0));
                assert_eq!(
                    seq.sps_6param_affine_enabled_flag,
                    Some(data == AFFINE_LATER)
                );
                assert_eq!(seq.sps_affine_prof_enabled_flag, Some(true));
            }
            assert_eq!(
                upper.slices()[0].collocated_reference(upper.picture_header()),
                Some((1, 0))
            );
            let refs = &batches[2].batch.references[0];
            let middle = &batches[1].batch.references[0];
            let local = i > 0 && data == CHAIN_TMVP;
            assert_eq!(refs.collocated, Some(refs.lists[1][0].source));
            assert_eq!(
                refs.collocated.unwrap().id(),
                Some(if local { ids[2] - 3 } else { ids[1] })
            );
            let all_ilrp = data != CHAIN_TMVP && data != CHAIN_LISTS;
            assert_eq!(
                middle.lists[0][usize::from(!all_ilrp && i > 0)].source.id(),
                Some(ids[0])
            );
            if all_ilrp {
                // Both upper slots point to the same middle PU. Its own
                // zero-distance ILRP has a different physical identity.
                for list in &refs.lists {
                    assert_eq!(list.len(), 1);
                    assert!(list[0].active);
                    assert_eq!(list[0].source.id(), Some(ids[1]));
                }
                assert_ne!(refs.collocated, Some(middle.lists[0][0].source));
            } else if i == 1 {
                // L0[0] and L1[0] differ only in the explicit RPL. Both
                // local and inter-layer sources are active in both streams.
                assert_eq!(refs.lists[0][0].source.id(), Some(ids[2] - 3));
                assert_ne!(refs.collocated, Some(refs.lists[1][1].source));
                assert_eq!(refs.lists[0][1].source.id(), Some(ids[1]));
            }
        }
    }
}

fn without_suffix_sei(data: &[u8]) -> Vec<VvcLayeredAccessUnit> {
    let stream = VvcAnnexB::decode_exact(Bytes::copy_from_slice(data)).unwrap();
    let mut clean = data.to_vec();
    for unit in stream.units().iter().rev() {
        if unit.nal.header().nal_unit_type == codec_vvc::VvcNaluType::SuffixSeiNut {
            clean.drain(unit.packet.clone());
        }
    }
    projected(&clean)
}

#[test]
fn dependent_motion_matches_vtm_with_or_without_prerequisite_maps() {
    let mixed = [
        "8ed91eb9c14b03068440e0b240711a4a39e973860bf89717e02f058c03f369f7",
        "27bcfc48bf6a2e0c848fc6d12acb12e2da79e67041a68a1fa42a95e0cf7d24c5",
    ];
    let qp31 = [
        "5af62e6ea4f07d91fb88950329e1ccd075bb654c5935fa574526c91e7cde5451",
        "f93e3b0529c5f9c06104c4c195260428078d2b88a7f5437904920b9fb16e1c2f",
    ];
    let above = [
        "ae82210388b6e0f5be23a4595756b09cbb56e5190eed6e0403de5c118c8175df",
        "12618e9c6e7c0994d35b7ba59a7c3cf5b979e60f1ff7649a566eab84fc1d649a",
    ];
    for (data, [base_hash, middle_hash], upper_hash) in [
        (
            CHAIN_TMVP,
            mixed,
            "5a1ec2a8cf91f033b185d07dc0a14e906d5868ed9a39eb98a305cd5abdc4672b",
        ),
        (
            CHAIN_LISTS,
            mixed,
            "a6bb957eb7b475a9398b95b142211028c0b51109441dc9e529a607fe98ac5648",
        ),
        (
            CHAIN_MULTI,
            CHAIN_LOWER,
            "304c93bfbf1b4e592ffd1bdb93381fe8b8e36dc113db418c88c14ac10297e462",
        ),
        (
            CHAIN_COL,
            CHAIN_LOWER,
            "2e6ecbd9099bfc9365fbeb530635b41a608c7dd75690ef11b68940367753cd08",
        ),
        (
            CHAIN_SBCOL,
            [
                "82895998e01ba4051f320ad3fcbd1848ae9665ffff5089245ce91f984fd9e15f",
                "c5dbeea0fbdb860dd02b2b2ca4848492fc2d3e19bf3307f084028feb627f6595",
            ],
            "6f4bbad31b89e00b727a40aa75bde405e2c8e2284a8c7d8be327d4ad381cebab",
        ),
        (
            CHAIN_AFFINE,
            [
                "4e30a3ea44cb045f2c22d7a94c5fb073a9cdc21fe6e966b96fe41d708163f67b",
                "d9a51448098b82b5cee7a7e1ebae8e029d879cc86234360cfc701c655524ed19",
            ],
            "a7dc69f308a4e84d001f17f90f81cf14657f93f317b205da0b755e1b99ddf64e",
        ),
        (
            AFFINE_SHIFT,
            [
                "dd178ba3ceebdf780427a0fb3fcec4ab43ca0cdf08d4ce6361c662cced167131",
                "391f7c9cb5d7750cbbb28447c25ad780f766b01c9dfd43a0d8ffdf45b13170b3",
            ],
            "5907a640feb84517ca20120b858f3d4b9883f90f590c2a3af8d6368be49ad94f",
        ),
        (
            AFFINE_LATER,
            qp31,
            "78bdffd70bb910abd24363602aaea8a81bb4e13a43f1df126460dc7deb6baee9",
        ),
        (
            AFFINE_PAIRS,
            [
                "403d88497c89a489aa587eae2d0eb228461ff8a492edd924bf863164d42bb962",
                "884bd7ad75198a99a6251b2e8d794791d1220548133824375f4a9a6f11103115",
            ],
            "f56842557487e0b62fee90108537a577709881be6f44615f348e8557ff3548e1",
        ),
        (
            AFFINE_INHERITED,
            qp31,
            "086fb1930193ffabe46c153ee1ee130634e35412c810321775341c1d19cb9713",
        ),
        (
            AFFINE_PROJECTED,
            above,
            "8f29eb84cff0a5013eb586762ac38601e4a24b17078e6702779401ced3ef2b65",
        ),
        (
            AFFINE_ABOVE,
            above,
            "8115fca2a6a523907e2f1469defa54943b7b12c703dc40f664a45faba1b2a345",
        ),
    ] {
        let aus = projected(data);
        let no_hash = without_suffix_sei(data);
        assert_eq!((aus.len(), no_hash.len()), (3, 3));
        for (first_map, budget, check_hash) in [
            (0, 1 << 20, true),
            (0, 0, true),
            (aus.len(), 1 << 20, true),
            (2, 1 << 20, true),
            (aus.len(), 1 << 20, false),
        ] {
            let mut decoder = LayeredDecoder::with_block_maps(budget);
            let mut hashes = [Sha256::new(), Sha256::new(), Sha256::new()];
            let aus = if check_hash { &aus } else { &no_hash };
            for (i, au) in aus.iter().enumerate() {
                let pictures = if i < first_map {
                    decoder.decode_without_block_maps(au)
                } else {
                    decoder.decode(au)
                }
                .unwrap();
                for (pic, hash) in pictures.iter().zip(&mut hashes) {
                    hash_samples(hash, pic.as_ref().unwrap());
                }
                let upper = pictures[2].as_ref().unwrap();
                // VTM D_REC_CB_LUMA_LF. At (24,8) the GPM edge changes
                // 359/353 to 354/358. At (32,48) the edge inside the
                // nonuniform SbCol changes 371/362 to 367/366. These
                // samples survive the remaining filters unchanged.
                if data == CHAIN_COL {
                    let (x, y, pair) = [
                        (24, 8, [354, 358]),
                        (32, 48, [367, 366]),
                        (8, 16, [210, 302]),
                    ][i];
                    assert_eq!(upper.rows(0).nth(y).unwrap()[x - 1..=x], pair);
                } else if data == CHAIN_SBCOL {
                    let pair = [[736, 758], [746, 729], [728, 566]][i];
                    assert_eq!(upper.rows(0).nth(32).unwrap()[39..=40], pair);
                } else if i == 0 && data == CHAIN_AFFINE {
                    // D_REC_CB_LUMA after inverse LMCS → D_REC_CB_LUMA_LF.
                    // The affine CU's right edge changes 534/537 to 532/539.
                    assert_eq!(upper.rows(0).nth(33).unwrap()[51..=52], [532, 539]);
                    assert_eq!(upper.rows(0).nth(32).unwrap()[44], 359);
                } else if i == 0 && data == AFFINE_SHIFT {
                    // Its top edge at x = 8 changes 230/228 to 227/229.
                    assert_eq!(upper.rows(0).nth(47).unwrap()[8], 227);
                    assert_eq!(upper.rows(0).nth(48).unwrap()[8], 229);
                } else if i == 0 && data == AFFINE_PAIRS {
                    // The left edge of Const6 changes 299/300 to
                    // 298/301. The right edge of Const5 changes
                    // 431/433 to 430/434. Both survive the later filters.
                    assert_eq!(upper.rows(0).nth(20).unwrap()[39..=40], [298, 301]);
                    assert_eq!(upper.rows(0).nth(36).unwrap()[23..=24], [430, 434]);
                    assert_eq!(upper.rows(0).nth(16).unwrap()[40], 289);
                    assert_eq!(upper.rows(0).nth(36).unwrap()[16], 402);
                } else if i == 0 && data == AFFINE_INHERITED {
                    // Bottom of the inherited block, 274/272 before filtering.
                    assert_eq!(upper.rows(0).nth(47).unwrap()[60], 272);
                    assert_eq!(upper.rows(0).nth(48).unwrap()[60], 274);
                } else if i == 0 && data == AFFINE_ABOVE {
                    // Right of the first inherited block, then the second
                    // block's top edge. VTM had 310/319 and 295/294 before DBF.
                    assert_eq!(upper.rows(0).nth(11).unwrap()[39..=40], [312, 317]);
                    assert_eq!(upper.rows(0).nth(15).unwrap()[34], 294);
                    assert_eq!(upper.rows(0).nth(16).unwrap()[34], 295);
                } else if i == 0 && data == AFFINE_LATER {
                    // Zero affine padding still has a CU boundary.
                    assert_eq!(upper.rows(0).next().unwrap()[27..=28], [368, 372]);
                } else if i == 1 && data == AFFINE_LATER {
                    // Internal edge of the explicit six-parameter CU.
                    assert_eq!(upper.rows(0).nth(9).unwrap()[7..=8], [147, 153]);
                    assert_eq!(upper.rows(0).next().unwrap()[36], 276);
                }
                if i < first_map {
                    assert_eq!(upper.block_map(), Err(BlockMapError::Disabled));
                } else if budget == 0 {
                    assert_eq!(upper.block_map(), Err(BlockMapError::BudgetExceeded));
                } else {
                    let middle = pictures[1].as_ref().unwrap().block_map().unwrap();
                    let top = upper.block_map().unwrap();
                    let mv = |ref_idx, poc, dx_16| {
                        Some(Translation {
                            ref_idx,
                            reference: VvcReferenceSource::Picture { id: (), poc },
                            dx_16,
                            dy_16: 0,
                        })
                    };
                    if data == CHAIN_MULTI {
                        check_multiple_ilrps(top, i);
                    } else if data == CHAIN_COL || data == CHAIN_SBCOL {
                        check_sbcol(top, i, data == CHAIN_SBCOL);
                    } else if data == CHAIN_AFFINE || data == AFFINE_SHIFT {
                        check_affine(middle, top, i, data == AFFINE_SHIFT);
                    } else if data == AFFINE_PAIRS || data == AFFINE_LATER {
                        check_pairs_and_padding(top, i, data == AFFINE_PAIRS);
                    } else if matches!(data, AFFINE_INHERITED | AFFINE_ABOVE) {
                        check_inherited(top, i, data == AFFINE_ABOVE);
                    } else if data == AFFINE_PROJECTED {
                        if i == 0 {
                            check_sbcol_before_affine(top);
                        }
                    } else if i == 0 {
                        // VTM D_BLOCK_STATISTICS_ALL. At (12,0) the bottom-right
                        // candidate is intra. The centre's L0[0] supplies both
                        // long-term vectors, without scaling by a zero distance.
                        assert_eq!(middle.at(16, 32).unwrap().motion, InterMotion::NotInter);
                        assert_eq!(
                            middle.at(16, 16).unwrap().motion,
                            InterMotion::Translational([mv(0, 0, 16), None])
                        );
                        assert_eq!(
                            top.at(12, 0).unwrap().motion,
                            InterMotion::Translational([mv(0, 0, 16); 2])
                        );
                    } else if data == CHAIN_LISTS {
                        // The middle block uses an STRP at POC 1, then
                        // the ILRP at POC 2. L0 and L1 request opposite
                        // long-term flags. Only one candidate survives.
                        let (x, y, slot, poc, dx, motion) = if i == 1 {
                            (0, 0, 0, 0, 48, [mv(0, 0, 48), None])
                        } else {
                            (32, 16, 1, 2, 16, [None, mv(0, 2, 16)])
                        };
                        assert_eq!(
                            middle.at(32, if i == 1 { 0 } else { 32 }).unwrap().motion,
                            InterMotion::Translational([mv(slot, poc, dx), None])
                        );
                        assert_eq!(
                            top.at(x, y).unwrap().motion,
                            InterMotion::Translational(motion)
                        );
                    } else if i == 1 {
                        // Local ColPic, explicit AMVP for the second slot.
                        let cu = top.at(32, 32).unwrap();
                        assert!(!cu.merge);
                        assert_eq!(cu.motion, InterMotion::Translational([mv(1, 1, 16), None]));
                    }
                }
                if check_hash {
                    verified(pictures);
                } else {
                    for picture in pictures {
                        assert!(picture.unwrap().hash_checks().next().is_none());
                    }
                }
            }
            // DecoderApp -p 0 and -p 2, every little-endian 10-bit sample.
            assert_eq!(
                hashes.map(|hash| format!("{:x}", hash.finalize())),
                [base_hash, middle_hash, upper_hash]
            );
        }
    }
}

// VTM D_BLOCK_STATISTICS_ALL. Check every 4×4 position and the
// signalled slot in each list. GPM has no single vector for the CU.
fn check_multiple_ilrps(top: &BlockMap, i: usize) {
    let vector = |ref_idx, dx_16, dy_16| {
        Some(Translation {
            ref_idx,
            reference: VvcReferenceSource::Picture {
                id: (),
                poc: i as i32,
            },
            dx_16,
            dy_16,
        })
    };
    let uni = |slot, dx, dy| InterMotion::Translational([vector(slot, dx, dy), None]);
    let bi = |dx| InterMotion::Translational([vector(1, dx, 0); 2]);
    for y in (0..64).step_by(4) {
        for x in (0..64).step_by(4) {
            let expected = match (i, x, y) {
                (0, 0..8, 0..32) => bi(0),
                (0, 8..12, 0..32) => uni(1, -16, 0),
                (0, 24..32, 0..32) | (0, 0..32, 32..40) => InterMotion::Geometric,
                (0, ..) => bi(16),
                // §8.5.2.9. At (0,32) a layer-0 HMVP entry is not a
                // candidate for layer 2, even though both POCs are 1.
                (1, _, 32..) => uni(1, 16, 0),
                (1, 16..32, 0..16) => InterMotion::Geometric,
                (1, 0..32, 16..) | (1, _, 24..) => InterMotion::NotInter,
                (1, ..) => uni(0, 32, -16),
                // §8.5.2.10 uses DiffPicOrderCnt for spatial AMVP.
                // The right half can use a neighbour from the other layer.
                (2, 32.., _) => uni(0, 32, 0),
                (2, _, 12..16) => uni(1, -16, 0),
                (2, 0..16, 16..48) => InterMotion::Geometric,
                (2, 16..32, 16..48) => InterMotion::NotInter,
                (2, ..) => uni(1, 16, 0),
                _ => unreachable!(),
            };
            assert_eq!(
                top.at(x, y).unwrap().motion,
                expected,
                "POC {i} at ({x},{y})"
            );
        }
    }
}

// VTM D_BLOCK_STATISTICS_ALL, MotionBufL0/L1 in sixteenths, before DBF.
fn check_sbcol(top: &BlockMap, i: usize, fine: bool) {
    let mut cells = 0;
    for cu in top
        .units()
        .iter()
        .filter(|cu| cu.motion == InterMotion::Subblock)
    {
        let r = cu.rect;
        assert!(cu.merge);
        assert_eq!(cu.skip, fine && !(i == 0 && r.x == 32 && r.y == 0));
        for y in (r.y..r.y + r.height).step_by(4) {
            for x in (r.x..r.x + r.width).step_by(4) {
                let (dx_16, dy_16) = if fine {
                    let dx = [
                        [0, 0, -12, -12],
                        [0, 0, -12, -12],
                        [16, 16, 2, -5],
                        [16, 16, 9, 2],
                    ];
                    (dx[(y / 16) as usize][(x / 16) as usize], 0)
                } else if i == 0 || x >= 32 {
                    (16, 0)
                } else if y >= 40 {
                    (16, 128)
                } else {
                    (-16, 0)
                };
                let mv = Translation {
                    ref_idx: 0,
                    reference: VvcReferenceSource::Picture {
                        id: (),
                        poc: i as i32,
                    },
                    dx_16,
                    dy_16,
                };
                assert_eq!(
                    top.subblock_at(x, y),
                    Some([Some(mv); 2]),
                    "POC {i} at {x},{y}"
                );
                cells += 1;
            }
        }
    }
    let counts = if fine { [240, 256, 256] } else { [80, 224, 0] };
    assert_eq!(cells, counts[i]);
    if !fine && i != 1 {
        // At POC 0 the two GPM partitions use L0[0], +16 and −16.
        // Inserting the LT candidate shifts the second merge index.
        let (x, y, w, h) = if i == 0 {
            (24, 0, 8, 32)
        } else {
            (0, 16, 16, 32)
        };
        let cu = top.at(x, y).unwrap();
        assert_eq!(cu.motion, InterMotion::Geometric);
        assert_eq!((cu.rect.width, cu.rect.height), (w, h));
        assert!(top.subblock_at(x, y).is_none());
    }
}

fn direct_vector(i: usize) -> impl Fn(i32, i32) -> Option<Translation> {
    move |dx_16, dy_16| {
        Some(Translation {
            ref_idx: 0,
            reference: VvcReferenceSource::Picture {
                id: (),
                poc: i as i32,
            },
            dx_16,
            dy_16,
        })
    }
}

// VTM D_BLOCK_STATISTICS_ALL. Both slots on the upper layer name the
// same direct ILRP. Only the first QP 27 CU uses both slots for SbCol.
fn check_affine(middle: &BlockMap, top: &BlockMap, i: usize, shifted: bool) {
    let vector = direct_vector(i);
    let (x, y, height, left, right, next, later) = if shifted {
        (8, 48, 16, -88, -72, (16, 48, -64), [-80, -64])
    } else {
        (44, 32, 8, 30, 42, (44, 40, 24), [48, 32])
    };
    let uni = |dy| InterMotion::Translational([vector(0, dy), None]);
    if i != 0 {
        assert_eq!(top.at(x, y).unwrap().motion, uni(later[i - 1]));
        return;
    }
    let both = [vector(16, 0); 2];
    if shifted {
        // SbCol consumes index 0. The bottom right lies outside the
        // picture, so only the spatial control points feed Const1.
        assert_eq!(
            middle.at(8, 48).unwrap().motion,
            InterMotion::Translational(both)
        );
    } else {
        for pos in [(48, 32), (48, 40)] {
            assert_eq!(
                middle.at(pos.0, pos.1).unwrap().motion,
                InterMotion::NotInter
            );
        }
        for y in (32..64).step_by(4) {
            for x in [32, 36] {
                assert_eq!(top.subblock_at(x, y), Some(both));
            }
        }
    }
    let cu = top.at(x, y).unwrap();
    assert!(cu.skip && cu.merge);
    assert_eq!(cu.motion, InterMotion::Subblock);
    assert_eq!(
        (cu.rect.x, cu.rect.y, cu.rect.width, cu.rect.height),
        (x, y, 8, height)
    );
    for row in (y..y + height).step_by(4) {
        for (col, dy) in [(x, left), (x + 4, right)] {
            assert_eq!(top.subblock_at(col, row), Some([vector(0, dy), None]));
        }
    }
    let following = top.at(next.0, next.1).unwrap();
    assert!(following.merge);
    assert_eq!(following.motion, uni(next.2));
}

// VTM D_BLOCK_STATISTICS_ALL. L0[0] and L1[0] both refer to this
// AU's middle picture. All values below are in sixteenths of a sample.
fn check_pairs_and_padding(top: &BlockMap, i: usize, pairs: bool) {
    let vector = direct_vector(i);
    let uni = |dx, dy| InterMotion::Translational([vector(dx, dy), None]);
    let zero = [vector(0, 0); 2];
    let affine = |x, y, width, height, skip, merge| {
        let cu = top.at(x, y).unwrap();
        let r = cu.rect;
        assert_eq!((r.x, r.y, r.width, r.height), (x, y, width, height));
        assert_eq!((cu.skip, cu.merge), (skip, merge));
        assert_eq!(cu.motion, InterMotion::Subblock);
    };
    if i != 0 {
        if pairs {
            assert_eq!(
                top.at(0, 0).unwrap().motion,
                InterMotion::Translational(zero)
            );
            return;
        }
        // Explicit L0 AMVP, predictor 1. Six-parameter control points
        // have zero X and Y = (−104,88,−104), then (−104,92,−108).
        affine(0, 0, 64, 64, false, false);
        for y in (0..64u32).step_by(4) {
            for x in (0..64u32).step_by(4) {
                let (cx, cy) = (x as i32 + 2, y as i32 + 2);
                let value = -104 * 16 + 49 * cx - cy;
                let dy = if i == 1 {
                    -104 + 3 * cx
                } else {
                    value.signum() * ((value.abs() + 7) >> 4)
                };
                assert_eq!(top.subblock_at(x, y), Some([vector(0, dy), None]));
            }
        }
        return;
    }
    let (x0, y0, w, h) = if pairs {
        // Four parameters only. The coded lists start with SbCol,
        // then Const5 and Const6. The walker lacks that first slot.
        assert_eq!(top.at(39, 15).unwrap().motion, uni(-80, 0));
        assert_eq!(top.at(39, 23).unwrap().motion, uni(-48, 0));
        assert_eq!(top.at(15, 35).unwrap().motion, uni(0, 80));
        assert_eq!(top.at(23, 35).unwrap().motion, uni(0, 48));
        affine(40, 16, 8, 8, true, true);
        affine(16, 36, 8, 8, true, true);
        for dx in [0, 4] {
            for dy in [0, 4] {
                let (u, v) = (4 * dy as i32, 4 * dx as i32);
                assert_eq!(
                    top.subblock_at(40 + dx, 16 + dy),
                    Some([vector(-72 + u, -8 - v), None])
                );
                assert_eq!(
                    top.subblock_at(16 + dx, 36 + dy),
                    Some([vector(8 + u, 72 - v), None])
                );
            }
        }
        assert_eq!(top.at(40, 24).unwrap().motion, uni(-48, 0));
        assert_eq!(top.at(16, 44).unwrap().motion, uni(32, 80));
        (32, 32, 16, 8)
    } else {
        // At the top edge only the left pair survives. Coded index
        // 2 follows SbCol and Const6. The next CU merges the zero pair.
        assert_eq!(top.at(27, 0).unwrap().motion, uni(0, -32));
        assert_eq!(
            top.at(36, 0).unwrap().motion,
            InterMotion::Translational(zero)
        );
        (28, 0, 8, 64)
    };
    affine(x0, y0, w, h, false, true);
    for y in (y0..y0 + h).step_by(4) {
        for x in (x0..x0 + w).step_by(4) {
            assert_eq!(top.subblock_at(x, y), Some(zero));
        }
    }
}

// VTM D_BLOCK_STATISTICS_ALL. Check the coded CU boundaries and
// every 4×4 cell, including following CUs that reuse the motion field.
fn check_inherited(top: &BlockMap, i: usize, above: bool) {
    let vector = direct_vector(i);
    let zero = [vector(0, 0); 2];
    if i != 0 {
        let cu = top.at(32, 8).unwrap();
        assert!(cu.merge);
        assert_eq!(cu.motion, InterMotion::Translational(zero));
        return;
    }
    let blocks: &[_] = if above {
        // The two B1 inheritances at (32,8) and (32,16) follow
        // SbCol in the coded list, but occupy native index zero.
        // A further A1 inheritance at (32,32) has zero vectors.
        assert_eq!(
            top.at(40, 16).unwrap().motion,
            InterMotion::Translational([vector(20, 28); 2])
        );
        &[
            (32, 0, 8, 8, true),
            (32, 8, 8, 8, true),
            (32, 16, 8, 16, false),
            (48, 16, 8, 16, true),
            (0, 32, 32, 32, true),
            (32, 32, 32, 32, true),
        ]
    } else {
        // A1 at (31,47) supplies the right CU. The last two
        // blocks are SbCol. The right view must compensate for
        // the left view's +16 predictor exactly once.
        assert_eq!(
            top.at(32, 48).unwrap().motion,
            InterMotion::Translational(zero)
        );
        &[
            (0, 32, 32, 16, true),
            (32, 32, 32, 16, true),
            (0, 56, 32, 8, true),
            (32, 56, 32, 8, true),
        ]
    };
    for &(x0, y0, w, h, skip) in blocks {
        let cu = top.at(x0, y0).unwrap();
        let r = cu.rect;
        assert_eq!((r.x, r.y, r.width, r.height), (x0, y0, w, h));
        assert_eq!(
            (cu.skip, cu.merge, cu.motion),
            (skip, true, InterMotion::Subblock)
        );
        for y in (y0..y0 + h).step_by(4) {
            for x in (x0..x0 + w).step_by(4) {
                let dx = (x - x0) as i32;
                let dy = (y - y0) as i32;
                let expected = match (above, x0, y0) {
                    (true, 32, 0 | 8 | 16) => [vector(76 - 2 * y as i32, 4 + 2 * dx); 2],
                    (true, 48, 16) => [vector(42 - 3 * dy, 54 + 3 * dx), None],
                    (false, _, 56) => [vector(16, 0); 2],
                    _ => zero,
                };
                assert_eq!(top.subblock_at(x, y), Some(expected), "({x},{y})");
            }
        }
    }
}

#[test]
fn explicit_prof_disable_keeps_the_same_affine_grid_and_changes_luma() {
    // Independent DecoderApp -p 2 runs with only the indicated PH bit
    // set in layer 3 and the original suffix DPHs removed.
    for (data, poc, bit, expected) in [
        (
            CHAIN_AFFINE,
            0,
            25,
            "67f141a35e9a5366dd9cc5e3083cf359722f3f47ca4008c6b4712c94c5433008",
        ),
        (
            AFFINE_PAIRS,
            0,
            25,
            "8ee992cd926f493999c64610ce35c738ab93d346c278945e4daab68f9782a0bd",
        ),
        (
            AFFINE_LATER,
            1,
            24,
            "85b002ab79d0da2c442af4638496d684500363548d36b246be9b2017d4f70b8e",
        ),
    ] {
        check_prof_disabled(data, poc, bit, expected);
    }
}

fn check_prof_disabled(data: &'static [u8], poc: usize, expected_bit: usize, expected_hash: &str) {
    use codec_vvc::{
        VvcNaluHeader,
        access::{VvcSliceContext, VvcSliceHeader},
    };
    use wire_codec::WireInspectWith;
    let original = projected(data);
    let upper = original[poc].pictures().nth(2).unwrap();
    assert_eq!(upper.picture_header().ph_prof_disabled_flag, Some(false));
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(data)).unwrap();
    let nal = stream
        .units()
        .iter()
        .filter(|u| {
            let h = u.nal.header();
            h.nuh_layer_id.get() == 3 && h.nal_unit_type.is_vcl()
        })
        .nth(poc)
        .unwrap();
    let report = VvcSliceHeader::inspect_bytes_with(
        nal.nal.payload().clone(),
        VvcSliceContext {
            config: upper.config(),
            kind: nal.nal.header().nal_unit_type,
            temporal_id: nal.nal.header().temporal_id(),
            picture_header: None,
        },
    );
    assert_eq!(report.parsed.unwrap(), upper.slices()[0]);
    let span = report
        .tree
        .find_by_path("ebsp.rbsp.picture_header_rbsp.ph_prof_disabled_flag")
        .unwrap()
        .span;
    let bit = span.start.to_wire_bits() as usize;
    assert_eq!(
        bit..span.end.to_wire_bits() as usize,
        expected_bit..expected_bit + 1
    );
    let mut bytes = data.to_vec();
    bytes[nal.nal_range.start + VvcNaluHeader::LEN + bit / 8] |= 0x80 >> (bit % 8);
    let aus = without_suffix_sei(&bytes);
    assert_eq!(
        aus[poc]
            .pictures()
            .nth(2)
            .unwrap()
            .picture_header()
            .ph_prof_disabled_flag,
        Some(true)
    );
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut hash = Sha256::new();
    for (i, au) in aus.iter().enumerate() {
        let pics = decoder.decode(au).unwrap();
        let upper = pics[2].as_ref().unwrap();
        assert!(upper.hash_checks().next().is_none());
        let top = upper.block_map().unwrap();
        if data == CHAIN_AFFINE {
            if i == poc {
                assert_eq!(upper.rows(0).nth(32).unwrap()[44], 360);
            }
            check_affine(
                pics[1].as_ref().unwrap().block_map().unwrap(),
                top,
                i,
                false,
            );
        } else {
            if i == poc {
                if data == AFFINE_PAIRS {
                    assert_eq!(upper.rows(0).nth(16).unwrap()[40], 290);
                    assert_eq!(upper.rows(0).nth(36).unwrap()[16], 403);
                } else {
                    assert_eq!(upper.rows(0).next().unwrap()[36], 277);
                }
            }
            check_pairs_and_padding(top, i, data == AFFINE_PAIRS);
        }
        hash_samples(&mut hash, upper);
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected_hash);
}

#[test]
fn each_direct_ilrp_must_match_its_own_layer_picture_and_scaling_window() {
    let native = [1 << 14; 2];
    check_direct_ilrp_bindings(&projected(CHAIN_MULTI), [native; 2]);
    check_direct_ilrp_bindings(
        &without_suffix_sei(&gpm::native_dual_ciip_upper()),
        [native; 2],
    );
    // Q14, rounded once. The upper layer's width is 62 in the first
    // case and 64 in the second. Only layer 0 has a shorter window.
    check_direct_ilrp_bindings(
        &without_suffix_sei(&gpm::scaled_dual_ciip_upper()),
        [[16913, 15872], [16913, 16384]],
    );
    check_direct_ilrp_bindings(
        &without_suffix_sei(&gpm::mixed_dual_ciip_upper(true)),
        [[15872, 16384], native],
    );
}

fn check_direct_ilrp_bindings(aus: &[VvcLayeredAccessUnit], ratios: [[u32; 2]; 2]) {
    let mut support = LayeredDecodeSupport::default();
    let ids = [41, 98, 7];
    let first = preflight(&mut support, &aus[0], &ids);
    let upper = aus[0].pictures().nth(2).unwrap();
    let refs = &first[2].batch.references[0];
    assert_eq!(refs.collocated, None);
    for list in &refs.lists {
        assert_eq!(list.len(), 2);
        for (slot, binding) in list.iter().enumerate() {
            let layer_id = upper.direct_reference(slot as u8).unwrap().layer_id;
            assert_eq!(layer_id.get(), [0, 2][slot]);
            assert!(binding.active);
            assert_eq!(
                binding.target,
                VvcReferenceTarget::InterLayer { layer_id, poc: 0 }
            );
            assert_eq!(
                binding.source,
                VvcReferenceSource::Picture {
                    id: ids[slot],
                    poc: 0
                }
            );
            let scale = binding.scale.unwrap();
            assert_eq!([scale.x, scale.y], ratios[slot]);
            let native = ratios[slot] == [1 << 14; 2];
            assert_eq!(scale.constraints_active, !native);
            assert_eq!(scale.translation, native.then_some([0, 0]));
        }
    }
    preflight(&mut support, &aus[1], &[27, 15, 28]);
}

#[test]
fn multi_ilrp_scaling_windows_must_match_even_at_unit_ratios() {
    // §§7.4.3.5 and 8.3.2. Set explicit left/right offsets (+1, -1)
    // in one PPS. All three pictures and windows are still 64×64.
    let shift = |data: &mut Vec<u8>, offset: usize| {
        assert_eq!(data[offset], 0x08);
        data.splice(offset..=offset, [0x0a, 0x9e]);
    };
    let mut decoder = LayeredDecoder::default();
    let mut equal = CHAIN_DBF.to_vec();
    // Upper, middle, base. Insert in descending byte order so the
    // same offsets also work for the equal-window control.
    for (offset, dx) in [(881, [-2, -2]), (446, [0, 2]), (139, [2, 0])] {
        let mut data = CHAIN_DBF.to_vec();
        shift(&mut data, offset);
        let aus = without_suffix_sei(&data);
        let au = &aus[0];
        let status = LayeredDecodeSupport::default()
            .advance(au, &[0, 1, 2], |_, _| unreachable!())
            .unwrap();
        for list in &status.batches[2].batch.references[0].lists {
            assert_eq!(list.len(), 2);
            for (entry, x) in list.iter().zip(dx) {
                let scale = entry.scale.unwrap();
                assert_eq!([scale.x, scale.y], [1 << 14; 2]);
                assert_eq!(scale.constraints_active, x != 0);
                assert_eq!(scale.translation, Some([x, 0]));
            }
        }
        for error in [
            failure(status.support, Some(2)),
            failure(decoder.decode_without_block_maps(au), Some(2)),
        ] {
            assert!(matches!(
                error,
                DecodeError::Unsupported("multiple inter-layer prediction tools")
            ));
        }
        shift(&mut equal, offset);
    }
    // A real scale in layer 2 must not admit a shifted layer 0.
    let mut mixed = CHAIN_DBF.to_vec();
    mixed.splice(446..454, DBF_LEFT);
    shift(&mut mixed, 139);
    assert!(matches!(
        failure(
            decoder.decode_without_block_maps(&without_suffix_sei(&mixed)[0]),
            Some(2)
        ),
        DecodeError::Unsupported("multiple inter-layer prediction tools")
    ));
    // Moving all three windows together preserves the original VTM DPH.
    verified(
        decoder
            .decode_without_block_maps(&projected(&equal)[0])
            .unwrap(),
    );
}

#[test]
fn deblocking_distinguishes_the_two_direct_layers_even_with_identical_motion() {
    // §8.8.3.5. Both lists use (0,0) on either side of x = 32,
    // with no residual. Comparing POCs alone leaves 370/380 unfiltered.
    for (check_hash, aus) in [
        (true, projected(CHAIN_DBF)),
        (false, without_suffix_sei(CHAIN_DBF)),
    ] {
        assert_eq!(aus.len(), 1);
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let pictures = if check_hash {
            decoder.decode(&aus[0])
        } else {
            decoder.decode_without_block_maps(&aus[0])
        }
        .unwrap();
        let top = pictures[2].as_ref().unwrap();
        assert_eq!(
            top.rows(0).next().unwrap()[29..35],
            [371, 373, 374, 376, 378, 379]
        );
        let mut hashes = [Sha256::new(), Sha256::new(), Sha256::new()];
        for (pic, hash) in pictures.iter().zip(&mut hashes) {
            hash_samples(hash, pic.as_ref().unwrap());
        }
        assert_eq!(
            hashes.map(|h| format!("{:x}", h.finalize())),
            [
                "159615e1c0337d26ea83a871df0ec8aabaf03e8a579ea1736c4574e63addddb8",
                "1d53e3fa1ef8b726a82f189211448db183da0f8574343ce54486b98225c13763",
                "9a2f375160d6be256c912fc6dbd9cf27f04463876851cf69d2faad4613578a63",
            ]
        );
        if check_hash {
            let map = top.block_map().unwrap();
            assert_eq!(map.units().len(), 4);
            for cu in map.units() {
                assert!(cu.skip && cu.merge);
                assert_eq!((cu.rect.width, cu.rect.height), (32, 32));
                let mv = Translation {
                    ref_idx: u8::from(cu.rect.x == 32),
                    reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                    dx_16: 0,
                    dy_16: 0,
                };
                assert_eq!(cu.motion, InterMotion::Translational([Some(mv); 2]));
            }
            verified(pictures);
        } else {
            assert_eq!(top.block_map(), Err(BlockMapError::Disabled));
            for pic in pictures {
                assert!(pic.unwrap().hash_checks().next().is_none());
            }
        }
    }
}

// VTM 24.0, CHAIN_DBF PPS with a left scaling offset of +1.
const DBF_LEFT: [u8; 9] = [0x0a, 0xba, 0xe0, 0x14, 0x7b, 0x21, 0x65, 0x96, 0x20];

// VTM 24.0 CIIP CABAC for CHAIN_DBF, including a 4×16 luma CU.
const NARROW_CIIP: &[u8] = &[
    0xfa, 0x91, 0xa7, 0x84, 0xa6, 0xb6, 0x37, 0x58, 0x25, 0xd1, 0x49, 0x13, 0x13, 0x2a, 0x4f, 0x76,
];

#[test]
fn multi_ilrp_ciip_preserves_merge_slots_and_neighbour_motion() {
    // VTM 24.0, CHAIN_DBF with CIIP in the layer-3 SPS (§8.5.6.7).
    // Keep the lower pictures and use VTM upper CABAC payloads. Hash
    // DecoderApp -p 2 Y/Cb/Cr output after removing every suffix SEI.
    let mut ciip = CHAIN_DBF[..902].to_vec();
    ciip[867] |= 0x40;
    let mut geo = ciip.clone();
    geo[867..871].copy_from_slice(&[0xeb, 0xb1, 0x88, 0x10]); // enable GPM too
    geo[898..900].copy_from_slice(&[0x75, 0xd2]); // L1 in reverse order
    let mut scaled = geo.clone();
    scaled.splice(881..889, DBF_LEFT);
    let partitions = &[
        0xf9, 0xca, 0x17, 0xc5, 0xff, 0x0e, 0xd9, 0x5c, 0xbb, 0xf3, 0x68, 0x50,
    ];
    let mv = Some(Translation {
        ref_idx: 1,
        reference: VvcReferenceSource::Picture { id: (), poc: 0 },
        dx_16: 0,
        dy_16: 0,
    });
    for (header, cabac, positions, l1, expected) in [
        // (3 * layer2 + 94) / 4 + 3 in the upper-right quadrant.
        (
            &ciip,
            &[0xf9, 0xf8, 0x76, 0x27, 0xfc, 0x3b, 0x5b, 0x3e][..],
            &[(32, 0)][..],
            mv,
            "2057d006c3e6399f131abaa3e736e4f9c866bc833b7759825e969d83032a9e74",
        ),
        // Omit +3. L0-only CIIP, including the 4×16 luma-only blend.
        (
            &ciip,
            NARROW_CIIP,
            &[(36, 8), (40, 0), (56, 0)],
            None,
            "b66638f8e036b6ec56d43633abf1002427770b416c7ac49b332463fa72104cd3",
        ),
        // L0[1] and L1[1] now name different layers. The adjacent
        // geometric CU takes motion from the CIIP and its left neighbour.
        (
            &geo,
            partitions,
            &[(32, 0)],
            mv,
            "5daa88955f40e4ffd2804f1b2076633a038a4adf6f0f61f111bcf75ebd76dba9",
        ),
        // The same two direct layers with no weight table and both scaled.
        (
            &scaled,
            partitions,
            &[(32, 0)],
            mv,
            "2603248ef893582ecc74073cdcf57473b7a358478e990f1e37b53345dbb4be63",
        ),
    ] {
        let aus = without_suffix_sei(&[header.as_slice(), cabac].concat());
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let mapped = decoder.decode(&aus[0]).unwrap();
        let plain = decoder.decode_without_block_maps(&aus[0]).unwrap();
        for pictures in [&mapped, &plain] {
            let top = pictures[2].as_ref().unwrap();
            assert!(top.hash_checks().next().is_none());
            let mut hash = Sha256::new();
            hash_samples(&mut hash, top);
            assert_eq!(format!("{:x}", hash.finalize()), expected);
        }
        let top = mapped[2].as_ref().unwrap();
        let map = top.block_map().unwrap();
        for &(x, y) in positions {
            let cu = map.at(x, y).unwrap();
            assert!(cu.merge && !cu.skip);
            assert_eq!(cu.hpel_if_idx, None);
            assert_eq!(cu.motion, InterMotion::Translational([mv, l1]));
        }
        if header == &geo || header == &scaled {
            assert_eq!(map.at(32, 32).unwrap().motion, InterMotion::Geometric);
            let edge = if header == &geo {
                [380, 385]
            } else {
                [381, 386]
            };
            assert_eq!(top.rows(1).next().unwrap()[15..17], edge);
        }
    }
}

#[test]
fn multi_ilrp_affine_amvp_inherits_across_layers_inside_one_merge_region() {
    // §§8.5.5.7–9. The right CUs may inherit from the left CUs at the
    // same POC even inside a single MER. For the cross-list control a
    // private VTM writer re-emitted the right explicit CUs as L1-only.
    // Both lists name the same pictures. Stock DecoderApp verifies the
    // original three DPHs and reports the same motion on the other list.
    let mut switched = AFFINE_MER.to_vec();
    switched.splice(663..669, [0x6a, 0x92, 0xc1, 0x07, 0x1a, 0xc7, 0xb0]);
    // VTM --TMVPMode=1 on layer 3. Only the upper SPS and slice header
    // change. CABAC and all three DPHs remain byte-identical.
    let mut temporal = AFFINE_MER.to_vec();
    temporal[619..626].copy_from_slice(&[0xe5, 0x43, 0xee, 0x17, 0x63, 0x10, 0x20]);
    temporal[651..657].copy_from_slice(&[0x32, 0x3e, 0x9f, 0x54, 0x88, 0xfc]);
    for (data, cross_list) in [(AFFINE_MER, false), (&switched, true), (&temporal, false)] {
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let pictures = decoder.decode(&projected(data)[0]).unwrap();
        let top = pictures[2].as_ref().unwrap();
        let map = top.block_map().unwrap();
        assert_eq!(map.units().len(), 4);
        assert!(
            map.units()
                .iter()
                .all(|cu| !cu.merge && cu.motion == InterMotion::Subblock)
        );
        // VTM MotionBufL0/L1, in sixteenths. Only the first CU has
        // an extra horizontal gradient (control points −28,32 / −32,0).
        for y in (0..64).step_by(4) {
            for x in (0..64).step_by(4) {
                let mut expected = [None; 2];
                let right = x >= 32;
                let (dx_16, dy_16) = if !right && y < 32 {
                    (y - 26 - (x + 6) / 8, 30 - x - (y + 6) / 8)
                } else {
                    (y - 30, 30 - x)
                };
                expected[usize::from(cross_list && right)] = Some(Translation {
                    ref_idx: u8::from(right),
                    reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                    dx_16,
                    dy_16,
                });
                assert_eq!(
                    map.subblock_at(x as u32, y as u32),
                    Some(expected),
                    "({x},{y})"
                );
            }
        }
        verified(pictures);

        let clean = without_suffix_sei(data);
        let pictures = decoder.decode_without_block_maps(&clean[0]).unwrap();
        let top = pictures[2].as_ref().unwrap();
        assert!(top.hash_checks().next().is_none());
        let mut hash = Sha256::new();
        hash_samples(&mut hash, top);
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "dd774947290dc5e0d531574b5fe64bdddb14e51d01fc1283b30fdd18436ab382"
        );
    }
}

#[test]
fn multi_ilrp_affine_merge_and_bi_prediction_keep_their_actual_slots() {
    // Use the nonuniform chroma references of CHAIN_DBF with four
    // VTM affine upper slices. DecoderApp -p 2, all suffix SEIs removed.
    let mut prefix = CHAIN_DBF[..896].to_vec();
    prefix[866..871].copy_from_slice(&[0x87, 0xdc, 0xec, 0x62, 0x04]);
    let mv = |ref_idx, dx_16, dy_16| {
        Some(Translation {
            ref_idx,
            reference: VvcReferenceSource::Picture { id: (), poc: 0 },
            dx_16,
            dy_16,
        })
    };
    for (vcl, (count, merges, skips), selected, expected) in [
        // Original five-CU control. All upper blocks choose layer 0
        // even though the active lists contain two direct ILRPs.
        (
            &[
                0x24, 0x7d, 0x3e, 0xa9, 0x07, 0xe0, 0xfd, 0x55, 0x2d, 0x6e, 0x6d, 0xd7, 0x90, 0xb0,
                0xf3, 0xb6, 0x6e, 0xd1, 0xd0, 0x53, 0xa3, 0x93, 0xf7, 0x05, 0xe0,
            ][..],
            (5, 4, 1),
            [mv(0, 2, -2), None],
            "d933741420a3e6b257b0cbe8a96ff34a3462f6b7052aa6a2b7fe68423f3159bf",
        ),
        // Same rotation, Log2ParMrgLevel = 2. The lower-right CU
        // selects inherited merge candidate 1 from the upper neighbour.
        (
            &[
                0x24, 0x7d, 0x3e, 0xa9, 0x07, 0xe0, 0xfd, 0x55, 0x2d, 0x6e, 0x6d, 0x75, 0x3a, 0xe9,
                0x70, 0x5c,
            ],
            (6, 4, 4),
            [mv(1, 2, -2), None],
            "06c1049f219c8ccaad2cdba0de08c4313af8c6f3cfa2d3825fa81319696aeb25",
        ),
        // Six-parameter explicit prediction. Reversed L1 makes slot 1
        // refer to layer 0 while L0[1] still means layer 2.
        (
            &[
                0x24, 0x7d, 0x3a, 0xe9, 0x07, 0xe0, 0xf7, 0xec, 0x0f, 0x4f, 0xd3, 0xf8, 0xa0, 0x88,
                0xa8, 0xe3, 0xb2, 0xc5, 0x12, 0x1c, 0x5b, 0x84, 0xd3, 0x55, 0xe7, 0xf2, 0xe6, 0x3b,
                0xbd, 0x9d, 0x91, 0x9a, 0xed, 0xf7, 0x53, 0xc0,
            ],
            (4, 0, 0),
            [mv(1, 10, -2), mv(1, 5, -5)],
            "e06c771eaebc6d3686f265849c54893690800e937189d28d4bb4b4c9575eaae6",
        ),
        // The last two merges inherit distinct slots and BCW index 1.
        (
            &[
                0x2c, 0x7d, 0x3e, 0xa9, 0x07, 0xe0, 0xf7, 0xa6, 0x19, 0xa7, 0x6a, 0x9b, 0xb5, 0x9e,
                0xbc, 0x36, 0x97, 0x30, 0x9b, 0x8a, 0x30,
            ],
            (5, 3, 1),
            [mv(0, -2, -2), mv(1, 2, -2)],
            "8a39f361d50d78f756de838928f9f1e2550356d889942fd5fdda035ebcc0b7c3",
        ),
    ] {
        let aus = without_suffix_sei(&[prefix.as_slice(), vcl].concat());
        let pictures = LayeredDecoder::with_block_maps(1 << 20)
            .decode(&aus[0])
            .unwrap();
        let top = pictures[2].as_ref().unwrap();
        let map = top.block_map().unwrap();
        assert!(
            map.units()
                .iter()
                .all(|cu| cu.motion == InterMotion::Subblock)
        );
        assert_eq!(map.units().len(), count);
        assert_eq!(map.units().iter().filter(|cu| cu.merge).count(), merges);
        assert_eq!(map.units().iter().filter(|cu| cu.skip).count(), skips);
        assert_eq!(map.subblock_at(32, 32), Some(selected));
        let mut hash = Sha256::new();
        hash_samples(&mut hash, top);
        assert_eq!(format!("{:x}", hash.finalize()), expected);
    }
}

#[test]
fn multiple_ilrps_use_the_signalled_intra_or_short_term_colpic() {
    // Reversing L1 and selecting its second slot keeps the same ColPic.
    // Layer 2 has long-term motion at this POC, but it is not selected.
    let mut reversed = MULTI_TMVP.to_vec();
    reversed[651..655].copy_from_slice(&[0x9d, 0x74, 0x84, 0x3f]);
    for (data, first_slot) in [(MULTI_TMVP, 0), (&reversed, 1)] {
        let mut support = LayeredDecodeSupport::default();
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let aus = projected(data);
        assert_eq!(aus.len(), 2);
        for (i, au) in aus.iter().enumerate() {
            let ids = [41 + i, 98 + i, 7 + i];
            let batches = preflight(&mut support, au, &ids);
            let upper = au.pictures().nth(2).unwrap();
            let slot = if i == 0 { first_slot } else { 0 };
            assert_eq!(
                upper.config().sequence().sps_sbtmvp_enabled_flag,
                Some(true)
            );
            assert_eq!(
                upper.slices()[0].collocated_reference(upper.picture_header()),
                Some((1, slot))
            );
            let refs = &batches[2].batch.references[0];
            assert_eq!(refs.collocated, Some(refs.lists[1][slot].source));
            assert_eq!(refs.collocated.unwrap().id(), Some(ids[0]));
            if i == 0 {
                assert_eq!(refs.lists[1][1 - slot].source.id(), Some(ids[1]));
            }
            let pictures = decoder.decode(au).unwrap();
            if i == 1 {
                // VTM reports an STRP vector (+4, 0) on hidden layer 0.
                // §8.5.2.12 excludes it for both ILRP lists of layer 2.
                assert_eq!(
                    batches[0].batch.references[0].lists[0][0].target,
                    VvcReferenceTarget::ShortTerm(0)
                );
                let middle = pictures[1].as_ref().unwrap().block_map().unwrap();
                assert_eq!(
                    middle.at(0, 0).unwrap().motion,
                    InterMotion::Translational(
                        [Some(Translation {
                            ref_idx: 0,
                            reference: VvcReferenceSource::Picture { id: (), poc: 1 },
                            dx_16: 0,
                            dy_16: 0,
                        }); 2]
                    )
                );
                let top = pictures[2].as_ref().unwrap();
                assert_motion(top, (20, 0), 0, 1, [0, 16]);
                assert_eq!(
                    top.block_map().unwrap().subblock_at(32, 32),
                    Some([
                        Some(Translation {
                            ref_idx: 1,
                            reference: VvcReferenceSource::Picture { id: (), poc: 1 },
                            dx_16: 2,
                            dy_16: -6,
                        }),
                        None
                    ])
                );
            }
            verified(pictures);
        }

        let mut hash = Sha256::new();
        for au in without_suffix_sei(data) {
            let pictures = decoder.decode_without_block_maps(&au).unwrap();
            let top = pictures[2].as_ref().unwrap();
            assert!(top.hash_checks().next().is_none());
            hash_samples(&mut hash, top);
        }
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "0ce0f80774b6f9428aca2324f788ffab41134a9f7679c4e99a8ddaaeff1330e3"
        );
    }
}

#[test]
fn ilrp_colpic_with_long_term_motion_uses_the_original_vector_on_both_lists() {
    // Recode only the base SPS and POC 1 slice header for an LTRP.
    // VTM now predicts (+4, 0) for both lists of layer 2's 64² merge.
    // With layer 2 TMVP off, layer 3 still selects two SbCol merges.
    for (target, header) in [
        (
            VvcReferenceTarget::LongTermLsb(0),
            &[0x94, 0x05, 0x24, 0x00, 0x20, 0x00, 0x37][..],
        ),
        (
            VvcReferenceTarget::LongTerm(0),
            &[0x94, 0x05, 0x24, 0x00, 0xd0, 0x03, 0x0d, 0xc0],
        ),
    ] {
        for middle_tmvp in [true, false] {
            let mut bytes = MULTI_TMVP.to_vec();
            if !middle_tmvp {
                // VTM --TMVPMode=0 on layer 2. Same CABAC in both AUs.
                bytes[364..370].copy_from_slice(&[0x48, 0x7d, 0xce, 0xc6, 0x20, 0x40]);
                bytes[395..399].copy_from_slice(&[0x24, 0x5a, 0xc3, 0xf0]);
                bytes[813..817].copy_from_slice(&[0x49, 0x6b, 0x0d, 0xc0]);
            }
            bytes.splice(735..740, header.iter().copied());
            bytes.splice(
                74..129,
                [
                    0x02, 0x04, 0xa7, 0x2b, 0xf8, 0x8c, 0x44, 0xaf, 0x58, 0x8c, 0x44, 0xaf, 0x78,
                    0x8c, 0x44, 0xaf, 0x26, 0x23, 0x11, 0x2b, 0xcb, 0x88, 0xc4, 0x4a, 0xf3, 0x62,
                    0x31, 0x12, 0xbc, 0xf8, 0x8c, 0x44, 0x4a, 0x72, 0xbf, 0xac, 0x2d, 0x2b, 0xd6,
                    0xb0, 0xb4, 0xaf, 0xeb, 0x0c, 0x4a, 0xf5, 0xac, 0x31, 0x2b, 0xf9, 0x30, 0xc4,
                    0xaf, 0x59, 0x30, 0xc4, 0xaf, 0xeb, 0x0e, 0x48, 0x7d, 0xce, 0xc6, 0x20, 0x40,
                ],
            );
            let aus = without_suffix_sei(&bytes);
            let mut support = LayeredDecodeSupport::default();
            let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
            preflight(&mut support, &aus[0], &[0, 1, 2]);
            decoder.decode_without_block_maps(&aus[0]).unwrap();
            let next = preflight(&mut support, &aus[1], &[3, 4, 5]);
            for list in &next[0].batch.references[0].lists {
                assert_eq!(list[0].target, target);
                assert_eq!(
                    list[0].source,
                    VvcReferenceSource::Picture { id: 0, poc: 0 }
                );
            }
            assert!(
                next.iter()
                    .all(|pu| pu.retained_references.contains(&(0, true)))
            );
            let pictures = decoder.decode(&aus[1]).unwrap();
            let middle = pictures[1].as_ref().unwrap().block_map().unwrap();
            let mv = |dx_16| {
                Some(Translation {
                    ref_idx: 0,
                    reference: VvcReferenceSource::Picture { id: (), poc: 1 },
                    dx_16,
                    dy_16: 0,
                })
            };
            assert_eq!(
                middle.at(0, 0).unwrap().motion,
                InterMotion::Translational([mv(if middle_tmvp { 64 } else { 0 }); 2])
            );
            let top = pictures[2].as_ref().unwrap();
            for y in [0, 32] {
                assert_eq!(
                    top.block_map().unwrap().subblock_at(48, y),
                    Some([mv(64); 2])
                );
            }
            let expected = if middle_tmvp {
                "a8f576eafc8b2f7697010c8c1f1262ffb70aeaed6e26db34ee724c9e0015255d"
            } else {
                "860a60e4fea9874a4375d68afd48a11a5bc130bfe9e6506a51cc2968f1a053c3"
            };
            assert_eq!(native_sha256(top), expected);
        }
    }
}

#[test]
fn multiple_ilrps_keep_nonuniform_sbcol_motion_without_affine_or_hashes() {
    let aus = projected(MULTI_SBCOL);
    let upper = aus[1].pictures().nth(2).unwrap();
    let seq = upper.config().sequence();
    assert!(!seq.sps_affine_enabled_flag);
    assert_eq!(seq.sps_sbtmvp_enabled_flag, Some(true));
    for budget in [0, 1 << 20] {
        let mut decoder = LayeredDecoder::with_block_maps(budget);
        decoder.decode_without_block_maps(&aus[0]).unwrap();
        let pictures = decoder.decode(&aus[1]).unwrap();
        let top = pictures[2].as_ref().unwrap();
        assert!(top.hash_checks().next().is_none());
        assert_eq!(
            native_sha256(top),
            "fd5986e9e643c002999beea04bbe13ecc81a08126733206660b47bf37e25112d"
        );
        if budget == 0 {
            assert_eq!(top.block_map(), Err(BlockMapError::BudgetExceeded));
            continue;
        }
        let map = top.block_map().unwrap();
        let cu = map.at(0, 48).unwrap();
        assert_eq!((cu.rect.width, cu.rect.height, cu.merge), (16, 16, true));
        for y in (48..64).step_by(4) {
            for x in (0..16).step_by(4) {
                assert_eq!(
                    map.subblock_at(x, y),
                    Some(
                        [Some(Translation {
                            ref_idx: 0,
                            reference: VvcReferenceSource::Picture { id: (), poc: 1 },
                            dx_16: if y < 56 { -64 } else { 64 },
                            dy_16: 0,
                        }); 2]
                    )
                );
            }
        }
    }
}

#[test]
fn multi_ilrp_uses_sbcol_from_the_selected_dependent_picture() {
    // Only change sh_collocated_ref_idx to 1. VTM now takes layer 2's
    // ILRP motion and uses SbCol in three of the six upper CUs.
    let mut temporal = MULTI_TMVP.to_vec();
    temporal[653..655].copy_from_slice(&[0x84, 0x3f]);
    let aus = without_suffix_sei(&temporal);
    let au = &aus[0];
    let batches = preflight(&mut LayeredDecodeSupport::default(), au, &[0, 1, 2]);
    assert_eq!(
        batches[2].batch.references[0].collocated,
        Some(VvcReferenceSource::Picture { id: 1, poc: 0 })
    );
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let pictures = decoder.decode(au).unwrap();
    let top = pictures[2].as_ref().unwrap();
    let map = top.block_map().unwrap();
    for (x, y) in [(16, 0), (0, 32), (16, 32)] {
        assert_eq!(
            map.subblock_at(x, y),
            Some(
                [Some(Translation {
                    ref_idx: 0,
                    reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                    dx_16: 0,
                    dy_16: 0,
                }); 2]
            )
        );
    }
    assert_eq!(
        native_sha256(top),
        "0450b12ecae1169b95a87ac4ab6bb2413404c8f3cdb6d5d3e4835a41fbab1420"
    );
    decoder.decode_without_block_maps(&aus[1]).unwrap();
}

#[test]
fn multi_ilrp_affine_clears_failed_reconstructions() {
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    // POC 1 from AFFINE_MER's VTM run with suffix SEIs removed. Its base
    // still needs POC 0, even though the upper layer uses only ILRPs.
    let next = [
        0x00, 0x00, 0x00, 0x01, 0x00, 0xa1, 0x28, 0x00, 0x00, 0x01, 0x00, 0x01, 0x94, 0x05, 0x25,
        0xac, 0x37, 0xb5, 0x60, 0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x92, 0x01, 0x49, 0x6b, 0x0d,
        0xc0, 0x01, 0xab, 0xa1, 0x96, 0x5c, 0x8e, 0xdc, 0x13, 0x85, 0x63, 0xcb, 0xda, 0x83, 0xd5,
        0x42, 0x6f, 0x65, 0x58, 0x14, 0xbc, 0xcf, 0xae, 0xd8, 0x9b, 0x2c, 0x42, 0xe4, 0xd4, 0x54,
        0x48, 0xe6, 0x3f, 0x28, 0xa6, 0xbc, 0xea, 0x0f, 0x13, 0x50, 0x63, 0x83, 0xc0, 0x56, 0x01,
        0xc4, 0x19, 0x48, 0xb8, 0x5e, 0x86, 0xee, 0xe9, 0x53, 0x65, 0x0c, 0x00, 0x00, 0x00, 0x01,
        0x03, 0x01, 0x93, 0x01, 0x49, 0xf4, 0xfa, 0xa4, 0x1b, 0x80, 0xe3, 0x16, 0x78, 0x5b, 0x2c,
        0x6a, 0x23, 0x29, 0xf9, 0x82,
    ];
    let mut broken = [AFFINE_MER, &next].concat();
    let clean = projected(&broken);
    verified(decoder.decode(&clean[0]).unwrap());
    let pictures = decoder.decode_without_block_maps(&clean[1]).unwrap();
    let mut hash = Sha256::new();
    hash_samples(&mut hash, pictures[2].as_ref().unwrap());
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "904e1e7005a7f5796fc61f6cee62bab83a61e7d2a73443d1f4fd47cfdfc69dec"
    );
    broken.drain(660..666);
    let bad = without_suffix_sei(&broken);
    assert!(matches!(
        failure(decoder.decode_without_block_maps(&bad[0]), Some(2)),
        DecodeError::Backend(_)
    ));
    assert!(matches!(
        failure(decoder.decode(&bad[1]), None),
        DecodeError::MissingReference
    ));
    // A new CVS can switch to ordinary skip CUs with CIIP enabled.
    let mut restart = CHAIN_DBF.to_vec();
    restart[867] |= 0x40;
    verified(decoder.decode(&projected(&restart)[0]).unwrap());
    verified(decoder.decode(&clean[0]).unwrap());
}

#[test]
fn repeated_and_reversed_slots_remain_distinct_in_both_lists() {
    // §8.3.2, Note 2. Keep CHAIN_DBF's original CABAC and replace
    // only ilrp_idx and alignment bits. VTM DecoderApp -p 2, layer 3.
    for (header, sources, expected) in [
        // L1 in reverse order. Each CU now combines the two layers.
        (
            &[0xfa, 0x75, 0xd2, 0x0f, 0xc0][..],
            [[0, 2], [2, 0]],
            "15d747c1ecddc0dcaa36bafe2b368aa6e9c9881a710bdd70079513821b92eb00",
        ),
        // L0[0] and L0[1] both select the base. L1[1] selects layer 2.
        (
            &[0xfd, 0xf5, 0x48, 0x3f][..],
            [[0, 0], [0, 2]],
            "5c0de51a4e6de7b619676d21edd19897d39d93d3a9e8b406e49619b055a80ae8",
        ),
    ] {
        let data = [&CHAIN_DBF[..897], header, &CHAIN_DBF[902..]].concat();
        let aus = without_suffix_sei(&data);
        let batches = VvcLayeredOutputOrder::default()
            .observe_au(&aus[0], &[0, 2, 3])
            .unwrap();
        for (list, ids) in batches[2].batch.references[0].lists.iter().zip(sources) {
            assert_eq!(
                list.iter()
                    .map(|r| r.source.id().unwrap())
                    .collect::<Vec<_>>(),
                ids
            );
        }
        let pictures = LayeredDecoder::default()
            .decode_without_block_maps(&aus[0])
            .unwrap();
        let mut hash = Sha256::new();
        hash_samples(&mut hash, pictures[2].as_ref().unwrap());
        assert_eq!(format!("{:x}", hash.finalize()), expected);
    }
}

#[test]
fn direct_reference_lists_can_change_within_a_cvs() {
    // Use CHAIN's upper PU at POC 1. Recode its two ilrp_idx values
    // from 0 to 1 for CHAIN_MULTI's VPS. CABAC and DPH are unchanged.
    let data = [
        &CHAIN_MULTI[..877],
        &CHAIN[875..884],
        &[0x4a, 0x95, 0x0d, 0xe0],
        &CHAIN[887..971],
        &CHAIN_MULTI[984..],
    ]
    .concat();
    let aus = projected(&data);
    let mut decoder = LayeredDecoder::default();
    let mut order = VvcLayeredOutputOrder::default();
    let mut hash = Sha256::new();
    for (i, au) in aus.iter().enumerate() {
        let ids = [3 * i, 3 * i + 1, 3 * i + 2];
        let batches = order.observe_au(au, &ids).unwrap();
        for list in &batches[2].batch.references[0].lists {
            let actual = list
                .iter()
                .filter(|r| r.active)
                .map(|r| r.source.id().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(actual, ids[usize::from(i == 1)..2]);
        }
        let pictures = decoder.decode_without_block_maps(au).unwrap();
        hash_samples(&mut hash, pictures[2].as_ref().unwrap());
        verified(pictures);
    }
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "de632ee427ae302539f07de85e6f35a5219cfeb76b08c166f8b9a4b871e92e02"
    );
}

#[test]
fn multi_ilrp_failures_discard_the_au_and_identify_the_failed_picture() {
    let clean = projected(CHAIN_MULTI);
    let mut decoder = LayeredDecoder::default();
    // Change only L0[1] to an STRP at POC 0 in the second upper slice.
    // L1 still requests both direct ILRPs. Reject the mixture before CABAC.
    let mut mixed = CHAIN_MULTI.to_vec();
    mixed[887..891].copy_from_slice(&[0x6f, 0xaa, 0x43, 0x78]);
    let aus = without_suffix_sei(&mixed);
    let mut support = LayeredDecodeSupport::default();
    preflight(&mut support, &aus[0], &[0, 1, 2]);
    let next = support
        .advance(&aus[1], &[3, 4, 5], |_, _| unreachable!())
        .unwrap();
    let refs = &next.batches[2].batch.references[0];
    assert_eq!(refs.lists[0][1].target, VvcReferenceTarget::ShortTerm(0));
    assert_eq!(
        refs.lists[1]
            .iter()
            .map(|r| r.source.id())
            .collect::<Vec<_>>(),
        [Some(3), Some(4)]
    );
    decoder.decode_without_block_maps(&aus[0]).unwrap();
    for error in [
        failure(next.support, Some(2)),
        failure(decoder.decode_without_block_maps(&aus[1]), Some(2)),
    ] {
        assert!(matches!(
            error,
            DecodeError::Unsupported("multiple inter-layer prediction tools")
        ));
    }
    assert!(matches!(
        failure(decoder.decode(&aus[2]), None),
        DecodeError::MissingReference
    ));

    // Remove only CABAC bytes, first in the hidden base, then in the
    // dependent middle layer, finally in the two-source upper layer.
    for (range, poc, index) in [(194..208, 0, 0), (797..804, 1, 1), (592..607, 0, 2)] {
        let mut bytes = CHAIN_MULTI.to_vec();
        bytes.drain(range);
        let broken = without_suffix_sei(&bytes);
        for au in &broken[..poc] {
            decoder.decode_without_block_maps(au).unwrap();
        }
        assert!(matches!(
            failure(decoder.decode_without_block_maps(&broken[poc]), Some(index)),
            DecodeError::Backend(_)
        ));
        assert!(matches!(
            failure(decoder.decode(&broken[poc + 1]), None),
            DecodeError::MissingReference
        ));
        verified(decoder.decode(&clean[0]).unwrap());
    }
}

// VTM POC 0. The above SbCol supplies no affine control points to
// the following 8×16 merge at index 1. Check every 4×4 subblock.
fn check_sbcol_before_affine(top: &BlockMap) {
    let mv = |dx_16, dy_16| {
        Some(Translation {
            ref_idx: 0,
            reference: VvcReferenceSource::Picture { id: (), poc: 0 },
            dx_16,
            dy_16,
        })
    };
    assert_eq!(top.subblock_at(32, 32), Some([mv(16, 0); 2]));
    for y in (0..16).step_by(4) {
        for x in [0, 4] {
            assert_eq!(
                top.subblock_at(32 + x as u32, 48 + y as u32),
                Some([mv(36 - 2 * x + 4 * y, 20 - 4 * x - 2 * y), None])
            );
        }
    }
}

#[test]
fn a_translated_base_preserves_the_colpic_grid_for_sbcol_and_affine_merge() {
    // Recode only the base PPS scaling window. VTM 24.0 DecoderApp
    // -p 2, Y/Cb/Cr for all three POCs of layers 2 and 3 respectively.
    for (window, translation, expected) in [
        (
            [0x0a, 0x9e],
            [2, 0],
            [
                "ad8bee7543d271b183e01524c5bcd1a3d3ca4a683bb8b7f44a911426007feb0f",
                "0bd0c15b60520cb591dd14ef78480d1786af1fbf7e10803f5f0911a039f959b6",
            ],
        ),
        (
            [0x0a, 0xd6],
            [-2, 0],
            [
                "cc15a87e987844f1e6ab52f8335326d330e49b5a7f82cfeac8c98da55eb7bd97",
                "bb31245ccd025d649e1ba8d6fb040f8f625805056c04bdadf38b7432527e7b00",
            ],
        ),
        (
            [0x0b, 0xa6],
            [0, 2],
            [
                "3577a928405c1fb3b4f96c3723f48de6c9343b93e5fb23940c228d9769295bbd",
                "4f4112097ae71e34e4eb7c453eee1d079ea028b4c4c126207b59103f8fadd3d1",
            ],
        ),
        (
            [0x0b, 0xb4],
            [0, -2],
            [
                "ac9edd605e95b86bd844004257ff95f3808e1315631ed957ad52e8bb0e5f8fbd",
                "c44d3743e2e98e3f8163598a0956a09b73948cf33b3c36c62b395dd0329d56a3",
            ],
        ),
    ] {
        let mut data = AFFINE_PROJECTED.to_vec();
        data.splice(152..=152, window);
        let aus = without_suffix_sei(&data);
        let batches = VvcLayeredOutputOrder::default()
            .observe_au(&aus[0], &[0, 1, 2])
            .unwrap();
        for list in &batches[1].batch.references[0].lists {
            let scale = list[0].scale.unwrap();
            assert!(scale.constraints_active);
            assert_eq!(scale.translation, Some(translation));
        }
        assert_eq!(
            batches[2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 1, poc: 0 })
        );
        check_resampled_colpic(&aus, expected);
    }
}

fn check_resampled_colpic(aus: &[VvcLayeredAccessUnit], expected: [&str; 2]) {
    check_resampled_outputs(aus, expected, |i, _, top| {
        if i == 0 {
            check_sbcol_before_affine(top);
        }
    });
}

fn check_resampled_outputs(
    aus: &[VvcLayeredAccessUnit],
    expected: [&str; 2],
    check: impl Fn(usize, &Picture, &BlockMap),
) {
    for budget in [0, 1 << 20] {
        let mut decoder = LayeredDecoder::with_block_maps(budget);
        let mut hashes = [Sha256::new(), Sha256::new()];
        for (i, au) in aus.iter().enumerate() {
            let pictures = decoder.decode(au).unwrap();
            for (pic, hash) in pictures[1..].iter().zip(&mut hashes) {
                let pic = pic.as_ref().unwrap();
                assert!(pic.hash_checks().next().is_none());
                hash_samples(hash, pic);
            }
            if budget != 0 {
                let middle = pictures[1].as_ref().unwrap();
                let top = pictures[2].as_ref().unwrap().block_map().unwrap();
                check(i, middle, top);
            }
        }
        assert_eq!(hashes.map(|h| format!("{:x}", h.finalize())), expected);
    }
}

#[test]
fn a_scaled_base_preserves_the_colpic_grid_and_the_filtered_sbcol_edge() {
    // Recode only the base PPS. VTM 24.0, POC 0, D_REC_CB_LUMA_LF.
    // Across y=48 the SbCol/affine boundary changes from 348/355 at
    // x=32 or 347/353 at x=33. The postfilters preserve these samples.
    for ([a, b], size, x, pair, expected) in [
        (
            [0x0a, 0xba],
            [62, 64],
            32,
            [351, 354],
            [
                "f9e7a9e0e15580a26eb68d852320978be5e6ad2807352a7e3dd8341beb7c1f7e",
                "158e83daf5d68f7e1db0998d275a96564d68a6dacc16adb542a34622f6989867",
            ],
        ),
        (
            [0x0b, 0xba],
            [64, 66],
            33,
            [349, 352],
            [
                "f8b513f5be77903044b5cf589656f59751277be97308f69e57f7220d718f77b6",
                "c4b11db441353eb3ac9e7c5ee3bb163835e5a72bea44c5b6be8eba3be1a16797",
            ],
        ),
    ] {
        let mut scaled = AFFINE_PROJECTED.to_vec();
        scaled[152..160].copy_from_slice(&[a, b, 0xe0, 0x47, 0xb2, 0x16, 0x59, 0x62]);
        let aus = without_suffix_sei(&scaled);
        let batches = VvcLayeredOutputOrder::default()
            .observe_au(&aus[0], &[0, 1, 2])
            .unwrap();
        for list in &batches[1].batch.references[0].lists {
            let scale = list[0].scale.unwrap();
            assert_eq!([scale.x, scale.y], size.map(|n| n << 8));
            assert_eq!(scale.translation, None);
        }
        let refs = &batches[2].batch.references[0];
        assert_eq!(
            refs.collocated,
            Some(VvcReferenceSource::Picture { id: 1, poc: 0 })
        );
        assert!(
            refs.lists
                .iter()
                .all(|list| !list[0].scale.unwrap().constraints_active)
        );
        check_resampled_colpic(&aus, expected);
        let pictures = LayeredDecoder::default()
            .decode_without_block_maps(&aus[0])
            .unwrap();
        let top = pictures[2].as_ref().unwrap();
        assert_eq!([47, 48].map(|y| top.rows(0).nth(y).unwrap()[x]), pair);
    }
}

#[test]
fn a_resampled_gpm_colpic_preserves_the_filtered_edge_and_both_sbcol_lists() {
    let mut shifted = CHAIN_COL.to_vec();
    shifted.splice(152..=152, [0x0a, 0x9e]);
    // VTM 24.0, all three POCs of layers 2 and 3, Y/Cb/Cr. At POC 1
    // both partitions use L0[0] with opposite horizontal vectors and
    // coded Cb/Cr. The luma pair at x=16 was 846/818 or 844/816 before DBF.
    for (data, edge, expected) in [
        (
            scaled_gpm_chain(),
            [833, 830],
            [
                "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
                "944d74fdea18a0af63f92088066fbdf14a1b787da15b41e93761d4db1410562a",
            ],
        ),
        (
            shifted,
            [831, 828],
            [
                "3c7d4d5515d2bea6d3b2841dec4900a3eaad4893c6d28686003e8b11f47e34c7",
                "ecdecd00bd50348a7b373d01068ad36e84252c780f8f9660bf17d853bb204a42",
            ],
        ),
    ] {
        let aus = without_suffix_sei(&data);
        check_resampled_outputs(&aus, expected, |i, middle, top| {
            if i == 1 {
                let map = middle.block_map().unwrap();
                let cu = map.at(0, 32).unwrap();
                assert_eq!(cu.motion, InterMotion::Geometric);
                assert_eq!((cu.rect.width, cu.rect.height), (32, 8));
                assert!(cu.merge && !cu.skip);
                assert_eq!([31, 32].map(|y| middle.rows(0).nth(y).unwrap()[16]), edge);
            }
            check_sbcol(top, i, false);
        });
    }
}

#[test]
fn a_truncated_gpm_colpic_discards_the_au_and_allows_a_clean_restart() {
    let mut data = scaled_gpm_chain();
    let clean = without_suffix_sei(&data);
    data.remove(815); // Last CABAC byte of layer 2 at POC 1.
    let bad = without_suffix_sei(&data);
    let mut decoder = LayeredDecoder::default();
    decoder.decode_without_block_maps(&bad[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode_without_block_maps(&bad[1]), Some(1)),
        DecodeError::Backend(_)
    ));
    assert!(matches!(
        failure(decoder.decode(&clean[2]), None),
        DecodeError::MissingReference
    ));
    for au in &clean {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn affine_padding_resamples_the_middle_colpic_before_the_next_merge() {
    // VTM 24.0, POC 0, layer 2, (16,0) 8×32. Const6 precedes Zero.
    // Table 30 gives D_TMP luma checksum 642e for the 62×64 window.
    // Table 27 would change 40 predictions even though both CPMVs are zero.
    let mut scaled = AFFINE_PAIRS.to_vec();
    scaled.splice(
        152..160,
        [0x0a, 0xba, 0xe0, 0x31, 0xec, 0x85, 0x96, 0x58, 0x80],
    );
    let mut shifted = AFFINE_PAIRS.to_vec();
    shifted.splice(152..=152, [0x0a, 0x9e]);
    for (data, width, expected) in [
        (
            scaled,
            62,
            [
                "fe9453fc5a4e3ddb508bbdcbfbcb7e6c7f16024dd978c8de6ca69fb2b54654fa",
                "1e3807ce1cdf2abbf135cbbaa7afdac0803d4c1f07718ae7a511eab45e109d68",
            ],
        ),
        (
            shifted,
            64,
            [
                "d6b46b55c65bd3e738ae9ca74343e9ce1e4835e07e94757e4797e8b2068c9bae",
                "74d1e0a4e3dd374a8c0cb12c7afdc66ba8118af01757aff5169f725c3be7c473",
            ],
        ),
    ] {
        let aus = without_suffix_sei(&data);
        let batches = preflight(&mut LayeredDecodeSupport::default(), &aus[0], &[0, 1, 2]);
        let scale = batches[1].batch.references[0].lists[0][0].scale.unwrap();
        assert!(scale.constraints_active);
        assert_eq!([scale.x, scale.y], [width << 8, 1 << 14]);
        assert_eq!(scale.translation, (width == 64).then_some([2, 0]));
        assert_eq!(
            batches[2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 1, poc: 0 })
        );
        check_resampled_outputs(&aus, expected, |i, middle, top| {
            if i == 0 {
                // D_REC_CB_LUMA_LF. The unfiltered pair was 819/822.
                assert_eq!(middle.rows(0).nth(17).unwrap()[15..=16], [820, 821]);
                let map = middle.block_map().unwrap();
                let cu = map.at(16, 0).unwrap();
                assert_eq!(cu.motion, InterMotion::Subblock);
                assert_eq!((cu.rect.width, cu.rect.height), (8, 32));
                assert!(cu.merge && !cu.skip);
                let vector = direct_vector(0);
                for y in (0..32).step_by(4) {
                    for x in [16, 20] {
                        assert_eq!(map.subblock_at(x, y), Some([vector(0, 0); 2]));
                    }
                }
                for (x, dx) in [(24, -16), (28, 16)] {
                    assert_eq!(
                        map.at(x, 0).unwrap().motion,
                        InterMotion::Translational([vector(dx, 0); 2])
                    );
                }
            }
            check_pairs_and_padding(top, i, true);
        });
    }
}

fn spatial_affine_above(scaled: bool) -> Vec<u8> {
    let mut above = AFFINE_ABOVE.to_vec();
    above[707..712].copy_from_slice(&[0x68, 0x92, 0xd6, 0x1f, 0xe0]);
    for start in [1151, 1502] {
        above[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x5b, 0xe0]);
    }
    if scaled {
        above[674..682].copy_from_slice(&[0x0a, 0xba, 0xe0, 0x47, 0xb2, 0x16, 0x59, 0x62]);
    }
    above
}

#[test]
fn scaled_spatial_affine_uses_the_selected_directions_and_chroma_groups() {
    // VTM 24.0. Keep every CABAC byte. In all three upper-layer
    // headers disable TMVP, remove the collocated-list bit and realign.
    // Only the upper PPS gets a 62×64 scaling window.
    let mut six = CHAIN_AFFINE.to_vec();
    six[654..659].copy_from_slice(&[0x68, 0x92, 0xd6, 0x1f, 0xe0]);
    six[1016..1020].copy_from_slice(&[0xd1, 0x2b, 0x58, 0x9e]);
    six[1356..1361].copy_from_slice(&[0x08, 0x4a, 0xd6, 0x27, 0x80]);
    six.splice(
        621..629,
        [0x0a, 0xba, 0xe0, 0x39, 0xec, 0x85, 0x96, 0x58, 0x80],
    );
    let mut pairs = AFFINE_PAIRS.to_vec();
    pairs[652..657].copy_from_slice(&[0x68, 0xb2, 0xd6, 0x1f, 0xe0]);
    for start in [1143, 1462] {
        pairs[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x59, 0x78]);
    }
    pairs.splice(
        619..627,
        [0x0a, 0xba, 0xe0, 0x31, 0xec, 0x85, 0x96, 0x58, 0x80],
    );
    let above = spatial_affine_above(true);

    for (data, origin, motion, bi, expected) in [
        // Six-parameter Const1. The 8×32 CU has the same gradient
        // at each row of the field.
        (
            six,
            (32, 32),
            [(0, -18), (0, 10), (0, -18), (0, 10)],
            false,
            [
                "d9a51448098b82b5cee7a7e1ebae8e029d879cc86234360cfc701c655524ed19",
                "c51227cb1bfab1f45cabf565a74f0d7d9ebdba560a13fe83ecde12c0221b3ded",
            ],
        ),
        // Const6 follows Const5. Chroma uses (16,64), giving D_TMP
        // checksums c50/80. Taking (8,72) changes 12 Cb and 6 Cr samples.
        (
            pairs,
            (16, 36),
            [(8, 72), (8, 56), (24, 72), (24, 56)],
            false,
            [
                "884bd7ad75198a99a6251b2e8d794791d1220548133824375f4a9a6f11103115",
                "35f63d08c6c0ba04cb241f5fa9736504112861628e9cbc567277dc93f218617e",
            ],
        ),
        // The Zero above is a genuine affine neighbour. Its inherited
        // slot precedes bidirectional Const5. Both chroma MVs are (24,−24).
        (
            above,
            (32, 8),
            [(36, -12), (12, -12), (36, -36), (12, -36)],
            true,
            [
                "12618e9c6e7c0994d35b7ba59a7c3cf5b979e60f1ff7649a566eab84fc1d649a",
                "b924547c2aa27cb66fec0033953073a2d90e5ed6394cf3e62066592757361c78",
            ],
        ),
    ] {
        let aus = without_suffix_sei(&data);
        let upper = aus[0].pictures().nth(2).unwrap();
        // PROF is enabled in the PH. Each scaled slot excludes it.
        assert_eq!(upper.picture_header().ph_prof_disabled_flag, Some(false));
        let batches = VvcLayeredOutputOrder::default()
            .observe_au(&aus[0], &[0, 1, 2])
            .unwrap();
        let refs = &batches[2].batch.references[0];
        assert!(refs.collocated.is_none());
        for list in &refs.lists {
            assert_eq!(
                list[0].source,
                VvcReferenceSource::Picture { id: 1, poc: 0 }
            );
            let scale = list[0].scale.unwrap();
            assert!(scale.constraints_active);
            assert_eq!([scale.x, scale.y], [16_913, 1 << 14]);
        }
        check_resampled_outputs(&aus, expected, |i, _, top| {
            let vector = direct_vector(i);
            if i > 0 {
                let next = if origin == (32, 32) {
                    [vector(0, if i == 1 { -88 } else { -80 }), None]
                } else {
                    [vector(0, 0); 2]
                };
                assert_eq!(
                    top.at(0, 0).unwrap().motion,
                    InterMotion::Translational(next)
                );
                return;
            }
            let (x, y) = origin;
            let cu = top.at(x, y).unwrap();
            assert_eq!(cu.motion, InterMotion::Subblock);
            assert!(cu.merge);
            for (k, (dx, dy)) in motion.into_iter().enumerate() {
                let mv = vector(dx, dy);
                assert_eq!(
                    top.subblock_at(x + (k as u32 % 2) * 4, y + (k as u32 / 2) * 4),
                    Some([mv, if bi { mv } else { None }])
                );
            }
        });
    }
}

fn scaled_affine_later() -> Vec<u8> {
    // Disable upper TMVP and use a 62×64 scaling window.
    let mut data = AFFINE_LATER.to_vec();
    data[608..613].copy_from_slice(&[0x68, 0x92, 0xd6, 0x1f, 0xe0]);
    for start in [941, 1240] {
        data[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x58, 0xde]);
    }
    data.splice(
        575..583,
        [0x0a, 0xba, 0xe0, 0x16, 0x7b, 0x21, 0x65, 0x96, 0x20],
    );
    data
}

#[test]
fn scaled_affine_amvp_preserves_each_coded_list_and_precision() {
    let mut data = scaled_affine_later();
    let l0 = without_suffix_sei(&data);
    // VTM 24.0 BinEncoder_Std, B slices, QP 40. Enable affine
    // AMVR. At POC 1 code L1 in sixteenths. At POC 2 code bi in
    // whole samples, zero L1 MVD and bcw_idx 4. Keep the residual.
    data[561] = 0xf9;
    data.splice(1245..1252, [0x3a, 0x68, 0x06, 0x36, 0x82, 0x22, 0x15, 0x74]);
    data.splice(
        946..954,
        [0x22, 0xc9, 0x4b, 0xf2, 0xbf, 0x9e, 0x76, 0x83, 0xd0],
    );
    for (aus, changed, hash) in [
        (
            l0,
            false,
            "6f821ed76205f74bb1159fcb85becceffca05d42220ddea89b00d0ba6dca746c",
        ),
        (
            without_suffix_sei(&data),
            true,
            "ba32c02307c49fa6f46f03a603a2337db75f43fbed43983cf2be2c6132794ff3",
        ),
    ] {
        check_resampled_outputs(
            &aus,
            [
                "f93e3b0529c5f9c06104c4c195260428078d2b88a7f5437904920b9fb16e1c2f",
                hash,
            ],
            |i, _, top| {
                if i == 0 {
                    return;
                }
                let cu = top.at(0, 0).unwrap();
                assert_eq!(cu.motion, InterMotion::Subblock);
                assert!(!cu.skip && !cu.merge);
                assert_eq!((cu.rect.width, cu.rect.height), (64, 64));
                let corners = match (i, changed) {
                    (1, false) => [-98, 82, -98, 82],
                    (2, false) => [-98, 86, -102, 82],
                    (1, true) => [-24, 20, -24, 20],
                    (2, true) => [-392, 343, -407, 328],
                    _ => unreachable!(),
                };
                let vector = direct_vector(i);
                for ((x, y), dy) in [(0, 0), (60, 0), (0, 60), (60, 60)]
                    .into_iter()
                    .zip(corners)
                {
                    let mv = vector(0, dy);
                    let expected = if !changed {
                        [mv, None]
                    } else if i == 1 {
                        [None, mv]
                    } else {
                        [mv, vector(0, 0)]
                    };
                    assert_eq!(top.subblock_at(x, y), Some(expected));
                }
            },
        );
    }
}

#[test]
fn scaled_affine_amvp_distinguishes_inherited_and_constructed_spatial_predictors() {
    // VTM 24.0 B slice, QP 21. Let (0,32) inherit B0. Encode (32,32)
    // with two explicit control points and coded MVDs (1,0), (0,-1).
    // Predictor 0 inherits [(56,-104), (-88,-120)] from the left.
    // Predictor 1 is constructed from [(0,-32), (0,32)].
    for (tail, list, first, last, hash) in [
        (
            &[0x64, 0x3e, 0x39, 0x41, 0x80][..],
            0,
            (52, -114),
            (-56, -258),
            "95f013e264e439b5d017292c65c21bd2020e83390f87c77ac29b1ff35b6fc512",
        ),
        (
            &[0x64, 0x3f, 0xba, 0x07, 0x0f, 0x80][..],
            1,
            (0, -28),
            (-52, 24),
            "7b9a82855e73524dcd6f131aaaf4902fb02d537fd4eb44cb52fb2f3633b137a2",
        ),
    ] {
        let mut data = spatial_affine_above(true);
        data.splice(820..823, tail.iter().copied());
        check_resampled_outputs(
            &without_suffix_sei(&data),
            [
                "12618e9c6e7c0994d35b7ba59a7c3cf5b979e60f1ff7649a566eab84fc1d649a",
                hash,
            ],
            |i, _, top| {
                if i != 0 {
                    return;
                }
                let cu = top.at(32, 32).unwrap();
                assert!(!cu.skip && !cu.merge);
                assert_eq!(cu.motion, InterMotion::Subblock);
                for (xy, (dx, dy)) in [(32, first), (60, last)] {
                    let mut pair = [None; 2];
                    pair[list] = direct_vector(i)(dx, dy);
                    assert_eq!(top.subblock_at(xy, xy), Some(pair));
                }
            },
        );
    }
}

#[test]
fn scaled_affine_amvp_uses_the_pps_activated_after_the_first_picture() {
    // Replace only layer 3's PPS at POC 1. VTM 24.0 uses the default
    // weights in one stream and L0 Y/Cb/Cr weights 3/3/1 in the other.
    for (header, hash) in [
        (
            &[0x5b, 0x03, 0x78][..],
            "6f821ed76205f74bb1159fcb85becceffca05d42220ddea89b00d0ba6dca746c",
        ),
        (
            &[
                0x59, 0xbd, 0x84, 0x90, 0x19, 0x98, 0x17, 0x72, 0x07, 0xd8, 0x19, 0x50, 0x1c, 0x8d,
                0xe0,
            ][..],
            "34204f6a62ab5cc1c5d4ea32dfe71865ea4bcb36c440d1c4e17b2d5a4a90ed9a",
        ),
    ] {
        let mut data = scaled_affine_later();
        data[558] = 0x55;
        let mut pps = data[565..584].to_vec();
        pps[12] = 0xe4;
        for offset in [1243, 944] {
            data.splice(offset..offset + 2, header.iter().copied());
        }
        data.splice(934..934, pps);
        let aus = without_suffix_sei(&data);
        check_resampled_outputs(
            &aus,
            [
                "f93e3b0529c5f9c06104c4c195260428078d2b88a7f5437904920b9fb16e1c2f",
                hash,
            ],
            |i, _, top| {
                let upper = aus[i].pictures().nth(2).unwrap();
                assert_eq!(upper.slices()[0].controls.weights.is_some(), i != 0);
                if i != 0 {
                    assert_eq!(
                        top.subblock_at(0, 0),
                        Some([direct_vector(i)(0, -98), None])
                    );
                }
            },
        );
    }
}

#[test]
fn scaled_affine_uses_the_coded_weight_slot_even_for_repeated_ilrps() {
    // VTM 24.0, B slices, QP 40. Both slots in both lists reference
    // layer 2. POC 1 uses L1[1], POC 2 uses L0[1] and L1[0]. The
    // first stream weights the selected slots, omitting bcw_idx. In
    // the second only unused slots carry weights at POC 2, so the
    // re-encoded CABAC includes bcw_idx 4 (§7.3.11.5).
    for (first, second, weighted, hash) in [
        (
            &[
                0xd1, 0x2f, 0xdf, 0xd2, 0x37, 0xe8, 0xcc, 0x05, 0x2a, 0x03, 0xe3, 0x09, 0x20, 0x33,
                0x30, 0x2e, 0xf9, 0x4a, 0x80, 0xdc, 0xc0, 0x47, 0x90, 0x3e, 0xc0, 0xca, 0x80, 0xe4,
                0x6f, 0x22, 0xd8, 0xd9, 0x2d, 0xcc, 0x99, 0x5a, 0x0f, 0x40,
            ][..],
            &[
                0xd1, 0x2f, 0xdf, 0xd2, 0x37, 0xe8, 0xcc, 0x05, 0x2a, 0x03, 0xe3, 0x09, 0x20, 0x33,
                0x30, 0x2e, 0xf9, 0x03, 0xec, 0x0c, 0xa8, 0x0e, 0x45, 0x2a, 0x03, 0x73, 0x01, 0x1e,
                0x6f, 0x3a, 0xcd, 0xda, 0xb8, 0xfb, 0x93, 0x17, 0x40,
            ][..],
            true,
            "37143cf2411a7776d322cef365402d854e9e43a11b0455e0e74db42e9f4e7022",
        ),
        (
            &[
                0xd1, 0x2f, 0xdf, 0xd2, 0x37, 0xec, 0x24, 0x80, 0xcc, 0xc0, 0xba, 0x8c, 0xc0, 0x52,
                0xa0, 0x3e, 0x51, 0x03, 0xec, 0x0c, 0xa8, 0x0e, 0x46, 0xf0, 0x22, 0xd8, 0xd9, 0x2d,
                0xcc, 0x99, 0x5a, 0x0f, 0x40,
            ][..],
            &[
                0xd1, 0x2f, 0xdf, 0xd2, 0x37, 0x4c, 0x24, 0x80, 0xcc, 0xc0, 0xba, 0xa4, 0x0f, 0xb0,
                0x32, 0xa0, 0x39, 0x1b, 0xc0, 0x3a, 0xcd, 0xda, 0xb8, 0xfb, 0xa1, 0x29, 0x96,
            ][..],
            false,
            "5029706dbbb5ede1f35f8726a8cb5a90a5568ef277f8ce0c908a781d8833ef55",
        ),
    ] {
        let mut data = AFFINE_LATER.to_vec();
        data[558] = 0x55;
        data.splice(1240..1251, second.iter().copied());
        data.splice(941..953, first.iter().copied());
        data.splice(608..613, [0x68, 0x92, 0xd6, 0x6c, 0x07, 0xf8]);
        data.splice(
            575..583,
            [0x0a, 0xba, 0xe4, 0x16, 0x7b, 0x21, 0x65, 0x96, 0x20],
        );
        let aus = without_suffix_sei(&data);
        check_resampled_outputs(
            &aus,
            [
                "f93e3b0529c5f9c06104c4c195260428078d2b88a7f5437904920b9fb16e1c2f",
                hash,
            ],
            |i, _, top| {
                if i == 0 {
                    return;
                }
                let upper = aus[i].pictures().nth(2).unwrap();
                let wp = upper.slices()[0].controls.weights.as_ref().unwrap();
                assert_eq!(
                    wp.delta_chroma_offset_l1[2 - i],
                    weighted.then_some([-50, 57])
                );
                if i == 2 {
                    assert_eq!(wp.delta_luma_weight_l0[1], weighted.then_some(-1));
                }
                let slot_one = Some(Translation {
                    ref_idx: 1,
                    ..direct_vector(i)(0, 82).unwrap()
                });
                let pair = if i == 1 {
                    [None, slot_one]
                } else {
                    [slot_one, direct_vector(i)(0, 0)]
                };
                assert_eq!(top.subblock_at(60, 60), Some(pair));
            },
        );
    }
}

#[test]
fn resampled_gpm_uses_the_geometric_blend_between_weighted_neighbours() {
    // VTM 24.0. Same CABAC and 62×64 base window. Layer 2 first
    // uses GPM at POC 1. Both partitions use L0[0] with opposite
    // horizontal vectors. Only POC 1 changes in the second stream,
    // using Y/Cb/Cr weights 3/3/1 on L0 and 6/1/3 on L1 over 4/2/2.
    for (explicit, edge, neighbour, expected) in [
        (
            false,
            [833, 830],
            [233, 515, 522],
            [
                "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
                "944d74fdea18a0af63f92088066fbdf14a1b787da15b41e93761d4db1410562a",
            ],
        ),
        (
            true,
            [717, 777],
            [216, 702, 352],
            [
                "2b266532cb9c4a5132831dc0f2460127baa9f40309772eb35dedcc1648fb013a",
                "63dba66f9463c50cb4c231c5542f6bf43c940cd765e4a3ca837ae9e4b7e712f0",
            ],
        ),
    ] {
        let mut data = scaled_gpm_chain();
        data[343] = 0x7a;
        data[361] = 0xb9;
        data.splice(1082..1084, [0x6c, 0x0d, 0xe0]);
        if explicit {
            data.splice(
                793..795,
                [
                    0x59, 0xbd, 0x84, 0x90, 0x19, 0x98, 0x17, 0x72, 0x07, 0xd8, 0x19, 0x50, 0x1c,
                    0x8d, 0xe0,
                ],
            );
        } else {
            data.splice(793..795, [0x59, 0xb0, 0x37, 0x80]);
        }
        data.splice(396..398, [0x6c, 0x07, 0xf8]);
        let aus = without_suffix_sei(&data);
        check_resampled_outputs(&aus, expected, |i, middle, top| {
            check_sbcol(top, i, false);
            let pu = aus[i].pictures().nth(1).unwrap();
            let table = pu.slices()[0].controls.weights.as_ref().unwrap();
            let weighted = explicit && i == 1;
            assert_eq!(table.delta_luma_weight_l0[0], weighted.then_some(-1));
            assert_eq!(
                table.delta_chroma_offset_l1[0],
                weighted.then_some([-50, 57])
            );
            if i != 1 {
                return;
            }
            let map = middle.block_map().unwrap();
            let vector = direct_vector(i);
            for (y, mv) in [(0, vector(-16, 0)), (40, vector(16, 128))] {
                assert_eq!(
                    map.at(0, y).unwrap().motion,
                    InterMotion::Translational([mv, None])
                );
            }
            assert_eq!(map.at(0, 32).unwrap().motion, InterMotion::Geometric);
            assert!(map.subblock_at(0, 32).is_none());
            let sample = |x: usize, y: usize| {
                [
                    middle.rows(0).nth(y).unwrap()[x],
                    middle.rows(1).nth(y / 2).unwrap()[x / 2],
                    middle.rows(2).nth(y / 2).unwrap()[x / 2],
                ]
            };
            // DBF crosses the CU boundary. The interior samples stay
            // constant when the ordinary neighbour changes.
            assert_eq!(sample(10, 12), neighbour);
            assert_eq!([31, 32].map(|y| sample(16, y)[0]), edge);
            assert_eq!(sample(16, 35), [816, 457, 530]);
            assert_eq!(sample(16, 36), [292, 462, 531]);
        });
    }
}

#[test]
fn scaled_inherited_affine_preserves_the_above_then_left_chain() {
    // Re-encode the last two aff_merge_idx values with VTM 24.0.
    // B0 at (32,31) supplies (0,32), then A1 at (31,63) supplies
    // (32,32). Their shared gradient survives a change in RPR scale.
    for (scaled, hash) in [
        (
            false,
            "16fa94f3e1edb390cf29ab8a9954d90e7f0deaec384d8f0969a38d9e51c0ed8c",
        ),
        (
            true,
            "4e615513785a3a2b1049901b1e8e499247fe5e52cf9349916b204d2e959ff890",
        ),
    ] {
        let mut data = spatial_affine_above(scaled);
        assert_eq!(data[820..823], [0x61, 0x66, 0x06]);
        data[820..823].copy_from_slice(&[0x64, 0x1d, 0xe8]);
        check_resampled_outputs(
            &without_suffix_sei(&data),
            [
                "12618e9c6e7c0994d35b7ba59a7c3cf5b979e60f1ff7649a566eab84fc1d649a",
                hash,
            ],
            |i, _, top| {
                if i != 0 {
                    return;
                }
                for x in [0, 32] {
                    let cu = top.at(x, 32).unwrap();
                    assert!(cu.skip && cu.merge);
                    assert_eq!(cu.motion, InterMotion::Subblock);
                    assert_eq!((cu.rect.width, cu.rect.height), (32, 32));
                }
                let vector = direct_vector(i);
                for v in 0..8 {
                    for u in 0..16 {
                        let mv = vector(192 - 18 * u + 2 * v, -98 - 2 * u - 18 * v);
                        assert_eq!(
                            top.subblock_at(4 * u as u32, 32 + 4 * v as u32),
                            Some([mv, None])
                        );
                    }
                }
            },
        );
    }
}

#[test]
fn scaled_affine_weights_apply_to_zero_constructed_and_inherited_candidates() {
    // Recode the three upper PHs without TMVP and remove each SH's
    // collocated-list bit. All CABAC bytes remain unchanged.
    let mut data = AFFINE_INHERITED.to_vec();
    data[608..613].copy_from_slice(&[0x68, 0x92, 0xd6, 0x1f, 0xe0]);
    for start in [928, 1221] {
        data[start..start + 4].copy_from_slice(&[0xd1, 0x2b, 0x58, 0xde]);
    }
    let native = without_suffix_sei(&data);
    data.splice(
        575..583,
        [0x0a, 0xba, 0xe0, 0x16, 0x7b, 0x21, 0x65, 0x96, 0x20],
    );
    let weighted = |first: &[u8], later: &[u8]| {
        let mut data = data.clone();
        data[558] = 0x55;
        data[577] = 0xe4;
        for offset in [1224, 931] {
            data.splice(offset..offset + 2, later.iter().copied());
        }
        data.splice(612..614, first.iter().copied());
        without_suffix_sei(&data)
    };
    // At POC 0 the Zero, Const5 and both InheritedA entries all
    // have zero CPMVs, including in the 62×64 scaling window.
    // H.266 §7.4.9 (144) clips the derived offset, after applying the
    // weight. Clipping the signalled deltas first changes 5,120 chroma
    // samples in this VTM 24.0 sequence while leaving every Y sample intact.
    let extremes = weighted(
        &[
            0x10, 0x5c, 0x02, 0x02, 0x03, 0xf8, 0x07, 0xf0, 0x03, 0xf8, 0x00, 0x80, 0x80, 0x10,
            0x07, 0x01, 0xfc, 0x01, 0x01, 0x00, 0x80, 0x80, 0x10, 0x04, 0x07, 0xf0, 0x03, 0xf8,
            0x1f, 0xe0,
        ],
        &[
            0x58, 0x41, 0x70, 0x08, 0x08, 0x0f, 0xe0, 0x1f, 0xc0, 0x0f, 0xe0, 0x02, 0x02, 0x00,
            0x40, 0x1c, 0x07, 0xf0, 0x04, 0x04, 0x02, 0x02, 0x00, 0x40, 0x10, 0x1f, 0xc0, 0x0f,
            0xe0, 0xde,
        ],
    );
    for au in &extremes {
        let top = au.pictures().nth(2).unwrap();
        let wp = top.slices()[0].controls.weights.as_ref().unwrap();
        assert_eq!(wp.delta_chroma_offset_l0[0], Some([508, -512]));
        assert_eq!(wp.delta_chroma_offset_l1[0], Some([-512, 508]));
        assert_eq!(wp.delta_chroma_weight_l0[0], Some([127, -128]));
        assert_eq!(wp.delta_chroma_weight_l1[0], Some([-128, 127]));
    }
    for (aus, hash) in [
        (
            extremes,
            "404bf0394fd6ab5c70a7365a6300b13ac3f9178223d12af22eaa116dfe34d0ca",
        ),
        (
            native,
            "3715767725abdd6a01fe47efb91e4604c90747eea3b3c660c106317b4b0f08a6",
        ),
        (
            without_suffix_sei(&data),
            "491169134ad9042d83d9c9b0596c4d2add657a5b1f181e0e0dee249c9d54d009",
        ),
        (
            weighted(&[0xc0, 0x7f, 0x80], &[0x5b, 0x03, 0x78]),
            "491169134ad9042d83d9c9b0596c4d2add657a5b1f181e0e0dee249c9d54d009",
        ),
        (
            weighted(
                &[
                    0x6f, 0x61, 0x24, 0x06, 0x66, 0x05, 0xdc, 0x81, 0xf6, 0x06, 0x54, 0x07, 0x21,
                    0xfe,
                ],
                &[
                    0x59, 0xbd, 0x84, 0x90, 0x19, 0x98, 0x17, 0x72, 0x07, 0xd8, 0x19, 0x50, 0x1c,
                    0x8d, 0xe0,
                ],
            ),
            "424bebadf66b18deeb65f17f6d2c31ea3a4b07f47f4c99ffd37b70f004e2dc24",
        ),
    ] {
        check_resampled_outputs(
            &aus,
            [
                "f93e3b0529c5f9c06104c4c195260428078d2b88a7f5437904920b9fb16e1c2f",
                hash,
            ],
            |i, _, top| {
                if i == 0 {
                    for (x, y) in [(0, 32), (0, 56), (32, 32), (32, 56)] {
                        assert_eq!(top.at(x, y).unwrap().motion, InterMotion::Subblock);
                        assert_eq!(top.subblock_at(x, y), Some([direct_vector(0)(0, 0); 2]));
                    }
                }
            },
        );
    }
}

#[test]
fn resampled_gpm_preserves_same_list_and_cross_list_partitions_with_weights() {
    for (explicit, hash) in [
        (
            false,
            "2bc7a875d334ac4cba8e52d87745e05441a5ac87c0f2a9af8b5d0818c5527144",
        ),
        (
            true,
            "b6d2a3c029d21dd4c626beb70ff13b0d8d9010e4afbc60e009610e3111458758",
        ),
    ] {
        let aus = without_suffix_sei(&weighted_gpm_upper(explicit));
        check_resampled_outputs(&aus, [CHAIN_LOWER[1], hash], |i, _, top| {
            let vector = direct_vector(i);
            if i == 1 {
                assert_eq!(top.subblock_at(0, 32), Some([vector(0, 0); 2]));
                return;
            }
            // POC 0 uses L0 twice (+16 and +8). POC 2 selects L0
            // (−32) and L1 (0). Check the later merge in each picture.
            let (x, y, after, pair) = if i == 0 {
                (24, 0, 40, [vector(8, 0), vector(0, 0)])
            } else {
                (0, 16, 48, [vector(-32, 0); 2])
            };
            assert_eq!(top.at(x, y).unwrap().motion, InterMotion::Geometric);
            assert!(top.subblock_at(x, y).is_none());
            let neighbour = top.at(0, after).unwrap();
            assert!(neighbour.merge);
            assert_eq!(neighbour.motion, InterMotion::Translational(pair));
        });
    }
}

#[test]
fn resampled_ciip_blends_the_weighted_inter_prediction_before_the_residual() {
    // VTM 24.0. The CIIP at (24,0) has a reconstructed left border,
    // no top border and LMCS. The next affine CU inherits its motion.
    for (explicit, bi, samples, hash) in [
        (
            false,
            false,
            [481, 538, 546],
            "53e7842c0b4d2412689d34ed02cb85969fe63adcbfd8a161b1e93b9021dbb87f",
        ),
        (
            true,
            false,
            [399, 742, 358],
            "797cf34c4c6c004a2981c21722bc503826009dc79c67225cdd21155b8c4b0aee",
        ),
        (
            true,
            true,
            [460, 590, 516],
            "b918e49886350262149c3b3761b9905d04ad709b34d7dbc0fe4c74b6e3a72ff9",
        ),
    ] {
        let mut data = weighted_ciip_upper(explicit);
        if bi {
            // VTM BinEncoder_Std, same B slice at QP 35, merge_idx 2.
            data.splice(
                610..634,
                [
                    0xc1, 0x80, 0xd5, 0xcf, 0x97, 0xe9, 0x40, 0x29, 0x87, 0x6b, 0xfc, 0x7b, 0x8e,
                    0xcf, 0x29, 0xc8, 0x58, 0xb8, 0xb4, 0x25, 0xc9, 0xcb, 0x7a, 0x46,
                ],
            );
        }
        let aus = without_suffix_sei(&data);
        let pictures = LayeredDecoder::default()
            .decode_without_block_maps(&aus[0])
            .unwrap();
        let upper = pictures[2].as_ref().unwrap();
        assert_eq!(
            [
                upper.rows(0).nth(18).unwrap()[27],
                upper.rows(1).nth(9).unwrap()[13],
                upper.rows(2).nth(9).unwrap()[13],
            ],
            samples
        );
        check_resampled_outputs(&aus, [CHAIN_LOWER[1], hash], |i, _, top| {
            if i != 0 {
                return;
            }
            let vector = direct_vector(i);
            let pair = if bi {
                [vector(8, 0), vector(0, 0)]
            } else {
                [vector(16, 0), None]
            };
            let cu = top.at(24, 0).unwrap();
            assert!(cu.merge && !cu.skip);
            assert_eq!(cu.hpel_if_idx, None);
            assert_eq!(cu.motion, InterMotion::Translational(pair));
            assert_eq!(top.subblock_at(32, 0), Some(pair));
            assert_eq!(
                top.at(0, 40).unwrap().motion,
                InterMotion::Translational([vector(if bi { 0 } else { 8 }, 0), vector(0, 0)])
            );
        });
    }
}

#[test]
fn resampled_ciip_keeps_the_scaled_base_and_native_previous_upper() {
    let aus = without_suffix_sei(&gpm::mixed_spatial_ciip_upper());
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    check_resampled_outputs(&aus, [middle, gpm::MIXED_SPATIAL_CIIP_HASH], |i, _, top| {
        if i == 1 {
            let pair = [direct_vector(1)(16, 0), direct_vector(0)(0, 0)];
            for x in [12, 20, 24] {
                let cu = top.at(x, 0).unwrap();
                assert_eq!(cu.merge, x != 12);
                assert_eq!(cu.hpel_if_idx.is_none(), x == 24);
                assert_eq!(cu.motion, InterMotion::Translational(pair));
            }
            assert_eq!(top.subblock_at(32, 0), Some(pair));
            assert_eq!(top.subblock_at(60, 28), Some(pair));
        } else if i == 2 {
            assert_eq!(top.at(0, 16).unwrap().motion, InterMotion::Geometric);
        }
    });
}

#[test]
fn mixed_temporal_ciip_keeps_the_selected_spatial_or_temporal_merge_motion() {
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    for (temporal, hash) in gpm::MIXED_TEMPORAL_CIIP_VTM {
        let aus = without_suffix_sei(&gpm::mixed_temporal_ciip_upper(temporal));
        let upper = aus[1].pictures().nth(2).unwrap();
        assert_eq!(
            upper.slices()[0].collocated_reference(upper.picture_header()),
            Some((1, 0))
        );
        check_resampled_outputs(&aus, [middle, hash], |i, _, top| {
            if i == 1 {
                let left = [direct_vector(1)(0, 32), direct_vector(0)(0, 0)];
                let selected = if temporal {
                    [direct_vector(1)(-24, 28), None]
                } else {
                    left
                };
                assert_eq!(
                    top.at(20, 0).unwrap().motion,
                    InterMotion::Translational(left)
                );
                for x in [24, 32] {
                    let cu = top.at(x, 0).unwrap();
                    assert!(cu.merge && !cu.skip);
                    assert_eq!(cu.hpel_if_idx.is_none(), x == 24);
                    assert_eq!(cu.motion, InterMotion::Translational(selected));
                }
            } else if i == 2 {
                assert_eq!(top.at(0, 16).unwrap().motion, InterMotion::Geometric);
            }
        });
    }
}

#[test]
fn resampled_ciip_keeps_two_sample_chroma_inter_and_repeated_slots() {
    // VTM 24.0. All four active slots name layer 2, no LMCS. Scale
    // the 64×64 reference into the upper picture's 62×64 window.
    let mut data = CHAIN_DBF[..897].to_vec();
    data[867] |= 0x40;
    data.extend([0xea, 0x9d, 0x55, 0x20, 0xfc]);
    data.extend_from_slice(NARROW_CIIP);
    data.splice(881..889, DBF_LEFT);
    let aus = without_suffix_sei(&data);
    let pictures = LayeredDecoder::with_block_maps(1 << 20)
        .decode(&aus[0])
        .unwrap();
    let upper = pictures[2].as_ref().unwrap();
    let mut hash = Sha256::new();
    hash_samples(&mut hash, upper);
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "eb27a233daae2518857ffaef767b310534e18a46ce10007bde417fd04ff01378"
    );
    let map = upper.block_map().unwrap();
    for (x, y, width) in [(36, 8, 4), (40, 0, 16), (56, 0, 8)] {
        let cu = map.at(x, y).unwrap();
        assert_eq!(cu.rect.width, width);
        assert_eq!(cu.hpel_if_idx, None);
        let mv = Translation {
            ref_idx: 1,
            ..direct_vector(0)(0, 0).unwrap()
        };
        assert_eq!(cu.motion, InterMotion::Translational([Some(mv), None]));
    }
    // Across x=40 the chroma prediction switches to the CIIP blend.
    assert_eq!(upper.rows(0).nth(14).unwrap()[38..41], [526, 520, 535]);
    for c in [1, 2] {
        assert_eq!(upper.rows(c).nth(7).unwrap()[18..21], [386, 387, 368]);
    }
}

#[test]
fn ciip_and_the_next_affine_merge_keep_bcw_and_the_original_weight_slots() {
    // VTM 24.0 BinEncoder_Std, B slice, QP 35. Both lists repeat layer 2.
    // Only slot 0 is weighted. (12,0) selects slot 1 and signals bcw_idx 3.
    // §8.5.6.6.2 uses (980) here only for CIIP. The next CU uses (981).
    let mut scaled = weighted_gpm_upper(false);
    scaled.splice(
        583..624,
        [
            0x68, 0x91, 0xfb, 0xfa, 0x46, 0xe9, 0x84, 0x90, 0x19, 0x98, 0x17, 0x68, 0x81, 0xf6,
            0x06, 0x54, 0x07, 0x21, 0xfe, 0xf9, 0x3e, 0x08, 0x9c, 0x91, 0x18, 0x01, 0xd0, 0x5c,
            0xcc, 0xa6, 0xc3, 0xb4, 0x16, 0x24, 0xe6, 0xf4, 0xa0, 0x14, 0xc3, 0xb5, 0x9e, 0x3e,
            0x00, 0x7a, 0xde, 0x47, 0xfb, 0x95, 0x50, 0x66, 0x7d, 0x38, 0xf9, 0x8b, 0x80,
        ],
    );
    let mut native = scaled.clone();
    gpm::native_upper_window(&mut native);
    for (data, l1, samples, hash) in [
        (
            scaled,
            1,
            [[822, 542, 539], [471, 537, 545], [303, 526, 555]],
            "cbab269089f39a839c783a6e2d9ab79228f4f5583bc356919e8e33a3240f519c",
        ),
        (
            native,
            1,
            [[828, 542, 543], [484, 541, 544], [309, 526, 556]],
            "8afeab6211dd5c7c84cb6f3496fe803ceffbc788758bdf0fe7ff686ea14dfbe9",
        ),
        // Here both selected slots carry explicit weights, so no bcw_idx.
        (
            gpm::native_dual_ciip_upper(),
            0,
            [[960, 264, 760], [614, 270, 772], [402, 261, 797]],
            "6f71812a6520bf6d9d408ef2909a80afac6afd273398dc098410ff95819419c2",
        ),
    ] {
        let aus = without_suffix_sei(&data);
        let pictures = LayeredDecoder::default()
            .decode_without_block_maps(&aus[0])
            .unwrap();
        let upper = pictures[2].as_ref().unwrap();
        assert_eq!(
            [18, 27, 39].map(|x: usize| [
                upper.rows(0).nth(18).unwrap()[x],
                upper.rows(1).nth(9).unwrap()[x / 2],
                upper.rows(2).nth(9).unwrap()[x / 2],
            ]),
            samples
        );
        check_resampled_outputs(&aus, [CHAIN_LOWER[1], hash], |i, _, top| {
            if i != 0 {
                return;
            }
            let vector = |ref_idx, dx| {
                Some(Translation {
                    ref_idx,
                    ..direct_vector(0)(dx, 0).unwrap()
                })
            };
            let pair = [vector(1, 16), vector(l1, 0)];
            for x in [12, 20, 24] {
                let cu = top.at(x, 0).unwrap();
                assert_eq!(cu.merge, x != 12);
                assert_eq!(cu.hpel_if_idx.is_none(), x == 24);
                assert_eq!(cu.motion, InterMotion::Translational(pair));
            }
            assert_eq!(top.subblock_at(32, 0), Some(pair));
        });
    }
}

#[test]
fn resampled_ciip_and_gpm_use_distinct_windows_at_the_same_poc() {
    // VTM 24.0, OLS 2, Y/Cb/Cr across all three POCs, no DPH. The
    // four weights stay in list order. The GPM partitions use the
    // same two slots as CIIP, with no explicit weighting (§8.5.7).
    let both = "f9058312964f18881ba1370204f174dc22c9acc12ad686906b21051be1cf2277";
    for (data, gpm, samples, hashes) in [
        (
            gpm::scaled_dual_ciip_upper(),
            false,
            [611, 271, 773],
            [
                both,
                "856166566908a4d6812a7efc4479591ca46ab47e2a550637abc69befd30dbb3e",
            ],
        ),
        (
            gpm::scaled_dual_gpm_upper(),
            true,
            [425, 518, 521],
            [
                both,
                "8f0182ce876689bb4ced52776d01a8cd96fea58cfb5d80937c5ae87570df2ea3",
            ],
        ),
        (
            gpm::mixed_dual_ciip_upper(true),
            false,
            [539, 270, 774],
            [
                "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
                "aac7001651dab195c0980ad46c8fcb416898d6e6862ded81ed805237425b29ca",
            ],
        ),
    ] {
        let aus = without_suffix_sei(&data);
        let pictures = LayeredDecoder::default()
            .decode_without_block_maps(&aus[0])
            .unwrap();
        let upper = pictures[2].as_ref().unwrap();
        assert_eq!(
            [
                upper.rows(0).nth(18).unwrap()[27],
                upper.rows(1).nth(9).unwrap()[13],
                upper.rows(2).nth(9).unwrap()[13]
            ],
            samples
        );
        check_resampled_outputs(&aus, hashes, |i, _, top| {
            if i != 0 {
                return;
            }
            let pair = [
                Some(Translation {
                    ref_idx: 1,
                    ..direct_vector(0)(16, 0).unwrap()
                }),
                direct_vector(0)(0, 0),
            ];
            assert_eq!(
                top.at(20, 0).unwrap().motion,
                InterMotion::Translational(pair)
            );
            let cu = top.at(24, 0).unwrap();
            assert!(cu.merge && !cu.skip && cu.hpel_if_idx.is_none());
            assert_eq!(
                cu.motion,
                if gpm {
                    InterMotion::Geometric
                } else {
                    InterMotion::Translational(pair)
                }
            );
            assert_eq!(top.subblock_at(32, 0), Some(pair));
            assert_eq!(
                top.at(0, 40).unwrap().motion,
                InterMotion::Translational([direct_vector(0)(0, 0); 2])
            );
        });
    }
}

#[test]
fn weighted_ilrps_select_colpic_before_assigning_prediction_slots() {
    // VTM 24.0, OLS 2. Selecting layer 2 changes the CIIP vectors
    // and replaces the subsequent affine candidate with SbCol.
    for (middle, scaled, hashes) in [
        (
            false,
            false,
            [
                CHAIN_LOWER[1],
                "6f71812a6520bf6d9d408ef2909a80afac6afd273398dc098410ff95819419c2",
            ],
        ),
        (
            true,
            false,
            [
                CHAIN_LOWER[1],
                "d4ff3a91d666e89f04265e2c5d89885231607dc061288799ad1f9a60ad04e35d",
            ],
        ),
        (
            false,
            true,
            [
                "86e808692c1b7d0012f2b3ecad36060a69f773b79dabb05380712dab56824425",
                "7ebcd95c4dfc28bcb2aac1fedf96a610e49c05d6e478d0d637fa04dc60d8f732",
            ],
        ),
        (
            true,
            true,
            [
                "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
                "14cd4bcb3c102b86f5d0a0177d22a491f5644c42b13b861e332ff1fc2b23f2ec",
            ],
        ),
    ] {
        let data = if scaled {
            gpm::mixed_temporal_dual_ciip_upper(middle)
        } else {
            gpm::temporal_dual_ciip_upper(middle)
        };
        let aus = without_suffix_sei(&data);
        let upper = aus[0].pictures().nth(2).unwrap();
        let slot = usize::from(middle);
        assert_eq!(
            upper.slices()[0].collocated_reference(upper.picture_header()),
            Some((slot, slot))
        );
        let mut support = LayeredDecodeSupport::default();
        let first = preflight(&mut support, &aus[0], &[41, 98, 7]);
        preflight(&mut support, &aus[1], &[27, 15, 28]);
        let refs = &first[2].batch.references[0];
        assert_eq!(
            refs.collocated,
            Some(VvcReferenceSource::Picture {
                id: [41, 98][slot],
                poc: 0
            })
        );
        for list in &refs.lists {
            assert!(!list[slot].scale.unwrap().constraints_active);
            assert_eq!(list[1 - slot].scale.unwrap().constraints_active, scaled);
        }
        assert_ne!(refs.collocated, Some(refs.lists[slot][1 - slot].source));
        check_resampled_outputs(&aus, hashes, |i, _, top| {
            if i != 0 {
                return;
            }
            let vector = direct_vector(0);
            let pair = [
                Some(Translation {
                    ref_idx: 1,
                    ..vector(if middle { -16 } else { 16 }, 0).unwrap()
                }),
                vector(if middle { 16 } else { 0 }, 0),
            ];
            for x in [12, 20, 24] {
                let cu = top.at(x, 0).unwrap();
                assert_eq!(cu.hpel_if_idx.is_none(), x == 24);
                assert_eq!(cu.motion, InterMotion::Translational(pair));
            }
            // §8.5.5.3 (719). SbCol uses slot 0 of each list, both layer 0.
            let subblock = if middle { [vector(16, 0); 2] } else { pair };
            for y in (0..32).step_by(4) {
                for x in (32..64).step_by(4) {
                    assert_eq!(top.subblock_at(x, y), Some(subblock));
                }
            }
            assert_eq!(
                top.at(0, 40).unwrap().motion,
                InterMotion::Translational(if middle { pair } else { [vector(0, 0); 2] })
            );
        });
    }
}

#[test]
fn resampled_gpm_uses_the_temporal_merge_list_before_sbcol() {
    let aus = without_suffix_sei(&gpm::mixed_temporal_dual_gpm_upper());
    check_resampled_outputs(
        &aus,
        [
            "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
            "1e9c2ba304ac0b7f508aacdb4d979bbf79310a9a46206f5227f17b35f2cce825",
        ],
        |i, _, top| {
            if i == 0 {
                assert_eq!(top.at(24, 0).unwrap().motion, InterMotion::Geometric);
                assert_eq!(top.subblock_at(32, 0), Some([direct_vector(0)(16, 0); 2]));
            }
        },
    );
}

#[test]
fn resampled_const6_follows_only_an_available_sbcol() {
    // VTM 24.0, OLS 2. The signalled ColPic and affine syntax stay
    // the same except for the index of Const6 in (685).
    for (sbcol, hash) in [
        (
            true,
            "a4df873369d02f31ae7b88946b2bf1d5b127d1dbf45811287c53fe1ab4e0fb8e",
        ),
        (
            false,
            "81ac6e384f24e5bea58e6fff4a5618dd289a02e6604b3d85769d857f002c7064",
        ),
    ] {
        let aus = without_suffix_sei(&gpm::temporal_affine_upper(sbcol));
        check_resampled_outputs(
            &aus,
            [
                "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
                hash,
            ],
            |i, middle, top| {
                if i != 0 {
                    return;
                }
                let (x, y) = if sbcol { (40, 16) } else { (48, 24) };
                let centre = middle.block_map().unwrap().at(x, y).unwrap();
                assert_eq!(centre.motion != InterMotion::NotInter, sbcol);
                let vector = direct_vector(0);
                let selected = if sbcol {
                    [
                        Some(Translation {
                            ref_idx: 1,
                            ..vector(-16, 0).unwrap()
                        }),
                        vector(16, 0),
                    ]
                } else {
                    [vector(16, 128); 2]
                };
                assert_eq!(
                    top.at(24, 0).unwrap().motion,
                    InterMotion::Translational(selected)
                );
                for y in (0..32).step_by(4) {
                    for x in (32..64).step_by(4) {
                        assert_eq!(top.subblock_at(x, y), Some(selected));
                    }
                }
            },
        );
    }
}

#[test]
fn resampled_const3_uses_the_bottom_right_corner_and_the_scaled_base() {
    let aus = without_suffix_sei(&gpm::temporal_const3_upper(CHAIN_SBCOL));
    check_resampled_outputs(
        &aus,
        [
            "4bd6a13cc23c497272a95c9ae319a4d434be7b43276f1c18401a54fecbcc7f06",
            "086a40a7c2454bd58737bbdc23e87c4099d0f65032b2a2ea9ee81b310b9f0a34",
        ],
        |_, _, top| {
            let vector = direct_vector(0);
            for y in (0..32).step_by(4) {
                for (x, dx) in [(12, 28), (16, 20)] {
                    assert_eq!(top.subblock_at(x, y), Some([vector(dx, 0), None]));
                }
            }
            assert_eq!(top.subblock_at(32, 0), Some([vector(-12, 0); 2]));
            assert_eq!(
                top.at(0, 40).unwrap().motion,
                InterMotion::Translational([vector(20, 0), None])
            );
        },
    );
}

#[test]
fn resampled_temporal_affine_preserves_per_list_predictors_and_control_points() {
    use gpm::TemporalAffine::{self, Amvp, Const2, Const4};

    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    for (case, hash) in TemporalAffine::VTM {
        // The non-translational models select only the scaled base.
        // Enabling PROF must therefore leave these samples unchanged.
        let enabled = without_suffix_sei(&case.upper(false));
        check_resampled_outputs(&enabled, [middle, hash], |_, _, _| {});
        let aus = without_suffix_sei(&case.upper(true));
        check_resampled_outputs(&aus, [middle, hash], |i, _, top| {
            if i != 0 {
                return;
            }
            let mv = direct_vector(0);
            match case {
                Const2 => {
                    assert!(top.at(0, 40).unwrap().merge);
                    for (y, dy) in [(40, 16), (44, 48), (48, 80), (52, 112)] {
                        for x in (0..32).step_by(4) {
                            assert_eq!(top.subblock_at(x, y), Some([None, mv(16, dy)]));
                        }
                    }
                }
                Const4 => {
                    assert!(top.at(16, 16).unwrap().skip);
                    check_const4_grid(top);
                }
                Amvp => {
                    assert!(!top.at(0, 0).unwrap().merge);
                    let l1 = Some(Translation {
                        ref_idx: 1,
                        ..mv(0, 0).unwrap()
                    });
                    for (y, dx) in (0..32).step_by(4).zip([20, 19, 19, 18, 18, 17, 17, 16]) {
                        for (x, dy) in (0..32)
                            .step_by(4)
                            .zip([128, 129, 129, 130, 130, 131, 131, 132])
                        {
                            assert_eq!(top.subblock_at(x, y), Some([mv(dx, dy), l1]));
                        }
                    }
                }
            }
        });
    }
}

fn check_const4_grid(top: &BlockMap) {
    let mv = direct_vector(0);
    // VTM MotionBufL0/L1. The unselected TL slot must not
    // replace the control point derived from TR + BL − BR.
    let diagonals = [-96, -64, -32, 0, 32, 64, 96];
    for (row, y) in (16..32).step_by(4).enumerate() {
        for (col, x) in (16..32).step_by(4).enumerate() {
            assert_eq!(
                top.subblock_at(x, y),
                Some([mv(16, diagonals[row + col]); 2])
            );
        }
    }
}

fn check_prof_pair<const N: usize>(
    upper: impl Fn(bool) -> Vec<u8>,
    prof_poc: usize,
    expected: [&str; 2],
    changed: [usize; N],
    explicit: bool,
    tmvp: Option<bool>,
) -> Vec<Picture> {
    let [off, on] = [true, false].map(|disabled| {
        let aus = without_suffix_sei(&upper(disabled));
        let pu = aus[prof_poc].pictures().nth(2).unwrap();
        assert_eq!(pu.picture_header().ph_prof_disabled_flag, Some(disabled));
        assert_eq!(pu.picture_header().ph_temporal_mvp_enabled_flag, tmvp);
        assert_eq!(pu.config().picture().pps_weighted_bipred_flag, explicit);
        let weights = pu.slices()[0].controls.weights.as_ref();
        assert_eq!(weights.is_some(), explicit);
        if let Some(w) = weights {
            assert!(w.delta_luma_weight_l0[0].is_some());
            assert!(w.delta_luma_weight_l1[0].is_some());
        }
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let mut hash = Sha256::new();
        let upper: Vec<_> = aus
            .iter()
            .map(|au| {
                let p = decoder.decode(au).unwrap().pop().unwrap().unwrap();
                assert!(p.hash_checks().next().is_none());
                hash_samples(&mut hash, &p);
                p
            })
            .collect();
        assert_eq!(
            format!("{:x}", hash.finalize()),
            expected[usize::from(!disabled)]
        );
        upper
    });
    assert_eq!(on.len(), changed.len());
    for (i, (a, b)) in off.iter().zip(&on).enumerate() {
        assert_eq!(a.block_map().unwrap(), b.block_map().unwrap());
        for c in 0..3 {
            let differences = a
                .rows(c)
                .flatten()
                .zip(b.rows(c).flatten())
                .filter(|(a, b)| a != b)
                .count();
            assert_eq!(differences, if c == 0 { changed[i] } else { 0 });
        }
    }

    on
}

#[test]
fn mixed_affine_prof_refines_only_native_luma_before_weighting() {
    use gpm::MixedProf;

    for (case, expected, changed) in MixedProf::VTM {
        let on = check_prof_pair(
            |disabled| case.upper(disabled),
            0,
            expected,
            [changed, 0, 0],
            case != MixedProf::DefaultL1,
            Some(true),
        );
        let map = on[0].block_map().unwrap();
        if case == MixedProf::CroppedL1 {
            assert_eq!((map.crop.x, map.crop.y, on[0].size()), (2, 4, (60, 58)));
        }
        check_const4_grid(map);
    }
}

#[test]
fn spatial_prof_preserves_both_slots_and_feeds_the_next_upper_picture() {
    use gpm::SpatialProf;

    for (case, expected, changed) in SpatialProf::VTM {
        let l0 = case == SpatialProf::L0;
        for upper in [SpatialProf::upper, SpatialProf::direct_smvd] {
            let pictures = check_prof_pair(
                |disabled| upper(case, disabled),
                0,
                expected,
                changed,
                true,
                l0.then_some(false),
            );
            check_spatial_prof_grid(
                pictures[0].block_map().unwrap(),
                case,
                1,
                direct_vector(0)(0, 0),
            );
            for (previous, picture) in pictures[1..].iter().enumerate() {
                assert_eq!(
                    picture.block_map().unwrap().at(0, 0).unwrap().motion,
                    InterMotion::Translational([direct_vector(previous)(0, 0); 2])
                );
            }
        }
    }
}

fn check_spatial_prof_grid(
    map: &BlockMap,
    case: gpm::SpatialProf,
    native_slot: u8,
    scaled: Option<Translation>,
) {
    for y in (0..32).step_by(4) {
        for x in (0..32).step_by(4) {
            let native = Some(Translation {
                ref_idx: native_slot,
                ..direct_vector(0)(2 - y, 2 + x).unwrap()
            });
            assert_eq!(
                map.subblock_at(x as u32, y as u32),
                Some(case.pair(native, scaled))
            );
        }
    }
}

#[test]
fn spatial_prof_uses_the_previous_upper_and_the_current_scaled_base() {
    for (case, expected, changed) in gpm::SpatialProf::LOCAL_VTM {
        let pictures = check_prof_pair(
            |disabled| case.local_upper(disabled),
            1,
            expected,
            changed,
            true,
            Some(false),
        );
        check_spatial_prof_grid(
            pictures[1].block_map().unwrap(),
            case,
            0,
            direct_vector(1)(0, 0),
        );
        let last = pictures[2].block_map().unwrap();
        assert_eq!(last.at(0, 16).unwrap().motion, InterMotion::Geometric);
        assert_eq!(
            last.at(0, 0).unwrap().motion,
            InterMotion::Translational(case.pair(direct_vector(1)(0, 0), direct_vector(2)(0, 0)))
        );
    }
}

#[test]
fn spatial_prof_leaves_scaled_affine_and_ciip_controls_unchanged() {
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    for (data, hash) in [
        (
            gpm::mixed_dual_ciip_upper(false),
            "aac7001651dab195c0980ad46c8fcb416898d6e6862ded81ed805237425b29ca",
        ),
        (
            gpm::prof_amvp_without_tmvp(),
            "7cc7ceba6f49bb5463998106fa148b06152ffd186ea48183ce583fa9038360db",
        ),
    ] {
        check_resampled_outputs(&without_suffix_sei(&data), [middle, hash], |_, _, _| {});
    }
}

#[test]
fn weighted_dual_ilrp_rejects_a_shifted_colpic_or_prediction_slot_and_can_restart() {
    let good = without_suffix_sei(&gpm::mixed_temporal_dual_ciip_upper(true));
    let bad = without_suffix_sei(&gpm::shifted_temporal_dual_ciip_upper(true));
    let upper = bad[0].pictures().nth(2).unwrap();
    assert_eq!(
        upper.slices()[0].collocated_reference(upper.picture_header()),
        Some((1, 1))
    );
    let status = LayeredDecodeSupport::default()
        .advance(&bad[0], &[0, 1, 2], |_, _| unreachable!())
        .unwrap();
    let refs = &status.batches[2].batch.references[0];
    assert_eq!(
        refs.collocated,
        Some(VvcReferenceSource::Picture { id: 1, poc: 0 })
    );
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let good_first = decoder.decode(&good[0]).unwrap();
    for error in [
        failure(status.support, Some(2)),
        failure(decoder.decode(&bad[0]), Some(2)),
    ] {
        assert!(matches!(
            error,
            DecodeError::Unsupported("multiple inter-layer prediction tools")
        ));
    }
    assert!(matches!(
        failure(decoder.decode(&good[1]), None),
        DecodeError::MissingReference
    ));
    // §7.4.8. The same shifted base at L0[0] is not a legal ColPic,
    // even though layer 2 still has the exact current geometry.
    let invalid = without_suffix_sei(&gpm::shifted_temporal_dual_ciip_upper(false));
    assert!(matches!(
        failure(decoder.decode_without_block_maps(&invalid[0]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "incompatible collocated reference geometry"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&good[1]), None),
        DecodeError::MissingReference
    ));
    let restored = decoder.decode_without_block_maps(&good[0]).unwrap();
    let before = good_first[2].as_ref().unwrap();
    let after = restored[2].as_ref().unwrap();
    for c in 0..3 {
        assert!(after.rows(c).eq(before.rows(c)));
    }
}

#[test]
fn smvd_keeps_the_two_direct_layers_distinct_at_the_last_active_slot() {
    let (data, upper) = gpm::repeated_direct_smvd();
    let aus = without_suffix_sei(&data);
    let steps = preflight_three_layers(&aus);
    let pu = aus[0].pictures().nth(2).unwrap();
    assert!(pu.config().sequence().sps_smvd_enabled_flag);
    assert_eq!(pu.picture_header().ph_mvd_l1_zero_flag, Some(false));
    let refs = &steps[0][2].batch.references[0];
    for (list, entries) in refs.lists.iter().enumerate() {
        assert_eq!(entries.len(), 15);
        for (slot, entry) in entries.iter().enumerate() {
            let id = if slot == 14 { list } else { 1 - list };
            assert!(entry.active);
            assert_eq!(entry.source, VvcReferenceSource::Picture { id, poc: 0 });
            assert_eq!(entry.scale.unwrap().constraints_active, id == 0);
        }
    }
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    check_resampled_outputs(&aus, [middle, upper], |i, _, map| {
        if i == 0 {
            let last = |x, y| {
                Some(Translation {
                    ref_idx: 14,
                    ..direct_vector(0)(x, y).unwrap()
                })
            };
            check_spatial_prof_grid(map, gpm::SpatialProf::L1, 14, last(0, 0));
            assert_eq!(
                map.at(32, 32).unwrap().motion,
                InterMotion::Translational([last(0, 0), last(-20, 24)])
            );
        } else {
            assert_eq!(
                map.at(0, 0).unwrap().motion,
                InterMotion::Translational([direct_vector(i - 1)(0, 0); 2])
            );
        }
    });
}

#[test]
fn spatial_prof_rejects_shifted_references_with_or_without_smvd() {
    for enabled in [false, true] {
        reject_mixed_prof(
            &gpm::shifted_spatial_prof(enabled),
            "multiple inter-layer prediction tools",
        );
    }
}

#[test]
fn spatial_prof_selects_the_base_even_when_the_middle_layer_shares_its_poc() {
    let good = without_suffix_sei(&gpm::SpatialProf::L1.local_upper(false));
    let steps = preflight_three_layers(&good);
    let refs = &steps[1][2].batch.references[0];
    assert_eq!(
        refs.lists[0][0].source,
        VvcReferenceSource::Picture { id: 3, poc: 1 }
    );
    assert_eq!(steps[1][1].batch.poc, 1);
    assert_ne!(refs.lists[0][0].source.id(), Some(steps[1][1].id));
}

#[test]
fn mixed_temporal_amvp_uses_the_native_colpic_for_the_scaled_list() {
    for (case, expected, changed) in gpm::SpatialProf::LOCAL_TEMPORAL_VTM {
        let pictures = check_prof_pair(
            |disabled| case.local_temporal_upper(disabled),
            1,
            expected,
            changed,
            true,
            Some(true),
        );
        let map = pictures[1].block_map().unwrap();
        let scaled = match case {
            gpm::SpatialProf::L0 => direct_vector(1)(0, 0),
            gpm::SpatialProf::L1 => direct_vector(1)(-24, 28),
        };
        check_spatial_prof_grid(map, case, 0, scaled);
        for (x, y) in [(32, 0), (0, 32), (32, 32)] {
            assert_eq!(
                map.at(x, y).unwrap().motion,
                InterMotion::Translational(case.pair(direct_vector(0)(-24, 28), scaled))
            );
        }
        assert_eq!(
            pictures[2].block_map().unwrap().at(0, 16).unwrap().motion,
            InterMotion::Geometric
        );
    }
}

#[test]
fn a_mixed_spatial_colpic_exports_both_reference_markings_for_temporal_amvp() {
    for (case, expected, changed) in gpm::SpatialProf::EXPORTED_VTM {
        let pictures = check_prof_pair(
            |disabled| case.exported_upper(disabled),
            2,
            expected,
            changed,
            true,
            Some(true),
        );
        let (dx, dy) = match case {
            gpm::SpatialProf::L0 => (24, -28),
            gpm::SpatialProf::L1 => (-24, 28),
        };
        let col = pictures[1].block_map().unwrap();
        assert_eq!(
            col.at(32, 32).unwrap().motion,
            InterMotion::Translational(
                case.pair(direct_vector(0)(dx, dy), direct_vector(1)(-dx, -dy))
            )
        );
        check_temporal_amvp_grid(&pictures[2], case, dx, dy, direct_vector(2)(-dx, -dy));
    }
}

#[test]
fn a_shared_native_strp_supplies_only_the_short_term_temporal_candidate() {
    for (case, expected, changed) in gpm::SpatialProf::SHARED_STRP_VTM {
        let pictures = check_prof_pair(
            |disabled| case.shared_strp_upper(disabled),
            2,
            expected,
            changed,
            true,
            Some(true),
        );
        assert_eq!(
            pictures[1].block_map().unwrap().at(32, 32).unwrap().motion,
            InterMotion::Translational([direct_vector(0)(24, -28), direct_vector(0)(-24, 28)])
        );
        let (dx, dy) = match case {
            gpm::SpatialProf::L0 => (24, -28),
            gpm::SpatialProf::L1 => (-24, 28),
        };
        check_temporal_amvp_grid(&pictures[2], case, dx, dy, direct_vector(2)(0, 0));
    }
}

fn check_temporal_amvp_grid(
    picture: &Picture,
    case: gpm::SpatialProf,
    dx: i32,
    dy: i32,
    scaled: Option<Translation>,
) {
    let map = picture.block_map().unwrap();
    for y in (0..32).step_by(4) {
        for x in (0..32).step_by(4) {
            let native = direct_vector(1)(dx + 2 - y, dy + 2 + x);
            assert_eq!(
                map.subblock_at(x as u32, y as u32),
                Some(case.pair(native, scaled))
            );
        }
    }
}

#[test]
fn an_exported_mixed_colpic_requires_the_original_short_term_slot() {
    let good = without_suffix_sei(&gpm::SpatialProf::L0.exported_upper(false));
    let col = good[1].pictures().nth(2).unwrap();
    assert_eq!(
        col.picture_header().ph_temporal_mvp_enabled_flag,
        Some(false)
    );
    let steps = preflight_three_layers(&good);
    let local = &steps[1][2].batch.references[0].lists[0][0];
    assert_eq!(local.target, VvcReferenceTarget::ShortTerm(0));
    assert_eq!(local.source, VvcReferenceSource::Picture { id: 2, poc: 0 });
    assert_eq!(
        steps[2][2].batch.references[0].collocated,
        Some(VvcReferenceSource::Picture { id: 5, poc: 1 })
    );
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    decoder.decode_without_block_maps(&good[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode(&good[2]), None),
        DecodeError::MissingReference
    ));
    for au in &good {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn mixed_temporal_amvp_rejects_a_resampled_colpic_in_output_order() {
    let mut data = gpm::SpatialProf::L1.local_temporal_upper(false);
    let good = without_suffix_sei(&data);
    let mut support = LayeredDecodeSupport::default();
    preflight(&mut support, &good[0], &[0, 1, 2]);
    let second = preflight(&mut support, &good[1], &[3, 4, 5]);
    assert_eq!(
        second[2].batch.references[0].collocated,
        Some(VvcReferenceSource::Picture { id: 2, poc: 0 })
    );
    data[887] |= 0x80; // §7.4.8. L0[0] is resampled.
    let bad = without_suffix_sei(&data);
    preflight(&mut support, &bad[0], &[0, 1, 2]);
    assert!(matches!(
        support.advance(&bad[1], &[3, 4, 5], |_, _| unreachable!()),
        Err(VvcCodecError::InvalidPicture {
            reason: "incompatible collocated reference geometry"
        })
    ));
    assert!(
        support
            .advance(&good[1], &[3, 4, 5], |_, _| unreachable!())
            .is_err()
    );
    preflight(&mut support, &good[0], &[0, 1, 2]);
    preflight(&mut support, &good[1], &[3, 4, 5]);
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    decoder.decode(&bad[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode_without_block_maps(&bad[1]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "incompatible collocated reference geometry"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&good[1]), None),
        DecodeError::MissingReference
    ));
    for au in &good {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn mixed_sbcol_uses_the_native_colpic_and_the_selected_scaled_list() {
    let aus = without_suffix_sei(&gpm::mixed_sbcol_upper());
    let upper = aus[1].pictures().nth(2).unwrap();
    assert_eq!(
        upper.slices()[0].collocated_reference(upper.picture_header()),
        Some((1, 0))
    );
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    check_resampled_outputs(&aus, [middle, gpm::MIXED_SBCOL_HASH], |i, _, top| {
        if i == 1 {
            let pair = [direct_vector(1)(0, 32), direct_vector(0)(0, 0)];
            assert_eq!(
                top.at(24, 0).unwrap().motion,
                InterMotion::Translational(pair)
            );
            let sb = top.at(32, 0).unwrap();
            assert!(sb.merge && !sb.skip);
            assert_eq!(sb.motion, InterMotion::Subblock);
            for y in (0..32).step_by(4) {
                for x in (32..64).step_by(4) {
                    assert_eq!(
                        top.subblock_at(x, y),
                        Some([direct_vector(1)(-24, 28), None])
                    );
                }
            }
        } else if i == 2 {
            assert_eq!(top.at(0, 16).unwrap().motion, InterMotion::Geometric);
        }
    });
}

#[test]
fn displaced_mixed_sbcol_preserves_both_lists_in_every_subblock() {
    let aus = without_suffix_sei(&gpm::displaced_sbcol_upper());
    let upper = aus[2].pictures().nth(2).unwrap();
    assert_eq!(
        upper.slices()[0].collocated_reference(upper.picture_header()),
        Some((0, 0))
    );
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    check_resampled_outputs(&aus, [middle, gpm::DISPLACED_SBCOL_HASH], |i, _, top| {
        if i != 2 {
            return;
        }
        let left = [direct_vector(1)(-336, -32), direct_vector(2)(-24, 28)];
        assert_eq!(
            top.at(24, 28).unwrap().motion,
            InterMotion::Translational(left)
        );
        assert_eq!(top.at(32, 0).unwrap().motion, InterMotion::Subblock);
        // VTM MotionBuf. Three columns sample ColPic's affine CU.
        // The fourth column samples the adjacent translational CU.
        for y in (0..32).step_by(4) {
            for x in (32..64).step_by(4) {
                let (dx, dy) = if x >= 56 {
                    (24, -28)
                } else {
                    ([-2, 6, 14, 22][y / 8], [-10, -18, -26][(x - 32) / 8])
                };
                assert_eq!(
                    top.subblock_at(x as u32, y as u32),
                    Some([direct_vector(1)(dx, dy), direct_vector(2)(-dx, -dy)])
                );
            }
        }
    });
}

#[test]
fn mixed_const6_follows_ciip_with_or_without_a_centre_candidate() {
    let mut later = gpm::mixed_sbcol_upper();
    // BinEncoder_Std, QP 45. Code merge_subblock_idx = 1.
    later[915..937].copy_from_slice(&[
        0xd1, 0xe9, 0xdd, 0x93, 0xcc, 0x15, 0x0c, 0xd7, 0x41, 0xc3, 0xb3, 0xfa, 0x92, 0xe0, 0x0d,
        0xfa, 0x16, 0xaa, 0x8d, 0x2b, 0x0d, 0x58,
    ]);
    let mut absent = gpm::displaced_sbcol_upper();
    // Swap ColPic's list markings. Neither matches at the centre.
    absent[885..887].copy_from_slice(&[0x25, 0xa6]);
    let middle = "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c";
    // DecoderApp -p 2. Const6 follows SbCol at index 1 or occupies
    // index 0 itself. Both CUs use the CIIP neighbour's two slots.
    for (data, index, vector, hash) in [
        (
            later,
            1,
            (0, 32),
            "7294ce347cf6d5e7ac8a6daed39eb0fdb09305a09ea6fb1dd0a511ed2efb7217",
        ),
        (
            absent,
            2,
            (-352, 0),
            "cff89ba83b0525692d8bb2f6504d67fcff8743b67f4307aefeee15bad661fdab",
        ),
    ] {
        let aus = without_suffix_sei(&data);
        check_resampled_outputs(&aus, [middle, hash], |i, _, top| {
            if i == index {
                let pair = [
                    direct_vector(1)(vector.0, vector.1),
                    direct_vector(if i == 1 { 0 } else { 2 })(0, 0),
                ];
                assert_eq!(
                    top.at(24, 0).unwrap().motion,
                    InterMotion::Translational(pair)
                );
                let affine = top.at(32, 0).unwrap();
                assert!(affine.merge && !affine.skip);
                assert_eq!(affine.motion, InterMotion::Subblock);
                for (x, y) in [(32, 0), (60, 28)] {
                    assert_eq!(top.subblock_at(x, y), Some(pair));
                }
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational(pair)
                );
            }
        });
    }
}

#[test]
fn mixed_affine_inheritance_after_sbcol_refines_only_native_luma() {
    let pictures = check_prof_pair(
        gpm::inherited_mixed_upper,
        1,
        gpm::INHERITED_MIXED_HASHES,
        [0, 587, 345],
        true,
        Some(true),
    );
    let map = pictures[1].block_map().unwrap();
    let affine = map.at(32, 0).unwrap();
    assert!(affine.merge && affine.skip);
    assert_eq!(affine.motion, InterMotion::Subblock);
    // VTM MotionBuf, original 1/16 luma units on both lists.
    for y in (0..32).step_by(4) {
        for x in (32..64).step_by(4) {
            let (dx, dy) = (y - 2, -x - 2);
            assert_eq!(
                map.subblock_at(x as u32, y as u32),
                Some([direct_vector(0)(dx, dy), direct_vector(1)(-dx, -dy)])
            );
        }
    }
    assert_eq!(
        pictures[2].block_map().unwrap().at(0, 16).unwrap().motion,
        InterMotion::Geometric
    );
}

#[test]
fn mixed_affine_padding_keeps_zero_motion_with_an_in_bounds_corner() {
    // VTM 24.0, QP 45. At (32,32), both collocated slots are LT.
    // Only L1 matches. There are no spatial corners at (0,0), so
    // index 1 after SbCol is still the zero candidate.
    let mut data = gpm::SpatialProf::L0.local_temporal_upper(false);
    data.splice(901..910, [0xf9, 0x65, 0xf1, 0x56, 0x51, 0xc2, 0x28]);
    let aus = without_suffix_sei(&data);
    let expected = [
        "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
        "8c745d2090357d5155446848d7cb1b61728bec3216868212701ff0309c1fc940",
    ];
    check_resampled_outputs(&aus, expected, |i, _, top| {
        if i == 0 {
            let other = Translation {
                ref_idx: 1,
                ..direct_vector(0)(0, 0).unwrap()
            };
            assert_eq!(
                top.at(32, 32).unwrap().motion,
                InterMotion::Translational([direct_vector(0)(-24, 28), Some(other)])
            );
        } else if i == 1 {
            let first = top.at(0, 0).unwrap();
            assert!(first.merge && first.skip);
            assert_eq!(first.motion, InterMotion::Subblock);
            for (x, y) in [(0, 0), (28, 28)] {
                assert_eq!(
                    top.subblock_at(x, y),
                    Some([direct_vector(0)(0, 0), direct_vector(1)(0, 0)])
                );
            }
        }
    });
}

#[test]
fn mixed_const4_uses_each_zero_slot_with_its_own_colpic_marking() {
    let pictures = check_prof_pair(
        gpm::mixed_const4_upper,
        2,
        gpm::MIXED_CONST4_HASHES,
        [0, 0, 96],
        true,
        Some(true),
    );
    let col = pictures[1].block_map().unwrap();
    assert_eq!(
        col.at(32, 32).unwrap().motion,
        InterMotion::Translational([direct_vector(0)(24, -28), direct_vector(1)(-24, 28)])
    );
    let map = pictures[2].block_map().unwrap();
    let cu = map.at(16, 16).unwrap();
    assert!(cu.merge && cu.skip);
    assert_eq!(cu.motion, InterMotion::Subblock);
    // VTM MotionBuf in 1/16 luma units. The gradient on each list
    // is nonzero, but only the native STRP contributes PROF.
    for row in 0..4 {
        for column in 0..4 {
            let dx = 3 * (row + column + 1);
            let dy = -dx - 4;
            assert_eq!(
                map.subblock_at(16 + 4 * column as u32, 16 + 4 * row as u32),
                Some([direct_vector(1)(dx, dy), direct_vector(2)(-dx, -dy)])
            );
        }
    }
    assert_eq!(
        map.at(32, 32).unwrap().motion,
        InterMotion::Translational([direct_vector(1)(20, -24), direct_vector(2)(-20, 24)])
    );
}

#[test]
fn native_tmvp_exports_the_immediate_short_term_reference() {
    // POC 1 enables TMVP, but POC 0 supplies only long-term motion.
    // In the longer stream POC 2 selects SbCol from POC 1. Const4
    // gets the same nonzero corner at (32,32), one picture later.
    let mut spatial = gpm::mixed_const4_upper(false);
    spatial[884..901].copy_from_slice(&gpm::SHARED_TMVP_HEADER);
    let mut from_l1 = gpm::shared_tmvp_chain();
    from_l1[1191] &= !0x40; // sh_collocated_from_l0_flag
    for (data, list, expected) in [
        (
            spatial,
            0,
            [
                "c1d84494e616cb75b9182d27440add8e6147efe725dc74bfa5cb1af11a75cc4c",
                "dcde192cd08832ebed79dbb98b97a6e97902278656896411aa136e35f1fadd2c",
            ],
        ),
        (gpm::shared_tmvp_chain(), 0, gpm::SHARED_TMVP_HASHES),
        (from_l1, 1, gpm::SHARED_TMVP_HASHES),
    ] {
        let aus = without_suffix_sei(&data);
        let last = aus.len() - 1;
        let producer = aus[last - 1].pictures().nth(2).unwrap();
        assert_eq!(
            producer.slices()[0].collocated_reference(producer.picture_header()),
            Some((list, 0))
        );
        check_resampled_outputs(&aus, expected, |i, _, top| {
            if i == 1 {
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(0)(24, -28),
                        direct_vector(0)(-24, 28)
                    ])
                );
            } else if i == last {
                let native = direct_vector(i - 1);
                for (x, y, dx, dy) in [(16, 16, 3, -7), (20, 24, 12, -16), (28, 28, 21, -25)] {
                    assert_eq!(top.subblock_at(x, y), Some([native(dx, dy), None]));
                }
                // The next translational CU still uses both original lists.
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([native(20, -24), direct_vector(i)(0, 0)])
                );
            } else if i == 2 {
                for (x, y, dx, dy) in [(0, 0, -2, -2), (16, 16, 14, -18), (32, 32, 24, -28)] {
                    assert_eq!(
                        top.subblock_at(x, y),
                        Some([direct_vector(1)(dx, dy), direct_vector(1)(-dx, -dy)])
                    );
                }
            }
        });
    }
}

#[test]
fn native_colpic_uses_each_producing_lists_own_distance() {
    for (from_l0, hash) in gpm::DISTINCT_TMVP_VTM {
        let aus = without_suffix_sei(&gpm::distinct_tmvp_chain(from_l0));
        let producer = aus[2].pictures().nth(2).unwrap();
        assert_eq!(
            producer.slices()[0].collocated_reference(producer.picture_header()),
            Some((usize::from(!from_l0), 0))
        );
        let expected = [gpm::SHARED_TMVP_HASHES[0], hash];
        check_resampled_outputs(&aus, expected, |i, _, top| {
            if i == 2 {
                let pair = if from_l0 {
                    [direct_vector(1)(24, -28), direct_vector(0)(-48, 56)]
                } else {
                    [direct_vector(0)(48, -56), direct_vector(1)(-24, 28)]
                };
                assert_eq!(top.subblock_at(32, 32), Some(pair));
            } else if i == 3 {
                // §8.5.2.12. Const4 reads L0 from (32,32). The two
                // distances give the same temporal corner (24,−28).
                for (x, y, dx, dy) in [(16, 16, 3, -7), (28, 28, 21, -25)] {
                    assert_eq!(
                        top.subblock_at(x, y),
                        Some([direct_vector(2)(dx, dy), None])
                    );
                }
            }
        });
    }
}

#[test]
fn the_actual_strp_slot_changes_the_temporal_distance_for_equal_vectors() {
    // VTM 24.0. The same RPL, ColPic and vectors at (32,32).
    // Only the last CU's ref_idx_l0 changes between the two streams.
    for (slot, tail, hash, [dx, dy]) in [
        (
            0,
            [0xa2, 0x69, 0x64],
            "d7886000c47856f23ca75ca205d0ee69f411c55c4fb162c59255bac99611f032",
            [45, -53],
        ),
        (
            1,
            [0xa3, 0x2a, 0xad],
            "c47ba731c7482f8dfcdd2b6f09acf47442b1ccfddff2c105d582252c86622b3c",
            [27, -32],
        ),
    ] {
        let mut data = gpm::shared_tmvp_chain();
        data.splice(
            1188..1208,
            [
                0xd4, 0x26, 0xca, 0x9d, 0x36, 0xe9, 0x84, 0x90, 0x19, 0x98, 0x17, 0x72, 0x07, 0xd8,
                0x19, 0x50, 0x1c, 0x8d, 0xe0, 0xf5, 0x4d, 0x2f, 0x4e, 0xf5, 0x3f, 0x1a, 0xe4, 0xd3,
                0x88,
            ]
            .into_iter()
            .chain(tail),
        );
        let aus = without_suffix_sei(&data);
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, map| {
            if i == 2 {
                let mv = Translation {
                    ref_idx: slot,
                    ..direct_vector(usize::from(1 - slot))(48, -56).unwrap()
                };
                assert_eq!(
                    map.at(32, 32).unwrap().motion,
                    InterMotion::Translational([Some(mv), direct_vector(1)(-24, 28)])
                );
            } else if i == 3 {
                assert_eq!(
                    map.subblock_at(28, 28),
                    Some([direct_vector(2)(dx, dy), None])
                );
            }
        });
    }
}

#[test]
fn both_native_lists_preserve_their_order_and_nonzero_colpic_slot() {
    for (from_l0, hash, [dx, dy]) in gpm::MULTI_TMVP_VTM {
        let aus = without_suffix_sei(&gpm::multi_tmvp_chain(from_l0));
        let producer = aus[2].pictures().nth(2).unwrap();
        let slice = &producer.slices()[0];
        assert_eq!(slice.active_counts(), [2, 2]);
        let list = usize::from(!from_l0);
        assert_eq!(
            slice.collocated_reference(producer.picture_header()),
            Some((list, 1))
        );
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, map| {
            if i == 2 {
                let second = |poc, x, y| {
                    Some(Translation {
                        ref_idx: 1,
                        ..direct_vector(poc)(x, y).unwrap()
                    })
                };
                let pair = if from_l0 {
                    [second(1, -24, 28), second(0, 72, -84)]
                } else {
                    [second(0, -24, 28), second(1, 48, -56)]
                };
                assert_eq!(
                    map.at(32, 32).unwrap().motion,
                    InterMotion::Translational(pair)
                );
            } else if i == 3 {
                assert_eq!(
                    map.subblock_at(20, 24),
                    Some([direct_vector(2)(dx, dy), None])
                );
            }
        });
    }
}

#[test]
fn native_sbcol_keeps_repeated_and_inactive_strps_distinct() {
    // VTM produces the same pixels in both streams. L0[1] either
    // repeats active POC 1 or is inactive and names POC 0.
    let repeated = &[
        0xd4, 0x26, 0xd4, 0xe9, 0x4d, 0xd3, 0x09, 0x20, 0x33, 0x30, 0x2e, 0xe4, 0x0f, 0xb0, 0x32,
        0xa0, 0x39, 0x1b, 0xc0,
    ];
    let inactive = &[
        0xd4, 0x26, 0xca, 0x99, 0x6f, 0x61, 0x24, 0x06, 0x66, 0x05, 0xdc, 0x81, 0xf6, 0x06, 0x54,
        0x07, 0x23, 0x78,
    ];
    for (col, header) in [(1, &repeated[..]), (0, &inactive[..])] {
        let mut data = gpm::shared_tmvp_chain();
        data.splice(1188..1205, header.iter().copied());
        let aus = without_suffix_sei(&data);
        let producer = aus[2].pictures().nth(2).unwrap();
        let slice = &producer.slices()[0];
        assert_eq!(
            slice.collocated_reference(producer.picture_header()),
            Some((0, col))
        );
        let mut order = VvcLayeredOutputOrder::default();
        order.observe_au(&aus[0], &[0, 1, 2]).unwrap();
        order.observe_au(&aus[1], &[3, 4, 5]).unwrap();
        let batches = order.observe_au(&aus[2], &[6, 7, 8]).unwrap();
        let refs = &batches[2].batch.references[0];
        assert_eq!(
            refs.collocated,
            Some(VvcReferenceSource::Picture { id: 5, poc: 1 })
        );
        let second = refs.lists[0][1];
        assert_eq!(second.active, col == 1);
        assert_eq!(
            second.source,
            if col == 1 {
                refs.lists[0][0].source
            } else {
                VvcReferenceSource::Picture { id: 2, poc: 0 }
            }
        );
        check_resampled_outputs(&aus, gpm::SHARED_TMVP_HASHES, |i, _, top| {
            if i == 2 {
                assert_eq!(
                    top.subblock_at(32, 32),
                    Some([direct_vector(1)(24, -28), direct_vector(1)(-24, 28)])
                );
            } else if i == 3 {
                assert_eq!(
                    top.subblock_at(20, 24),
                    Some([direct_vector(2)(12, -16), None])
                );
            }
        });
    }
}

#[test]
fn identical_motion_keeps_the_weight_of_the_actual_repeated_slot() {
    // VTM 24.0. Same POC and vector. L0[1] repeats POC 1 without
    // the explicit weights of L0[0], or is inactive and missing (POC 5).
    let mut repeated = gpm::shared_tmvp_chain();
    repeated.splice(
        1188..1208,
        [
            0xd4, 0x26, 0xd4, 0xe9, 0xb7, 0x4c, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x90, 0x3e, 0xc0,
            0xca, 0x80, 0xe4, 0x6f, 0xf5, 0x4d, 0x2f, 0x4e, 0xf5, 0x3f, 0x1a, 0xe4, 0xd3, 0x88,
            0xa3, 0x2a, 0xad,
        ],
    );
    let mut inactive = gpm::shared_tmvp_chain();
    inactive.splice(
        1188..1208,
        [
            0xd4, 0x26, 0xc5, 0x36, 0x52, 0xde, 0xc2, 0x48, 0x0c, 0xcc, 0x0b, 0xb9, 0x03, 0xec,
            0x0c, 0xa8, 0x0e, 0x46, 0xf0, 0xf5, 0x4e, 0xd3, 0x73, 0xa5, 0x32, 0x3f, 0xad, 0x94,
            0x79, 0x19, 0x05, 0xf0,
        ],
    );
    for (data, slot, hash) in [
        (
            &repeated,
            1,
            "c6ae25d48a0c3c9f412784303e49daaf812e2b02ee70ba5cad71aad424d87a07",
        ),
        (
            &inactive,
            0,
            "d7886000c47856f23ca75ca205d0ee69f411c55c4fb162c59255bac99611f032",
        ),
    ] {
        let aus = without_suffix_sei(data);
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let l0 = Translation {
                    ref_idx: slot,
                    ..direct_vector(1)(48, -56).unwrap()
                };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([Some(l0), direct_vector(1)(-24, 28)])
                );
            } else if i == 3 {
                assert_eq!(
                    top.subblock_at(28, 28),
                    Some([direct_vector(2)(45, -53), None])
                );
            }
        });
    }
    // Change only strp_entry_sign_flag. The active POC 3 is missing.
    inactive[1190] &= !0x40;
    let bad = without_suffix_sei(&inactive);
    let good = without_suffix_sei(&repeated);
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    for au in &good {
        decoder.decode(au).unwrap();
    }
    for au in &bad[..2] {
        decoder.decode_without_block_maps(au).unwrap();
    }
    assert!(matches!(
        failure(decoder.decode(&bad[2]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "missing active reference picture"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&good[3]), None),
        DecodeError::MissingReference
    ));
    for au in &good {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn the_last_active_slot_and_colpic_index_are_independent() {
    for (last_col, hash, [x, y, dx, dy]) in gpm::FULL_TMVP_VTM {
        let aus = without_suffix_sei(&gpm::full_tmvp_chain(last_col));
        let producer = aus[2].pictures().nth(2).unwrap();
        let slice = &producer.slices()[0];
        assert_eq!(slice.active_counts(), [15, 15]);
        assert_eq!(
            slice.collocated_reference(producer.picture_header()),
            Some((0, if last_col { 14 } else { 0 }))
        );
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let last = |poc, x, y| {
                    Some(Translation {
                        ref_idx: 14,
                        ..direct_vector(poc)(x, y).unwrap()
                    })
                };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([last(1, -24, 28), last(0, x, y)])
                );
            } else if i == 3 {
                assert_eq!(
                    top.subblock_at(20, 24),
                    Some([direct_vector(2)(dx, dy), None])
                );
            }
        });
    }
}

#[test]
fn a_p_colpic_exports_only_its_real_l0_motion_to_either_list() {
    for (second, hash, [dx, dy]) in gpm::P_COLPIC_VTM {
        let aus = without_suffix_sei(&gpm::p_colpic_chain(second));
        let producer = aus[2].pictures().nth(2).unwrap();
        let slice = &producer.slices()[0];
        assert_eq!(slice.slice_type(), codec_vvc::access::VvcSliceType::P);
        assert_eq!(slice.active_counts(), [1 + u8::from(second), 0]);
        assert_eq!(
            slice.collocated_reference(producer.picture_header()),
            Some((0, usize::from(second)))
        );
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let mv = Translation {
                    ref_idx: u8::from(second),
                    ..direct_vector(1)(24, -28).unwrap()
                };
                if second {
                    assert_eq!(
                        top.at(32, 32).unwrap().motion,
                        InterMotion::Translational([Some(mv), None])
                    );
                } else {
                    assert_eq!(top.subblock_at(32, 32), Some([Some(mv), None]));
                }
            } else if i == 3 {
                let mut expected = [None; 2];
                expected[usize::from(second)] = direct_vector(2)(dx, dy);
                assert_eq!(top.subblock_at(20, 24), Some(expected));
            }
        });
    }
}

#[test]
fn a_p_colpic_keeps_l1_inactive_and_uses_its_own_collocated_slot() {
    for second in [false, true] {
        let aus = without_suffix_sei(&gpm::p_colpic_chain(second));
        let batches = preflight_three_layers(&aus);
        let refs = &batches[2][2].batch.references[0];
        assert_eq!(
            refs.collocated,
            Some(VvcReferenceSource::Picture { id: 5, poc: 1 })
        );
        if second {
            assert!(refs.lists[1].is_empty());
            assert_ne!(refs.collocated, Some(refs.lists[0][0].source));
        } else {
            assert!(refs.lists[1].iter().all(|r| !r.active));
            assert_eq!(refs.lists[1][2].source, VvcReferenceSource::Missing);
        }
    }
}

#[test]
fn a_mixed_inactive_strp_can_be_missing_or_supply_the_next_colpic() {
    for (keep, expected) in [
        (false, gpm::SHARED_TMVP_HASHES),
        (true, gpm::RETAINED_TMVP_HASHES),
    ] {
        let aus = without_suffix_sei(&gpm::inactive_tmvp_chain(keep));
        let mut order = VvcLayeredOutputOrder::default();
        let retained = VvcReferenceSource::Picture { id: 5, poc: 1 };
        for (i, au) in aus.iter().enumerate() {
            let result = order
                .observe_au(au, &[3 * i, 3 * i + 1, 3 * i + 2])
                .unwrap();
            let refs = &result[2].batch.references[0];
            if i == 3 {
                let tail = refs.lists[1][1];
                assert!(!tail.active);
                assert_eq!(
                    tail.target,
                    VvcReferenceTarget::ShortTerm(if keep { 1 } else { 5 })
                );
                assert_eq!(
                    tail.source,
                    if keep {
                        retained
                    } else {
                        VvcReferenceSource::Missing
                    }
                );
                assert_eq!(
                    refs.collocated,
                    Some(VvcReferenceSource::Picture { id: 8, poc: 2 })
                );
            } else if i == 4 {
                assert_eq!(refs.collocated, Some(retained));
                assert_eq!(refs.lists[0][0].source, retained);
            }
        }
        check_resampled_outputs(&aus, expected, |i, _, top| {
            if i == 3 {
                assert_eq!(
                    top.subblock_at(20, 24),
                    Some([direct_vector(2)(12, -16), None])
                );
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([direct_vector(2)(20, -24), direct_vector(3)(0, 0)])
                );
            } else if i == 4 {
                assert_eq!(
                    top.subblock_at(20, 24),
                    Some([direct_vector(1)(40, -52), None])
                );
            }
        });
    }
}

#[test]
fn an_unused_active_slot_is_not_an_inactive_strp_tail() {
    // VTM 24.0. Activate L1[1] and recode the explicit ref_idx_l1
    // bins at QP 45. Every CU still selects index 0.
    let mut data = gpm::shared_tmvp_chain();
    data.splice(
        data.len() - 28..,
        [
            0xd5, 0x24, 0xde, 0x7a, 0x5b, 0xd8, 0x49, 0x01, 0x99, 0x81, 0x76, 0x88, 0x1f, 0x60,
            0x65, 0x40, 0x72, 0x37, 0x80, 0xfa, 0xe9, 0x56, 0x60, 0x4a, 0x59, 0xfa, 0xe8, 0x0b,
            0xf0, 0x60,
        ],
    );
    let aus = without_suffix_sei(&data);
    let top = aus[3].pictures().nth(2).unwrap();
    assert_eq!(top.slices()[0].active_counts(), [1, 2]);
    check_resampled_outputs(&aus, gpm::SHARED_TMVP_HASHES, |i, _, top| {
        if i == 3 {
            assert_eq!(
                top.at(32, 32).unwrap().motion,
                InterMotion::Translational([direct_vector(2)(20, -24), direct_vector(3)(0, 0)])
            );
        }
    });
    // Change only the STRP sign in the last slice header. Even though
    // no CU selects L1[1], it must resolve when active (now POC 5).
    let mut lost = data.clone();
    let sign = lost.len() - 27;
    lost[sign] ^= 0x10;
    check_missing_final_strp(&lost, &data);
}

#[test]
fn mixed_temporal_slots_keep_their_own_weights_and_colocated_motion() {
    for (full, hash) in gpm::MIXED_SLOT_VTM {
        let aus = without_suffix_sei(&gpm::mixed_slot_chain(full));
        let mut order = VvcLayeredOutputOrder::default();
        let index = if full { 14 } else { 1 };
        let list = usize::from(!full);
        for (i, au) in aus.iter().enumerate() {
            let step = order
                .observe_au(au, &[3 * i, 3 * i + 1, 3 * i + 2])
                .unwrap();
            let refs = &step[2].batch.references[0];
            if i == 3 {
                let upper = au.pictures().nth(2).unwrap();
                let slice = &upper.slices()[0];
                assert_eq!(slice.active_counts(), if full { [15, 15] } else { [1, 2] });
                assert_eq!(
                    slice.collocated_reference(upper.picture_header()),
                    Some((list, usize::from(index)))
                );
                assert_eq!(
                    refs.collocated,
                    Some(VvcReferenceSource::Picture { id: 5, poc: 1 })
                );
                assert_eq!(
                    refs.lists[list][0].source,
                    VvcReferenceSource::Picture { id: 9, poc: 3 }
                );
                if full {
                    for slots in &refs.lists {
                        assert!(slots[14].active && !slots[15].active);
                        assert_eq!(slots[15].source, VvcReferenceSource::Missing);
                    }
                }
            } else if i == 4 {
                assert_eq!(
                    refs.collocated,
                    Some(VvcReferenceSource::Picture { id: 11, poc: 3 })
                );
            }
        }
        check_resampled_outputs(&aus, [gpm::RETAINED_TMVP_HASHES[0], hash], |i, _, top| {
            let indexed = |dx_16, dy_16| {
                Some(Translation {
                    ref_idx: index,
                    reference: VvcReferenceSource::Picture { id: (), poc: 1 },
                    dx_16,
                    dy_16,
                })
            };
            let expected = match (i, full) {
                (3, false) => [direct_vector(2)(20, -24), indexed(-48, 56)],
                (3, true) => [indexed(48, -56), indexed(-48, 56)],
                (4, false) => [direct_vector(3)(16, -20), direct_vector(4)(0, 0)],
                (4, true) => [direct_vector(4)(0, 0), direct_vector(3)(-16, 20)],
                _ => return,
            };
            assert_eq!(
                top.at(32, 32).unwrap().motion,
                InterMotion::Translational(expected)
            );
        });
    }
}

#[test]
fn mixed_motion_without_tmvp_exports_the_ilrp_marking_to_the_next_colpic() {
    for mmvd in [false, true] {
        let aus = without_suffix_sei(&gpm::mixed_export_chain(mmvd));
        let producer = aus[3].pictures().nth(2).unwrap();
        assert_eq!(producer.config().sequence().sps_mmvd_enabled_flag, mmvd);
        assert_eq!(
            producer.picture_header().ph_temporal_mvp_enabled_flag,
            Some(false)
        );
        assert_eq!(producer.picture_header().ph_prof_disabled_flag, Some(true));
        let steps = preflight_three_layers(&aus);
        let refs = &steps[3][2].batch.references[0];
        assert_eq!(refs.collocated, None);
        assert_eq!(refs.lists[0][0].source.id(), Some(8));
        assert_eq!(refs.lists[1][0].source.id(), Some(9));
        assert_eq!(
            steps[4][2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 11, poc: 3 })
        );
        check_resampled_outputs(&aus, gpm::MIXED_EXPORT_VTM, |i, _, top| {
            if i == 3 {
                assert_eq!(
                    top.at(0, 0).unwrap().motion,
                    InterMotion::Translational([direct_vector(2)(4, 0), direct_vector(3)(0, -4)])
                );
            } else if i == 4 {
                check_exported_const4(top, gpm::SpatialProf::L0);
            }
        });
    }
}

#[test]
fn a_sole_dependent_colpic_distinguishes_const6_from_sbcol_at_index_zero() {
    use gpm::SpatialProf;
    let original = SpatialProf::DEPENDENT_MERGE_VTM
        .into_iter()
        .map(|(case, scaled, hashes)| {
            (
                case,
                case.dependent_merge_chain(scaled),
                (!scaled).then_some([0, 0]),
                true,
                hashes,
            )
        });
    let translated = SpatialProf::TRANSLATED_MERGE_VTM.into_iter().flat_map(
        |(case, offset, disabled, hashes)| {
            case.translated_merge_variants(offset, disabled)
                .map(move |data| (case, data, Some(offset), disabled, hashes))
        },
    );
    for (case, data, translation, disabled, hashes) in original.chain(translated) {
        let aus = without_suffix_sei(&data);
        let steps = preflight_three_layers(&aus);
        let refs = &steps[3][2].batch.references[0];
        let [direct, local] = case.pair(0, 1);
        let pu = aus[3].pictures().nth(2).unwrap();
        assert_eq!(pu.picture_header().ph_prof_disabled_flag, Some(disabled));
        assert_eq!(
            pu.slices()[0].collocated_reference(pu.picture_header()),
            Some((direct, 5))
        );
        for list in &steps[3][1].batch.references[0].lists {
            assert_eq!(
                list[0].source,
                VvcReferenceSource::Picture { id: 9, poc: 3 }
            );
            let scale = list[0].scale.unwrap();
            assert_eq!(scale.constraints_active, translation != Some([0, 0]));
            assert_eq!(
                [scale.x, scale.y],
                [if translation.is_none() { 15872 } else { 16384 }, 16384]
            );
            assert_eq!(scale.translation, translation);
        }
        assert!(!refs.lists[direct][5].scale.unwrap().constraints_active);
        let col = refs.lists[direct][5].source;
        assert_eq!(col, VvcReferenceSource::Picture { id: 10, poc: 3 });
        assert_eq!(refs.collocated, Some(col));
        assert_eq!(refs.lists[local][0].source.id(), Some(8));
        for list in &refs.lists {
            assert_eq!(list[14].source, col);
        }
        assert_eq!(
            steps[4][2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 11, poc: 3 })
        );
        let translated = translation.is_some_and(|v| v != [0, 0]);
        assert_eq!(
            steps[4][2].batch.references[0].lists[1][0].source.id(),
            Some(if translated { 13 } else { 12 })
        );
        check_resampled_outputs(&aus, hashes, |i, middle, top| {
            if i < 3 {
                return;
            }
            if i == 3 {
                // The base window changes ColPic samples but not its
                // original motion at the displaced inter centre.
                assert_eq!(
                    middle.rows(0).nth(8).unwrap()[24],
                    match translation {
                        None => 312,
                        Some([0, 0]) => 341,
                        Some([2, 0]) => 292,
                        Some([0, 2]) => 345,
                        Some([2, 2]) => 301,
                        Some([-2, 0]) => 361,
                        Some([0, -2]) => 336,
                        Some([-2, -2]) => 359,
                        _ => unreachable!(),
                    }
                );
                assert_eq!(
                    middle.block_map().unwrap().at(24, 8).unwrap().motion,
                    InterMotion::Translational([direct_vector(3)(16, 0), None])
                );
            }
            // VTM MotionBuf. At POC 3 the displaced centre is intra
            // at (24,24) on L0 and inter at (24,8) on L1.
            assert_eq!(top.at(16, 16).unwrap().motion, InterMotion::Subblock);
            for y in 0..4 {
                for x in 0..4 {
                    let vectors = match (i, case) {
                        (3, SpatialProf::L0) => [
                            direct_vector(3)(20, 0),
                            direct_vector(2)(-32 - 64 * x, -36 - 64 * y),
                        ],
                        (3, SpatialProf::L1) => [None, direct_vector(3)(16, 0)],
                        (4, SpatialProf::L0) => [direct_vector(3)(0, 0), direct_vector(4)(0, 0)],
                        (4, SpatialProf::L1) => [None, direct_vector(4)(16, x + y - 3)],
                        _ => unreachable!(),
                    };
                    assert_eq!(
                        top.subblock_at(16 + 4 * x as u32, 16 + 4 * y as u32),
                        Some(vectors)
                    );
                }
            }
        });
    }
}

#[test]
fn a_translated_base_can_be_active_on_both_colpic_and_consumer() {
    use gpm::SpatialProf;
    for (case, left, slot, hashes) in SpatialProf::SHARED_BASE_VTM {
        let aus = without_suffix_sei(&case.shared_translated_base(left, slot));
        let steps = preflight_three_layers(&aus);
        let refs = &steps[3][2].batch.references[0];
        let [direct, local] = case.pair(0, 1);
        let base = &steps[3][1].batch.references[0].lists[0][0];
        assert!(base.active);
        assert_eq!(base.source, VvcReferenceSource::Picture { id: 9, poc: 3 });
        assert_eq!(base.scale.unwrap().translation, Some([left, 0]));
        assert_eq!(refs.lists[direct][slot], *base);
        let col = &refs.lists[direct][5];
        assert_eq!(col.source, VvcReferenceSource::Picture { id: 10, poc: 3 });
        assert_eq!(refs.collocated, Some(col.source));
        assert!(!col.scale.unwrap().constraints_active);
        assert_eq!(refs.lists[local][0].source.id(), Some(8));
        assert_eq!(
            steps[4][2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 11, poc: 3 })
        );
        check_resampled_outputs(&aus, hashes, |i, _, top| {
            if i == 3 {
                // L0 selects Const6 and L1 selects SbCol. Both keep
                // the leading slot while the next block selects 14.
                let vectors = match case {
                    SpatialProf::L0 => [direct_vector(3)(20, 0), direct_vector(2)(-32, -36)],
                    SpatialProf::L1 => [None, direct_vector(3)(16, 0)],
                };
                assert_eq!(top.subblock_at(16, 16), Some(vectors));
                let InterMotion::Translational(mv) = top.at(16, 0).unwrap().motion else {
                    panic!("expected weighted prediction")
                };
                assert_eq!(mv.map(|m| m.unwrap().ref_idx), [14, 14]);
                assert_eq!(
                    (mv[direct].unwrap().dx_16, mv[direct].unwrap().dy_16),
                    (16, 0)
                );
            }
        });
    }
}

#[test]
fn a_translated_ilrp_keeps_both_direct_layers_with_local_or_disabled_tmvp() {
    use gpm::SpatialProf;
    for (case, slot, col, smvd, hashes) in SpatialProf::LOCAL_TRANSLATION_VTM {
        let aus = without_suffix_sei(&case.local_translation(slot, col, smvd));
        let steps = preflight_three_layers(&aus);
        let [direct, local] = case.pair(0, 1);
        let upper = aus[3].pictures().nth(2).unwrap();
        assert_eq!(upper.config().sequence().sps_smvd_enabled_flag, smvd);
        assert_eq!(upper.picture_header().ph_mvd_l1_zero_flag, Some(false));
        assert_eq!(
            upper.slices()[0].collocated_reference(upper.picture_header()),
            col.map(|j| (local, j))
        );
        let refs = &steps[3][2].batch.references[0];
        let base = &steps[3][1].batch.references[0].lists[0][0];
        assert_eq!(base.source, VvcReferenceSource::Picture { id: 9, poc: 3 });
        assert_eq!(
            base.scale.unwrap().translation,
            Some([case.pair(2, -2)[0], 0])
        );
        assert_eq!(refs.lists[direct][slot], *base);
        let middle = &refs.lists[direct][14 - slot];
        assert_eq!(
            middle.source,
            VvcReferenceSource::Picture { id: 10, poc: 3 }
        );
        assert!(!middle.scale.unwrap().constraints_active);
        let prev = &refs.lists[local][0];
        assert_eq!(prev.source, VvcReferenceSource::Picture { id: 8, poc: 2 });
        assert_eq!(
            refs.collocated,
            col.map(|j| {
                assert_eq!(refs.lists[local][j], *prev);
                prev.source
            })
        );
        assert_eq!(
            steps[4][2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 11, poc: 3 })
        );
        check_resampled_outputs(&aus, hashes, |i, _, top| {
            if i == 3 {
                // SbCol uses only the local STRP. With TMVP disabled
                // the same subblock selects a bi-affine candidate.
                let vectors = match (case, col) {
                    (SpatialProf::L0, Some(_)) => [None, direct_vector(2)(2, 18)],
                    (SpatialProf::L1, Some(_)) => [direct_vector(2)(14, -18), None],
                    (SpatialProf::L0, None) => [direct_vector(3)(4, 0), direct_vector(2)(-32, -36)],
                    (SpatialProf::L1, None) => [direct_vector(2)(4, 0), direct_vector(3)(-31, -35)],
                };
                assert_eq!(top.subblock_at(16, 16), Some(vectors));
                let InterMotion::Translational(mv) = top.at(16, 0).unwrap().motion else {
                    panic!("expected weighted prediction")
                };
                assert_eq!(mv.map(|m| m.unwrap().ref_idx), [14, 14]);
                assert_eq!(
                    (mv[direct].unwrap().dx_16, mv[direct].unwrap().dy_16),
                    (0, 0)
                );
            }
        });
    }
}

#[test]
fn a_translated_base_cannot_replace_the_native_colpic() {
    use gpm::SpatialProf;
    let mut decoder = LayeredDecoder::default();
    for left in [-2, 2] {
        let bad = without_suffix_sei(&SpatialProf::L0.shared_translated_base(left, 5));
        for au in &bad[..3] {
            decoder.decode_without_block_maps(au).unwrap();
        }
        assert!(matches!(
            failure(decoder.decode(&bad[3]), None),
            DecodeError::Syntax(VvcCodecError::InvalidPicture {
                reason: "incompatible collocated reference geometry"
            })
        ));
        assert!(matches!(
            failure(decoder.decode(&bad[4]), None),
            DecodeError::MissingReference
        ));
        let good = without_suffix_sei(&SpatialProf::L0.shared_translated_base(left, 14));
        for au in &good {
            decoder.decode(au).unwrap();
        }
    }
}

#[test]
fn a_sole_dependent_colpic_can_use_zero_padding_after_the_last_affine_candidate() {
    for (case, hash) in gpm::SpatialProf::DEPENDENT_ZERO_VTM {
        let aus = without_suffix_sei(&case.dependent_zero_chain());
        check_resampled_outputs(&aus, [NATIVE_FOUR_PICTURE_MIDDLE, hash], |i, _, top| {
            if i == 3 {
                let vectors = case.pair(direct_vector(2)(0, 0), direct_vector(3)(0, 0));
                for y in (16..32).step_by(4) {
                    for x in (16..32).step_by(4) {
                        assert_eq!(top.subblock_at(x, y), Some(vectors));
                    }
                }
            }
        });
    }
}

#[test]
fn a_colpic_with_only_ilrps_infers_zero_sym_mvd_for_explicit_bi_prediction() {
    for enabled in [false, true] {
        let aus = without_suffix_sei(&gpm::bi_colpic(enabled));
        let pu = aus[3].pictures().nth(1).unwrap();
        assert_eq!(pu.config().sequence().sps_smvd_enabled_flag, enabled);
        assert_eq!(pu.picture_header().ph_mvd_l1_zero_flag, Some(false));
        let steps = preflight_three_layers(&aus);
        for list in &steps[3][1].batch.references[0].lists {
            assert_eq!(list.len(), 1);
            assert!(list[0].active);
            assert_eq!(
                list[0].source,
                VvcReferenceSource::Picture { id: 9, poc: 3 }
            );
            assert_eq!(list[0].scale.unwrap().translation, Some([-2, 0]));
        }
        let top = &steps[3][2].batch.references[0];
        assert_eq!(
            top.collocated,
            Some(VvcReferenceSource::Picture { id: 10, poc: 3 })
        );
        assert_eq!(top.lists[0][14].source.id(), Some(9));
        assert_eq!(top.lists[1][14].source.id(), Some(10));
        check_resampled_outputs(&aus, gpm::BI_COLPIC_VTM, |i, middle, top| {
            if i == 3 {
                let blocks = middle.block_map().unwrap();
                for (x, y) in [(0, 0), (16, 0), (0, 16), (32, 0), (0, 32), (32, 32)] {
                    let cu = blocks.at(x, y).unwrap();
                    assert!(!cu.merge);
                    assert_eq!(
                        cu.motion,
                        InterMotion::Translational([direct_vector(3)(0, 0); 2])
                    );
                }
                assert_eq!(
                    top.subblock_at(16, 16),
                    Some([direct_vector(3)(0, 0), None])
                );
            } else if i == 4 {
                assert_eq!(
                    top.subblock_at(16, 16),
                    Some([None, direct_vector(4)(0, -3)])
                );
            }
        });
    }
}

#[test]
fn dependent_colpic_exports_the_middle_ilrp_for_a_later_same_layer_lookup() {
    for (case, hashes) in gpm::SpatialProf::DEPENDENT_EXPORT_VTM {
        let aus = without_suffix_sei(&case.dependent_export_chain());
        let steps = preflight_three_layers(&aus);
        let [local, direct] = case.pair(0, 1);
        let middle = &steps[3][1].batch.references[0];
        for list in &middle.lists {
            assert_eq!(
                list[0].source,
                VvcReferenceSource::Picture { id: 9, poc: 3 }
            );
        }
        let producer = &steps[3][2].batch.references[0];
        let col = producer.lists[direct][0].source;
        assert_eq!(col, VvcReferenceSource::Picture { id: 10, poc: 3 });
        assert_eq!(producer.collocated, Some(col));
        assert_eq!(producer.lists[local][0].source.id(), Some(8));
        let consumer = &steps[4][2].batch.references[0];
        let col = consumer.lists[local][0].source;
        assert_eq!(col, VvcReferenceSource::Picture { id: 11, poc: 3 });
        assert_eq!(consumer.collocated, Some(col));
        assert_eq!(consumer.lists[direct][0].source.id(), Some(12));
        check_resampled_outputs(&aus, hashes, |i, middle, top| {
            if i == 3 {
                assert_eq!(
                    middle.block_map().unwrap().at(16, 48).unwrap().motion,
                    InterMotion::Translational([direct_vector(3)(16, 0), None])
                );
                let [a, b] = case.pair(2, 3);
                assert_eq!(
                    top.at(0, 0).unwrap().motion,
                    InterMotion::Translational([direct_vector(a)(4, 0), direct_vector(b)(0, -4)])
                );
            } else if i == 4 {
                check_exported_const4(top, case);
            }
        });
    }
}

fn check_exported_const4(top: &BlockMap, case: gpm::SpatialProf) {
    assert_eq!(top.at(16, 16).unwrap().motion, InterMotion::Subblock);
    // VTM MotionBuf, Const4. The two lists have different gradients.
    let [a, b] = case.pair(3, 4);
    for row in 0..4 {
        for col in 0..4 {
            let d = 7 - row - col;
            assert_eq!(
                top.subblock_at(16 + 4 * col as u32, 16 + 4 * row as u32),
                Some([direct_vector(a)(d, 0), direct_vector(b)(0, -d)])
            );
        }
    }
}

#[test]
fn repeated_ilrp_slots_keep_their_own_motion_and_weights() {
    for (case, hash) in gpm::RepeatedIlrp::VTM {
        let aus = without_suffix_sei(&case.chain());
        let top = aus[3].pictures().nth(2).unwrap();
        let sh = &top.slices()[0];
        assert_eq!(sh.active_counts(), [15, 15]);
        let wp = sh.controls.weights.as_ref().unwrap();
        for slot in [0, 14] {
            let weighted = (slot == 14) == matches!(case, gpm::RepeatedIlrp::WeightLast);
            assert_eq!(wp.delta_luma_weight_l0[slot], Some(-1));
            assert_eq!(wp.delta_luma_weight_l1[slot], weighted.then_some(2));
            assert_eq!(
                wp.delta_chroma_offset_l1[slot],
                weighted.then_some([-50, 57])
            );
        }
        if matches!(case, gpm::RepeatedIlrp::NativeFirst) {
            let steps = preflight_three_layers(&aus);
            let refs = &steps[3][2].batch.references[0];
            assert_eq!(
                refs.collocated,
                Some(VvcReferenceSource::Picture { id: 8, poc: 2 })
            );
            assert_eq!(refs.lists[1][0].source.id(), Some(10));
            assert!(!refs.lists[1][0].scale.unwrap().constraints_active);
            for list in &refs.lists {
                assert_eq!(list[14].source.id(), Some(9));
                assert!(list[14].scale.unwrap().constraints_active);
            }
        }
        check_resampled_outputs(&aus, [gpm::RETAINED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 3 {
                assert_eq!(
                    top.at(0, 0).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(2)(16, -16),
                        direct_vector(3)(0, -4)
                    ])
                );
                let last = |x, y| {
                    Some(Translation {
                        ref_idx: 14,
                        ..direct_vector(3)(x, y).unwrap()
                    })
                };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([last(-4, 0), last(0, 4)])
                );
            } else if i == 4 {
                // The slot-14 ColPic motion matches only L1's LT status.
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([direct_vector(3)(0, 0), direct_vector(4)(0, 4)])
                );
            }
        });
    }
}

#[test]
fn mixed_ilrps_keep_distinct_picture_identity_in_history_and_deblocking() {
    for (second, hash) in gpm::MIXED_HISTORY_VTM {
        let aus = without_suffix_sei(&gpm::mixed_history_chain(second));
        let last = |poc, x, y| {
            Some(Translation {
                ref_idx: 14,
                ..direct_vector(poc)(x, y).unwrap()
            })
        };
        check_resampled_outputs(&aus, [gpm::RETAINED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 3 {
                let (left, right) = if second {
                    // The spatial vector from layer 0 is valid for
                    // layer 2. Neither history entry matches MVP 1.
                    (
                        [direct_vector(2)(4, 0), direct_vector(3)(0, -4)],
                        [last(1, -4, 0), last(3, 0, 4)],
                    )
                } else {
                    let st = direct_vector(2)(12, -16);
                    ([st, direct_vector(3)(0, 0)], [st, last(3, 0, 0)])
                };
                assert_eq!(
                    top.at(0, 0).unwrap().motion,
                    InterMotion::Translational(left)
                );
                assert_eq!(
                    top.at(16, 0).unwrap().motion,
                    InterMotion::Translational(right)
                );
            } else if i == 4 {
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(3)(16, -20),
                        direct_vector(4)(0, if second { 8 } else { 0 })
                    ])
                );
            }
        });
    }
}

#[test]
fn mixed_lists_use_the_middle_layers_native_field_with_either_base_geometry() {
    for (case, hashes) in gpm::RepeatedIlrp::DIRECT_COLPIC_VTM {
        let shifted = !matches!(case, gpm::RepeatedIlrp::DirectColPic);
        let aus = without_suffix_sei(&case.chain());
        let upper = aus[3].pictures().nth(2).unwrap();
        assert_eq!(
            upper.slices()[0].collocated_reference(upper.picture_header()),
            Some((1, 14))
        );
        check_resampled_outputs(&aus, hashes, |i, middle, top| {
            if i == 3 {
                let col = middle.block_map().unwrap();
                assert_eq!(col.at(24, 24).unwrap().motion, InterMotion::NotInter);
                assert_eq!(
                    col.at(24, 8).unwrap().motion,
                    InterMotion::Translational([direct_vector(3)(16, 0), None])
                );
                // Only L1's ILRP matches the LT marking of ColPic's L0[0].
                // Without a centre the original stream chooses zero affine.
                let expected = if shifted {
                    [None, direct_vector(3)(16, 0)]
                } else {
                    [direct_vector(2)(0, 0), direct_vector(3)(0, 0)]
                };
                assert_eq!(
                    top.at(0, 0).unwrap().motion,
                    InterMotion::Translational([direct_vector(2)(4, 0), direct_vector(3)(16, -4)])
                );
                for y in (16..32).step_by(4) {
                    for x in (16..32).step_by(4) {
                        assert_eq!(top.subblock_at(x, y), Some(expected));
                    }
                }
                let last = |x, y| {
                    Some(Translation {
                        ref_idx: 14,
                        ..direct_vector(3)(x, y).unwrap()
                    })
                };
                let dx = if shifted { 16 } else { 0 };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([last(dx - 4, 0), last(dx, 4)])
                );
            } else if i == 4 {
                let (dx0, dx1) = if shifted { (4, 16) } else { (0, 0) };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(3)(dx0, 0),
                        direct_vector(4)(dx1, 4)
                    ])
                );
            }
        });
    }
}

#[test]
fn a_direct_colpic_and_its_source_must_bind_their_own_pus() {
    check_direct_colpic_bindings(&gpm::RepeatedIlrp::DirectSbCol.chain(), [14, 0], true);
    check_direct_colpic_bindings(&gpm::RepeatedIlrp::UnscaledSbCol.chain(), [14, 0], false);
    check_direct_colpic_bindings(&gpm::MixedGpm::temporal_middle_chain(), [0, 14], false);
    check_direct_colpic_bindings(&gpm::MixedGpm::ScaledMiddleFirst.chain(), [0, 14], true);
}

fn check_direct_colpic_bindings(data: &[u8], [col_slot, base_slot]: [usize; 2], scaled: bool) {
    let aus = without_suffix_sei(data);
    let steps = preflight_three_layers(&aus);
    let upper = &steps[3][2].batch.references[0];
    let col = upper.lists[1][col_slot];
    let base = upper.lists[1][base_slot];
    assert_eq!(upper.collocated, Some(col.source));
    assert_eq!(col.source, VvcReferenceSource::Picture { id: 10, poc: 3 });
    assert_eq!(base.source, VvcReferenceSource::Picture { id: 9, poc: 3 });
    assert_eq!(upper.lists[0][14], base);
    assert!(!col.scale.unwrap().constraints_active);
    assert_eq!(base.scale.unwrap().constraints_active, scaled);
    for list in &steps[3][1].batch.references[0].lists {
        assert_eq!(list, [base].as_slice());
    }
}

#[test]
fn a_direct_colpic_and_the_upper_layer_cannot_exchange_same_poc_strps() {
    for case in [
        gpm::MixedGpm::UnscaledBaseColPic,
        gpm::MixedGpm::UnscaledLateBase,
    ] {
        check_mixed_strp_origins(case);
    }
}

fn check_mixed_strp_origins(case: gpm::MixedGpm) {
    let aus = without_suffix_sei(&case.chain());
    let mut support = LayeredDecodeSupport::default();
    // Decreasing opaque IDs. Only the DPB retains the decoding order.
    let steps: Vec<_> = aus
        .iter()
        .enumerate()
        .map(|(i, au)| preflight(&mut support, au, &[14 - 3 * i, 13 - 3 * i, 12 - 3 * i]))
        .collect();
    let upper = &steps[3][2].batch.references[0];
    let base = &steps[3][0].batch.references[0];
    assert_eq!(upper.collocated, Some(upper.lists[1][13].source));
    assert_eq!(upper.collocated.unwrap().id(), Some(steps[3][0].id));
    let first = usize::from(matches!(case, gpm::MixedGpm::UnscaledLateBase));
    assert_eq!(upper.lists[1][0].source.id(), Some(steps[3][first].id));
    assert_eq!(upper.lists[1][14].source.id(), Some(steps[3][1 - first].id));
    assert_eq!(base.lists[0], base.lists[1]);
    assert_eq!(
        base.lists[0][0].source,
        VvcReferenceSource::Picture { id: 8, poc: 2 }
    );
    assert_eq!(
        upper.lists[0][0].source,
        VvcReferenceSource::Picture { id: 6, poc: 2 }
    );
    // Marking on the middle PU removes its old picture (ID 7)
    // while preserving the real STRP in each independent history.
    assert!(steps[3][0].retained_references.contains(&(7, false)));
    for pu in &steps[3][1..] {
        assert!(!pu.retained_references.iter().any(|&(id, _)| id == 7));
        assert!(pu.retained_references.contains(&(8, false)));
        assert!(pu.retained_references.contains(&(6, false)));
    }
}

#[test]
fn a_mixed_colpic_keeps_opaque_ids_until_the_last_pu_drains_the_dpb() {
    use codec_vvc::{VvcNaluHeader, VvcNaluType};
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Id(u16);

    // End the stream at the mixed consumer, before the following AUD.
    let mut data = gpm::MixedGpm::UnscaledBaseColPic.chain();
    let stream = VvcAnnexB::decode_exact(Bytes::copy_from_slice(&data)).unwrap();
    let last = stream
        .units()
        .iter()
        .rfind(|u| u.nal.header().nal_unit_type == VvcNaluType::AudNut)
        .unwrap();
    data.truncate(last.packet.start);
    data.extend_from_slice(&[0, 0, 1]);
    data.extend_from_slice(&VvcNaluHeader::new(VvcNaluType::EobNut).to_bytes().unwrap());
    let aus = without_suffix_sei(&data);
    assert_eq!(aus.len(), 4);
    let mut support = LayeredDecodeSupport::default();
    let mut alternate = LayeredDecodeSupport::default();
    let mut decoder = LayeredDecoder::default();
    let ids = [[107, 6, 19], [16, 40, 90], [82, 3, 27], [1, 110, 9]];
    for (au, row) in aus.iter().zip(ids) {
        if row == ids[3] {
            // Within the AU, in the live references, or awaiting output
            // only. All three IDs are already owned when the EOB arrives.
            for used in [110, 27, 40] {
                let mut invalid = support.clone();
                assert!(matches!(
                    invalid.advance(au, &[Id(1), Id(110), Id(used)], |_, _| unreachable!()),
                    Err(VvcCodecError::InvalidPicture {
                        reason: "expected a distinct ID for each PU"
                    })
                ));
                assert!(
                    invalid
                        .advance(au, &row.map(Id), |_, _| unreachable!())
                        .is_err()
                );
                preflight(&mut invalid, &aus[0], &ids[0].map(Id));
            }
        }
        let batches = preflight(&mut support, au, &row.map(Id));
        // Identical live ID/marking pairs do not identify a DPB. The
        // already unmarked picture awaiting output can still differ.
        let other = preflight(
            &mut alternate,
            au,
            &row.map(|n| Id(if n == 40 { 4 } else { n })),
        );
        if row == ids[2] {
            assert_eq!(batches[2].retained_references, other[2].retained_references);
        }
        if row == ids[3] {
            assert_eq!(other[1].batch.before, [Id(4), Id(90)]);
            assert!(batches[2].retained_references.is_empty());
            assert_eq!(batches[1].batch.before, [Id(40), Id(90)]);
            assert_eq!(batches[2].batch.before, [Id(3), Id(27), Id(110)]);
        }
        decoder.decode_without_block_maps(au).unwrap();
    }
}

#[test]
fn mixed_gpm_scales_only_the_selected_partitions_and_retains_their_motion() {
    for (case, hashes) in gpm::MixedGpm::VTM {
        let (short_mvp, long_mvp) = if matches!(
            case,
            gpm::MixedGpm::UnscaledBaseColPic | gpm::MixedGpm::UnscaledLateBase
        ) {
            (-48, 0)
        } else {
            (0, 16)
        };
        let (dx, dy, x, y) = match case {
            gpm::MixedGpm::Native => (16, 0, 16, -10),
            gpm::MixedGpm::UnscaledDirectColPic
            | gpm::MixedGpm::UnscaledMiddleFirst
            | gpm::MixedGpm::ScaledMiddleFirst => (16, -4, 9, -7),
            gpm::MixedGpm::UnscaledBaseColPic | gpm::MixedGpm::UnscaledLateBase => (0, 0, -7, -10),
            _ => (12, -4, 19, -7),
        };
        let aus = without_suffix_sei(&case.chain());
        check_resampled_outputs(&aus, hashes, |i, _, top| {
            if i == 3 {
                let geo = top.at(16, 16).unwrap();
                assert!(geo.merge && !geo.skip);
                assert_eq!(geo.motion, InterMotion::Geometric);
                assert_eq!(geo.mts_idx, 0);
                assert!(top.subblock_at(16, 16).is_none());

                // B1 supplies L0[14], A1 supplies L1[14], B2 supplies L0[0].
                let last = |x, y| {
                    Some(Translation {
                        ref_idx: 14,
                        ..direct_vector(3)(x, y).unwrap()
                    })
                };
                for (x, y, motion) in [
                    (16, 0, [last(long_mvp - 4, -4), last(long_mvp, 0)]),
                    (
                        0,
                        16,
                        [direct_vector(2)(short_mvp + 8, 0), last(long_mvp, -4)],
                    ),
                    (
                        0,
                        0,
                        [
                            direct_vector(2)(short_mvp + 4, 0),
                            direct_vector(3)(long_mvp, -4),
                        ],
                    ),
                    (32, 32, [last(dx - 4, dy), last(dx, dy + 4)]),
                ] {
                    assert_eq!(
                        top.at(x, y).unwrap().motion,
                        InterMotion::Translational(motion)
                    );
                }
            } else if i == 4 {
                // The collocated lookup at (24,24) reads partition A.
                assert_eq!(
                    top.subblock_at(16, 16),
                    Some([None, direct_vector(4)(x, y)])
                );
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(3)(short_mvp + 4, 0),
                        direct_vector(4)(dx, 0)
                    ])
                );
            }
        });
    }
}

#[test]
fn a_native_middle_colpic_supplies_the_last_geometric_partition_and_its_successor() {
    let aus = without_suffix_sei(&gpm::MixedGpm::temporal_middle_chain());
    check_resampled_outputs(&aus, gpm::MixedGpm::TEMPORAL_MIDDLE_VTM, |i, _, top| {
        if i == 3 {
            assert_eq!(top.at(32, 32).unwrap().motion, InterMotion::Geometric);
            assert_eq!(
                top.at(0, 0).unwrap().motion,
                InterMotion::Translational([direct_vector(2)(4, 0), direct_vector(3)(16, -4)])
            );
        } else if i == 4 {
            // POC 4 reads the long-term partition at (32,32) and (48,48).
            assert_eq!(
                top.subblock_at(16, 16),
                Some([None, direct_vector(4)(-12, 0)])
            );
            assert_eq!(
                top.at(32, 32).unwrap().motion,
                InterMotion::Translational([direct_vector(3)(0, 0), direct_vector(4)(12, 0)])
            );
        }
    });
}

#[test]
fn mixed_gpm_uses_the_same_layer_colpic_and_exports_the_selected_partition() {
    for (case, hashes) in gpm::MixedGpm::LOCAL_COLPIC_VTM {
        let temporal = !matches!(case, gpm::MixedGpm::LocalColPic);
        let single = matches!(case, gpm::MixedGpm::UnscaledTemporal);
        let aus = without_suffix_sei(&case.chain());
        let pu = aus[3].pictures().nth(2).unwrap();
        assert_eq!(
            pu.slices()[0].collocated_reference(pu.picture_header()),
            Some((0, 0))
        );
        check_resampled_outputs(&aus, hashes, |i, _, top| {
            let dx = if temporal { 0 } else { -4 };
            let dy = if single { -4 } else { dx };
            if i == 2 {
                // Only the short-term request can use this collocated motion.
                assert_eq!(
                    top.subblock_at(32, 32),
                    Some([direct_vector(1)(24, -28), direct_vector(1)(-24, 28)])
                );
            } else if i == 3 {
                let geo = top.at(16, 16).unwrap();
                assert!(geo.merge && !geo.skip);
                assert_eq!(geo.motion, InterMotion::Geometric);
                assert!(top.subblock_at(16, 16).is_none());
                let last = |x, y| {
                    Some(Translation {
                        ref_idx: 14,
                        ..direct_vector(3)(x, y).unwrap()
                    })
                };
                for (x, y, expected) in [
                    (16, 0, [last(-4, -4), last(0, 0)]),
                    (0, 16, [direct_vector(2)(20, -16), last(0, -4)]),
                    (32, 32, [last(dx - 4, dy), last(dx, dy + 4)]),
                ] {
                    assert_eq!(
                        top.at(x, y).unwrap().motion,
                        InterMotion::Translational(expected)
                    );
                }
            } else if i == 4 {
                // The lookup at (24,24) changes from ILRP L0[14] to STRP L0[0].
                let (x, y) = if single {
                    (-7, -7)
                } else if temporal {
                    (-7, -10)
                } else {
                    (3, -7)
                };
                assert_eq!(
                    top.subblock_at(16, 16),
                    Some([None, direct_vector(4)(x, y)])
                );
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(3)(16, -16),
                        direct_vector(4)(dx, 0)
                    ])
                );
            }
        });
    }
}

#[test]
fn an_independent_colpic_can_have_more_strps_than_its_consumer() {
    for (case, _, _) in gpm::SpatialProf::NATIVE_MIXED_VTM {
        for (data, digest, dx) in case.split_independent_strps() {
            let aus = without_suffix_sei(&data);
            let steps = preflight_three_layers(&aus);
            let refs = &steps[2][0].batch.references[0];
            assert_eq!(refs.lists[0][0].source.id(), Some(3));
            assert_eq!(refs.lists[1][0].source.id(), Some(0));
            assert_eq!(
                steps[2][2].batch.references[0].collocated.unwrap().id(),
                Some(6)
            );
            let mut hash = Sha256::new();
            let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
            for (i, au) in aus.iter().enumerate() {
                let pics = decoder.decode(au).unwrap();
                let top = pics[2].as_ref().unwrap();
                if i == 2 {
                    assert_eq!(
                        top.block_map().unwrap().subblock_at(0, 0),
                        Some(case.pair(direct_vector(1)(dx, -16), None))
                    );
                }
                hash_samples(&mut hash, top);
            }
            assert_eq!(format!("{:x}", hash.finalize()), digest);
        }
    }
}

#[test]
fn a_future_strp_in_the_lower_colpic_reverses_the_upper_temporal_merge() {
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut support = LayeredDecodeSupport::default();
    for (i, au) in projected(gpm::FUTURE_STRPS).iter().enumerate() {
        let steps = preflight(&mut support, au, &[2 * i, 2 * i + 1]);
        let pics = decoder.decode(au).unwrap();
        if i == 2 {
            let base = &steps[0].batch.references[0];
            let top = &steps[1].batch.references[0];
            assert_eq!(steps[0].batch.poc, 1);
            assert_eq!(base.lists[0][0].source.id(), Some(0));
            assert_eq!(base.lists[0][1].source.id(), Some(2));
            assert_eq!(base.lists[1][0].source.id(), Some(2));
            assert_eq!(top.collocated.unwrap().id(), Some(4));
            let map = pics[1].as_ref().unwrap().block_map().unwrap();
            // At (32,16) the collocated L0[1] points to POC 2.
            // The upper L0[0] points to POC 0, reversing (32,-48).
            assert_eq!(
                map.at(0, 12).unwrap().motion,
                InterMotion::Translational([direct_vector(0)(-32, 48), None])
            );
            assert_eq!(
                map.subblock_at(0, 16),
                Some([direct_vector(0)(16, 0), None])
            );
            assert_eq!(
                map.subblock_at(8, 16),
                Some([direct_vector(0)(-32, 48), None])
            );
        }
        verified(pics);
    }
}

#[test]
fn a_bidirectional_colpic_supplies_both_symmetric_mvps_and_the_next_picture() {
    let cases = [
        (false, gpm::BIDIRECTIONAL_STRPS),
        (true, gpm::RESAMPLED_STRPS),
    ];
    for (scaled, pairs) in cases {
        for (n, (data, [dx, dy], _)) in pairs.into_iter().enumerate() {
            check_bidirectional_strps(n, data, [dx, dy], scaled);
        }
    }
}

fn check_bidirectional_strps(n: usize, data: &[u8], [dx, dy]: [i32; 2], scaled: bool) {
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut support = LayeredDecodeSupport::default();
    for (i, au) in projected(data).iter().enumerate() {
        let steps = preflight(&mut support, au, &[2 * i, 2 * i + 1]);
        let pics = decoder.decode(au).unwrap();
        let refs = &steps[1].batch.references[0];
        let map = pics[1].as_ref().unwrap().block_map().unwrap();
        assert_eq!(steps[1].batch.poc, [0, 2, 1, 3][i]);
        if i == 2 {
            let upper = au.pictures().nth(1).unwrap();
            assert_eq!(
                upper.slices()[0].collocated_reference(upper.picture_header()),
                Some((1 - n, 0))
            );
            assert_eq!(refs.collocated.unwrap().id(), Some(4));
            assert_eq!(refs.lists[0][n].source.id(), Some(1));
            assert_eq!(refs.lists[1][1 - n].source.id(), Some(3));
            let base = &steps[0].batch.references[0];
            let source = &base.lists[n][0];
            assert_eq!(source.source.id(), Some(2 * n));
            assert_eq!(source.scale.unwrap().constraints_active, scaled);
            if scaled {
                let producer = au.pictures().next().unwrap();
                assert_eq!(
                    producer.slices()[0].collocated_reference(producer.picture_header()),
                    Some((1, n))
                );
                assert_eq!(base.collocated.unwrap().id(), Some(2 * (1 - n)));
                assert!(!base.lists[1][n].scale.unwrap().constraints_active);
                let scale = source.scale.unwrap();
                assert_eq!((scale.x, scale.y), (13312, 13312));
            }
            // With a resized future STRP, N=1 reads (-68,32)
            // from the producer at (32,32). Temporal reversal and
            // symmetric differences give (64,-32) on the consumer.
            let mv = |slot: usize, poc, x, y| {
                Some(Translation {
                    ref_idx: slot as u8,
                    ..direct_vector(poc)(x, y).unwrap()
                })
            };
            assert_eq!(
                map.at(0, 0).unwrap().motion,
                InterMotion::Translational([mv(n, 0, dx, dy), mv(1 - n, 2, -dx, -dy)])
            );
        } else if i == 3 {
            assert_eq!(refs.collocated.unwrap().id(), Some(5));
            assert_eq!(
                map.at(0, 0).unwrap().motion,
                InterMotion::Translational([direct_vector(1)(2 * dx, 2 * dy), None])
            );
        }
        verified(pics);
    }
}

fn reject_scaled_colpic<const N: usize>(
    data: &[u8],
    ids: &[[usize; N]; 4],
) -> (LayeredDecoder, LayeredDecodeSupport<usize>) {
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut support = LayeredDecodeSupport::default();
    let bad = without_suffix_sei(data);
    for (i, au) in bad[..2].iter().enumerate() {
        preflight(&mut support, au, &ids[i]);
        decoder.decode_without_block_maps(au).unwrap();
    }
    assert!(matches!(
        support.advance(&bad[2], &ids[2], |_, _| unreachable!()),
        Err(VvcCodecError::InvalidPicture {
            reason: "incompatible collocated reference geometry"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&bad[2]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "incompatible collocated reference geometry"
        })
    ));
    assert!(matches!(
        support.advance(&bad[3], &ids[3], |_, _| unreachable!()),
        Err(VvcCodecError::InvalidPicture {
            reason: "missing initial CVSS AU"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&bad[3]), None),
        DecodeError::MissingReference
    ));
    (decoder, support)
}

#[test]
fn the_producer_cannot_use_a_resized_strp_as_its_own_colpic() {
    let ids = [[91, 5], [26, 71], [7, 13], [32, 8]];
    let (mut decoder, mut support) = reject_scaled_colpic(&gpm::wrong_producer_colpic(), &ids);
    for (i, au) in projected(gpm::RESAMPLED_STRPS[1].0).iter().enumerate() {
        preflight(&mut support, au, &ids[i]);
        verified(decoder.decode(au).unwrap());
    }
}

#[test]
fn a_bidirectional_colpic_keeps_the_other_scaled_layer_and_its_original_slots() {
    let ids = [[91, 42, 5], [26, 23, 71], [7, 111, 13], [32, 6, 8]];
    let (mut decoder, mut support) =
        reject_scaled_colpic(&gpm::scaled_colpic_instead_of_native(), &ids);

    for (n, slot, ratio, (data, [dx, dy], _)) in gpm::MULTI_LAYER_COLPICS {
        let col = usize::from(slot);
        for (i, au) in projected(data).iter().enumerate() {
            let steps = preflight(&mut support, au, &ids[i]);
            let pics = decoder.decode(au).unwrap();
            let refs = &steps[2].batch.references[0];
            let map = pics[2].as_ref().unwrap().block_map().unwrap();
            if i == 2 {
                let upper = au.pictures().nth(2).unwrap();
                let list = 1 - n;
                assert_eq!(
                    upper.slices()[0].collocated_reference(upper.picture_header()),
                    Some((list, col))
                );
                let rpl = &refs.lists[list];
                assert_eq!(refs.collocated.unwrap().id(), Some(ids[i][n]));
                assert!(!rpl[col].scale.unwrap().constraints_active);
                for r in &rpl[..col] {
                    assert!(r.active);
                    assert_eq!(r.source.id(), Some(ids[i][1 - n]));
                    let scale = r.scale.unwrap();
                    assert_eq!((scale.x, scale.y), (12288, 12288));
                }
                // ColPic's own STRP can be scaled. Its own temporal
                // slot must still be native, on the same layer.
                let base = &steps[n].batch.references[0];
                let source = &base.lists[n][0];
                assert_eq!(source.source.id(), Some(ids[n][n]));
                let scale = source.scale.unwrap();
                assert_eq!((scale.x, scale.y), (ratio, ratio));
                assert_eq!(scale.constraints_active, ratio != 16384);
                if scale.constraints_active {
                    assert_eq!(base.collocated.unwrap().id(), Some(ids[1 - n][n]));
                    assert!(!base.lists[1][n].scale.unwrap().constraints_active);
                }
                // Skip the companion slots and ColPic when deriving
                // the symmetric pair. Both ILRPs are LT at POC 1.
                let mut slots = [0, 0];
                slots[list] = slot + 1;
                let mv = |slot, poc, x, y| {
                    Some(Translation {
                        ref_idx: slot,
                        ..direct_vector(poc)(x, y).unwrap()
                    })
                };
                assert_eq!(
                    map.at(0, 0).unwrap().motion,
                    InterMotion::Translational([
                        mv(slots[0], 0, dx, dy),
                        mv(slots[1], 2, -dx, -dy)
                    ])
                );
                if col == 1 {
                    assert_eq!(
                        map.at(32, 0).unwrap().motion,
                        InterMotion::Translational([mv(0, 0, 0, 0), mv(0, 1, 0, 0)])
                    );
                } else if n == 0 {
                    // Two different direct layers, both at slot 1.
                    assert_eq!(
                        map.at(32, 48).unwrap().motion,
                        InterMotion::Translational([mv(1, 1, 0, 0), mv(1, 1, 0, 0)])
                    );
                } else {
                    assert_eq!(
                        map.at(32, 0).unwrap().motion,
                        InterMotion::Translational([direct_vector(1)(0, -12), None])
                    );
                }
            } else if i == 3 {
                assert_eq!(refs.collocated.unwrap().id(), Some(ids[2][2]));
                assert_eq!(
                    map.at(0, 0).unwrap().motion,
                    InterMotion::Translational([direct_vector(1)(2 * dx, 2 * dy), None])
                );
            }
            verified(pics);
        }
    }
}

#[test]
fn a_resampled_strp_does_not_allow_the_other_layer_to_replace_colpic() {
    let ids = [[91, 42, 5], [26, 23, 71], [7, 111, 13], [32, 6, 8]];
    let (mut decoder, mut support) =
        reject_scaled_colpic(&gpm::wrong_colpic_with_scaled_strps(), &ids);
    for (i, au) in projected(gpm::MULTI_LAYER_STRPS[1].0).iter().enumerate() {
        preflight(&mut support, au, &ids[i]);
        verified(decoder.decode(au).unwrap());
    }
}

#[test]
fn native_colpic_recovers_after_an_unusable_future_strp() {
    let bad = without_suffix_sei(&gpm::unavailable_future_strp());
    let future = bad[1].pictures().nth(1).unwrap();
    assert_eq!(future.poc(), 2);
    assert!(future.picture_header().prefix.ph_non_ref_pic_flag);
    let mut support = LayeredDecodeSupport::default();
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    for (i, au) in bad[..2].iter().enumerate() {
        preflight(&mut support, au, &[i * 2, i * 2 + 1]);
        decoder.decode_without_block_maps(au).unwrap();
    }
    assert!(matches!(
        support.advance(&bad[2], &[4, 5], |_, _| unreachable!()),
        Err(VvcCodecError::InvalidPicture {
            reason: "invalid reference picture"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&bad[2]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "invalid reference picture"
        })
    ));
    assert!(matches!(
        support.advance(&bad[3], &[6, 7], |_, _| unreachable!()),
        Err(VvcCodecError::InvalidPicture {
            reason: "missing initial CVSS AU"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&bad[3]), None),
        DecodeError::MissingReference
    ));

    // POC 0 has two different retained IDs. The lower ColPic uses
    // its own L1[2] while the consumer can still select its L1[3].
    let ids = [[91, 5], [26, 71], [7, 13], [32, 8]];
    for hashed in [false, true] {
        let aus = if hashed {
            projected(gpm::NATIVE_STRPS)
        } else {
            without_suffix_sei(gpm::NATIVE_STRPS)
        };
        let mut hashes = [Sha256::new(), Sha256::new()];
        for (i, au) in aus.iter().enumerate() {
            let steps = preflight(&mut support, au, &ids[i]);
            let pics = decoder.decode(au).unwrap();
            for (hash, pic) in hashes.iter_mut().zip(&pics) {
                hash_samples(hash, pic.as_ref().unwrap());
            }
            let top = pics[1].as_ref().unwrap().block_map().unwrap();
            let motion = |x, y| top.at(x, y).unwrap().motion;
            let first = |slot, x, y| {
                Some(Translation {
                    ref_idx: slot,
                    ..direct_vector(0)(x, y).unwrap()
                })
            };
            if i == 2 {
                // POC 2 to 0 versus 2 to 1 doubles this L0 AMVP.
                assert_eq!(
                    motion(12, 8),
                    InterMotion::Translational([first(2, -64, 96), None])
                );
            } else if i == 3 {
                let base = &steps[0].batch.references[0];
                let consumer = &steps[1].batch.references[0];
                assert_eq!(base.lists[1][2].source.id(), Some(91));
                assert_eq!(consumer.collocated.unwrap().id(), Some(32));
                assert_eq!(consumer.lists[1][3].source.id(), Some(5));
                // Same lower L1[2] vector (-96,144). L1[0] scales
                // it by 1/3. L1[3] retains it alongside an LT ILRP.
                assert_eq!(
                    motion(12, 8),
                    InterMotion::Translational([None, direct_vector(2)(-32, 48)])
                );
                assert_eq!(
                    motion(16, 4),
                    InterMotion::Translational([direct_vector(3)(0, 0), first(3, -96, 144)])
                );
            }
            if hashed {
                verified(pics);
            }
        }
        assert_eq!(
            hashes.map(|h| format!("{:x}", h.finalize())),
            [
                "45779263cd708d05a67fa49b92b2760afa81791e817bc1048c6a2089743cab50",
                "ef79e1f9b0b333fed5ccb59ac09191ae32b9d746e3d032289ad2396a1d373ac2",
            ]
        );
    }
}

#[test]
fn an_independent_colpic_exports_its_reconstructed_temporal_motion() {
    for (case, _, _) in gpm::SpatialProf::NATIVE_MIXED_VTM {
        let (data, upper) = case.independent_tmvp();
        let aus = without_suffix_sei(&data);
        let steps = preflight_three_layers(&aus);
        let [local, direct] = case.pair(0, 1);
        for (i, list) in [(1, direct), (2, local)] {
            let base = aus[i].pictures().next().unwrap();
            assert!(base.is_independent_layer());
            assert_eq!(
                base.slices()[0].collocated_reference(base.picture_header()),
                Some((list, 0))
            );
            let producer = &steps[i][0].batch.references[0];
            let consumer = &steps[i][2].batch.references[0];
            assert_eq!(producer.collocated.unwrap().id(), Some(3 * i - 3));
            assert_eq!(consumer.collocated.unwrap().id(), Some(3 * i));
            assert_eq!(consumer.lists[local][0].source.id(), Some(3 * i - 1));
        }
        let middle = "a6b4bbacdaec8d453d9efa0b80fc9afe459d1d4c9a322111bd98c524ce2a5f84";
        let check = |pictures: &[VvcLayeredAccessUnit]| {
            check_resampled_outputs(pictures, [middle, upper], |i, _, top| {
                if i == 2 {
                    // In 1/16 units the base combines (-48, 0) from its
                    // POC 1 at (16, 16) with the coded MVD (48, -16).
                    // Only the STRP matches that field's short-term marking.
                    assert_eq!(
                        top.subblock_at(0, 0),
                        Some(case.pair(direct_vector(1)(0, -16), None))
                    );
                    assert_eq!(
                        top.subblock_at(16, 16),
                        Some(case.pair(direct_vector(1)(-48, -16), None))
                    );
                } else if i == 3 {
                    assert_eq!(
                        top.at(0, 0).unwrap().motion,
                        InterMotion::Translational(
                            case.pair(direct_vector(2)(-48, -16), direct_vector(3)(0, 0))
                        )
                    );
                }
            });
        };
        check(&aus);
        for weighted in [false, true] {
            let repeated = without_suffix_sei(&case.last_independent_colpic(weighted));
            let base = repeated[2].pictures().next().unwrap();
            assert!(base.config().sequence().sps_weighted_pred_flag);
            assert_eq!(base.config().picture().pps_weighted_pred_flag, weighted);
            assert_eq!(
                base.slices()[0].collocated_reference(base.picture_header()),
                Some((1, 14))
            );
            let steps = preflight_three_layers(&repeated);
            let refs = &steps[2][0].batch.references[0];
            assert_eq!(refs.lists[1].len(), 15);
            assert!(
                refs.lists[1]
                    .iter()
                    .all(|r| r.active && r.source.id() == Some(3))
            );
            assert_eq!(refs.collocated, Some(refs.lists[1][14].source));
            check(&repeated);
        }
    }
}

#[test]
fn a_sole_independent_colpic_supplies_only_the_matching_short_term_list() {
    for (case, plain, temporal) in gpm::SpatialProf::NATIVE_MIXED_VTM {
        let (bi, bi_hash) = case.independent_smvd();
        let middle = NATIVE_FOUR_PICTURE_MIDDLE;
        let bi_middle = "2afa3031efc6dcab792a079b3cf9f08a13cf44fac0faa907eed89ea50ccce490";
        for (data, enabled, smvd, expected) in [
            (
                case.native_mixed_chain(false),
                false,
                false,
                [middle, plain],
            ),
            (
                case.native_mixed_chain(true),
                true,
                false,
                [middle, temporal],
            ),
            (bi, true, true, [bi_middle, bi_hash]),
        ] {
            let aus = without_suffix_sei(&data);
            let producer = aus[1].pictures().next().unwrap();
            assert!(producer.is_independent_layer());
            assert_eq!(producer.config().sequence().sps_smvd_enabled_flag, smvd);
            assert_eq!(producer.picture_header().ph_mvd_l1_zero_flag, Some(!smvd));
            let steps = preflight_three_layers(&aus);
            let refs = &steps[1][2].batch.references[0];
            let [a, b] = case.pair(0, 1);
            assert_eq!(refs.lists[a][0].source.id(), Some(2));
            assert_eq!(refs.lists[b][0].source.id(), Some(3));
            assert_eq!(refs.collocated, enabled.then_some(refs.lists[b][0].source));
            // The independent base and the upper layer each have their
            // own native STRP at POC 0. Only the latter is PU 2.
            for list in &steps[1][0].batch.references[0].lists {
                assert_eq!(
                    list[0].source,
                    VvcReferenceSource::Picture { id: 0, poc: 0 }
                );
                assert!(!list[0].scale.unwrap().constraints_active);
            }
            // The (32, 32) affine AMVP lookup supplies (48, 0).
            // The same vector is unavailable for the long-term request.
            let [dx0, dx1] = case.pair(if enabled { 48 } else { 0 }, 0);
            check_resampled_outputs(&aus, expected, |i, _, top| {
                if i == 1 {
                    assert_eq!(
                        top.subblock_at(0, 0),
                        Some([direct_vector(a)(dx0 - 2, -2), direct_vector(b)(dx1 + 2, 2)])
                    );
                } else if i == 2 {
                    let vectors = [direct_vector(1)(dx0 - 2, -2), direct_vector(1)(dx1 + 2, 2)];
                    assert_eq!(top.subblock_at(0, 0), Some(case.pair(vectors[a], None)));
                }
            });
        }
    }
}

#[test]
fn a_nonleading_scaled_ilrp_without_tmvp_keeps_its_motion_and_layer() {
    for (data, geometric, hash) in gpm::MixedGpm::nonleading_base_without_tmvp() {
        let aus = without_suffix_sei(&data);
        let steps = preflight_three_layers(&aus);
        let refs = &steps[3][2].batch.references[0];
        assert_eq!(refs.collocated, None);
        for (list, first) in refs.lists.iter().zip([8, 10]) {
            assert_eq!(list.len(), 15);
            assert_eq!(list[0].source.id(), Some(first));
            assert!(!list[0].scale.unwrap().constraints_active);
            assert!(list[1..].iter().all(|r| r.active
                && r.source.id() == Some(9)
                && r.scale.unwrap().constraints_active));
        }
        check_resampled_outputs(&aus, [gpm::RETAINED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 3 {
                assert_eq!(
                    top.at(16, 16).unwrap().motion,
                    if geometric {
                        InterMotion::Geometric
                    } else {
                        InterMotion::Subblock
                    }
                );
                let last = |x, y| {
                    Some(Translation {
                        ref_idx: 14,
                        ..direct_vector(3)(x, y).unwrap()
                    })
                };
                assert_eq!(
                    top.at(16, 0).unwrap().motion,
                    InterMotion::Translational([last(-4, -4), last(0, 0)])
                );
            } else if i == 4 {
                let (dx, dy) = if geometric { (-7, -7) } else { (0, -3) };
                assert_eq!(
                    top.subblock_at(16, 16),
                    Some([None, direct_vector(4)(dx, dy)])
                );
            }
        });
    }
}

#[test]
fn dependent_amvp_refines_both_native_lists_with_either_base_window() {
    for (case, scaled, hashes, changed) in gpm::SpatialProf::DEPENDENT_AMVP_VTM {
        let build = |disabled| case.dependent_amvp_chain(scaled, disabled);
        let aus = without_suffix_sei(&build(false));
        let steps = preflight_three_layers(&aus);
        let [local, direct] = case.pair(0, 1);
        let refs = &steps[1][2].batch.references[0];
        assert_eq!(refs.lists[local][0].source.id(), Some(2));
        assert_eq!(refs.lists[direct][0].source.id(), Some(4));
        assert_eq!(refs.collocated, Some(refs.lists[direct][0].source));
        for list in &refs.lists {
            assert!(!list[0].scale.unwrap().constraints_active);
        }
        for list in &steps[1][1].batch.references[0].lists {
            assert_eq!(list[0].source.id(), Some(3));
            assert_eq!(list[0].scale.unwrap().constraints_active, scaled);
        }
        let pics = check_prof_pair(build, 1, hashes, changed, true, Some(true));
        // The (32,32) LT motion (+16,0) is available only to the
        // direct list. L0 selects the temporal predictor in that order.
        let [p0, p1] = case.pair(0, 1);
        let dx = if direct == 0 { 16 } else { 0 };
        let amvp = pics[1].block_map().unwrap();
        for y in (0..32).step_by(4) {
            for x in (0..32).step_by(4) {
                assert_eq!(
                    amvp.subblock_at(x as u32, y as u32),
                    Some([
                        direct_vector(p0)(dx + y - 2, -x - 2),
                        direct_vector(p1)(2 - y, x + 2),
                    ])
                );
            }
        }
        let first = case.pair(direct_vector(1)(-2, -2), direct_vector(1)(2, 2))[0];
        assert_eq!(
            pics[2].block_map().unwrap().subblock_at(0, 0),
            Some(case.pair(first, None))
        );
    }
}

#[test]
fn inactive_opposite_strps_cannot_supply_a_symmetric_pair() {
    for (future, hash, _) in gpm::SAME_SIDE_SMVD_VTM {
        let aus = without_suffix_sei(&gpm::same_side_smvd(future));
        let steps = preflight_three_layers(&aus);
        let refs = &steps[2][2].batch.references[0];
        let [past, later] = [
            VvcReferenceSource::Picture { id: 2, poc: 0 },
            VvcReferenceSource::Picture { id: 5, poc: 2 },
        ];
        let (used, inactive) = if future { (later, past) } else { (past, later) };
        assert_eq!(
            refs.lists[0][0].source,
            VvcReferenceSource::Picture { id: 6, poc: 1 }
        );
        assert_eq!(refs.lists[0][1].source, used);
        assert_eq!(refs.lists[1][0].source, used);
        assert_eq!(refs.collocated, Some(used));
        assert!(!refs.lists[0][2].active);
        assert_eq!(refs.lists[0][2].source, inactive);
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let InterMotion::Translational(pair) = top.at(32, 32).unwrap().motion else {
                    panic!("expected weighted bi-prediction")
                };
                assert_eq!(pair.map(|m| m.unwrap().ref_idx), [1, 0]);
                let mv = if future {
                    direct_vector(2)(-12, 12)
                } else {
                    direct_vector(0)(0, 0)
                };
                assert_eq!(pair[1], mv);
            }
        });
    }
}

#[test]
fn mixed_affine_reads_the_native_colpic_after_symmetric_prediction() {
    for (future_l0, symmetric, hash, _) in gpm::SYMMETRIC_COLPIC_VTM {
        let aus = without_suffix_sei(&gpm::symmetric_colpic(future_l0, symmetric));
        let steps = preflight_three_layers(&aus);
        let producer = aus[2].pictures().nth(2).unwrap();
        assert!(producer.config().sequence().sps_smvd_enabled_flag);
        assert_eq!(producer.picture_header().ph_mvd_l1_zero_flag, Some(false));
        let refs = &steps[2][2].batch.references[0];
        let [past, future] = [
            VvcReferenceSource::Picture { id: 2, poc: 0 },
            VvcReferenceSource::Picture { id: 5, poc: 2 },
        ];
        let (l0, l1) = if future_l0 {
            (future, past)
        } else {
            (past, future)
        };
        assert_eq!(refs.lists[0][0], refs.lists[0][1]);
        assert_eq!(refs.lists[0][0].source, l0);
        assert_eq!(refs.lists[1][0].source, l1);
        assert_eq!(refs.collocated, Some(l1));
        assert_eq!(
            steps[3][2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 8, poc: 1 })
        );
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let (p, q, d) = if future_l0 { (2, 0, 0) } else { (0, 2, 12) };
                let first = Translation {
                    ref_idx: u8::from(!symmetric),
                    ..direct_vector(p)(d, -d).unwrap()
                };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([Some(first), direct_vector(q)(-d, d)])
                );
            } else if i == 3 {
                // SbCol occupies slot 0. Const4 at slot 4 uses the
                // temporal corner at (32,32) and predicts from L1.
                assert_eq!(top.at(16, 16).unwrap().motion, InterMotion::Subblock);
                for (xy, dx, dy) in [(16, -4, 11), (28, 20, -19)] {
                    let (x, y) = if future_l0 { (0, 0) } else { (dx, dy) };
                    assert_eq!(
                        top.subblock_at(xy, xy),
                        Some([None, direct_vector(1)(x, y)])
                    );
                }
            }
        });
    }
}

#[test]
fn mixed_smvd_preserves_the_selected_strps_and_the_following_affine_field() {
    for (case, [hash, _]) in gpm::MixedSmvd::VTM {
        let aus = without_suffix_sei(&case.chain());
        let steps = preflight_three_layers(&aus);
        let pu = aus[2].pictures().nth(2).unwrap();
        assert!(pu.config().sequence().sps_smvd_enabled_flag);
        assert_eq!(pu.picture_header().ph_mvd_l1_zero_flag, Some(false));
        let refs = &steps[2][2].batch.references[0];
        assert!(refs.lists.iter().flatten().all(|r| r.active));
        let ([l0, l1], d) = case.corner();
        let [past, future] = [
            VvcReferenceSource::Picture { id: 2, poc: 0 },
            VvcReferenceSource::Picture { id: 5, poc: 2 },
        ];
        let (a, b, p, q) = if matches!(case, gpm::MixedSmvd::Reverse) {
            (future, past, 2, 0)
        } else {
            (past, future, 0, 2)
        };
        assert_eq!(
            refs.lists[0][0].source,
            VvcReferenceSource::Picture { id: 6, poc: 1 }
        );
        assert_eq!(refs.lists[0][usize::from(l0)].source, a);
        assert_eq!(refs.lists[1][usize::from(l1)].source, b);
        assert_eq!(refs.collocated, Some(refs.lists[1][0].source));
        assert_eq!(
            steps[3][2].batch.references[0].collocated,
            Some(VvcReferenceSource::Picture { id: 8, poc: 1 })
        );
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let vector = |poc, ref_idx, x| {
                    Some(Translation {
                        ref_idx,
                        ..direct_vector(poc)(x, -x).unwrap()
                    })
                };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([vector(p, l0, d), vector(q, l1, -d)])
                );
            } else if i == 3 {
                for (xy, dx, dy) in case.const4() {
                    assert_eq!(
                        top.subblock_at(xy, xy),
                        Some([None, direct_vector(1)(dx, dy)])
                    );
                }
            }
        });
    }
}

#[test]
fn mixed_smvd_without_a_native_ilrp_still_rejects_a_shift_and_recovers() {
    let bad = without_suffix_sei(&gpm::shifted_smvd());
    let pu = bad[2].pictures().nth(2).unwrap();
    assert!(pu.config().sequence().sps_smvd_enabled_flag);
    assert_eq!(pu.picture_header().ph_mvd_l1_zero_flag, Some(false));
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut support = LayeredDecodeSupport::default();
    for (i, au) in bad[..2].iter().enumerate() {
        preflight(&mut support, au, &[3 * i, 3 * i + 1, 3 * i + 2]);
        decoder.decode_without_block_maps(au).unwrap();
    }
    let status = support
        .advance(&bad[2], &[6, 7, 8], |_, _| unreachable!())
        .unwrap();
    let batch = &status.batches[2].batch;
    assert_eq!(batch.poc, 1);
    let lists = &batch.references[0].lists;
    assert!(lists[0][1].active && lists[1][0].active);
    assert_eq!(
        lists[0][1].source,
        VvcReferenceSource::Picture { id: 2, poc: 0 }
    );
    assert_eq!(
        lists[1][0].source,
        VvcReferenceSource::Picture { id: 5, poc: 2 }
    );
    for error in [
        failure(status.support, Some(2)),
        failure(decoder.decode(&bad[2]), Some(2)),
    ] {
        assert!(matches!(
            error,
            DecodeError::Unsupported("mixed or subpicture RPR")
        ));
    }
    let next = support
        .advance(&bad[3], &[9, 10, 11], |_, _| unreachable!())
        .unwrap();
    for error in [
        failure(next.support, None),
        failure(decoder.decode(&bad[3]), None),
    ] {
        assert!(matches!(error, DecodeError::MissingReference));
    }
    for (i, au) in without_suffix_sei(&gpm::bi_colpic(true)).iter().enumerate() {
        preflight(&mut support, au, &[3 * i, 3 * i + 1, 3 * i + 2]);
        decoder.decode(au).unwrap();
    }
}

#[test]
fn repeated_mixed_slots_resolve_to_their_original_layer_and_picture() {
    let strps = preflight_three_layers(&without_suffix_sei(&gpm::mixed_slot_chain(true)));
    let ilrps = preflight_three_layers(&without_suffix_sei(&gpm::RepeatedIlrp::OtherLayer.chain()));
    // L1[14] repeats the earlier upper STRP in one stream. In the
    // other, the unused L1[1] and used L1[14] are distinct direct PUs.
    let strp = &strps[3][2].batch.references[0].lists[1][14];
    assert_eq!(strp.target, VvcReferenceTarget::ShortTerm(1));
    assert_eq!(strp.source, VvcReferenceSource::Picture { id: 5, poc: 1 });
    let list = &ilrps[3][2].batch.references[0].lists[1];
    for (slot, id) in [(1, 9), (14, 10)] {
        assert!(list[slot].active);
        assert_eq!(
            list[slot].source,
            VvcReferenceSource::Picture { id, poc: 3 }
        );
    }
}

#[test]
fn dropping_an_inactive_strp_fails_at_its_first_active_use_and_resets() {
    let good = gpm::inactive_tmvp_chain(true);
    let mut lost = gpm::inactive_tmvp_chain(false);
    lost.extend_from_slice(&good[lost.len()..]);
    check_missing_final_strp(&lost, &good);
}

fn check_missing_final_strp(lost: &[u8], good: &[u8]) {
    let aus = without_suffix_sei(lost);
    let (bad, prefix) = aus.split_last().unwrap();
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    for au in prefix {
        decoder.decode_without_block_maps(au).unwrap();
    }
    assert!(matches!(
        failure(decoder.decode(bad), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "missing active reference picture"
        })
    ));
    let fresh = without_suffix_sei(good);
    assert!(matches!(
        failure(decoder.decode(fresh.last().unwrap()), None),
        DecodeError::MissingReference
    ));
    for au in &fresh {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn a_native_colpic_scales_motion_from_a_later_output_picture() {
    for (future_l1, [dx, dy], hash, _) in gpm::REORDERED_TMVP_VTM {
        let aus = without_suffix_sei(&gpm::reordered_tmvp_chain(future_l1));
        let list = usize::from(future_l1);
        let mut order = VvcLayeredOutputOrder::default();
        for (i, au) in aus.iter().enumerate() {
            let step = order
                .observe_au(au, &[3 * i, 3 * i + 1, 3 * i + 2])
                .unwrap();
            assert!(step.iter().all(|p| p.batch.poc == [0, 2, 1, 3][i]));
            let refs = &step[2].batch.references[0];
            if i == 2 {
                assert_eq!(
                    refs.collocated,
                    Some(VvcReferenceSource::Picture { id: 5, poc: 2 })
                );
                assert_eq!(refs.lists[list][0].source, refs.collocated.unwrap());
                assert_eq!(
                    refs.lists[1 - list][0].source,
                    VvcReferenceSource::Picture { id: 2, poc: 0 }
                );
            } else if i == 3 {
                assert_eq!(
                    refs.collocated,
                    Some(VvcReferenceSource::Picture { id: 8, poc: 1 })
                );
            }
        }
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let [l0, l1] = if future_l1 { [0, 2] } else { [2, 0] };
                assert_eq!(
                    top.at(32, 32).unwrap().motion,
                    InterMotion::Translational([
                        direct_vector(l0)(36, -40),
                        direct_vector(l1)(-24, 28)
                    ])
                );
            } else if i == 3 {
                let mut pair = [None; 2];
                pair[list] = direct_vector(1)(dx, dy);
                assert_eq!(top.subblock_at(20, 24), Some(pair));
            }
        });
    }
}

#[test]
fn a_mixed_slice_can_reference_a_later_output_picture_and_supply_the_next_colpic() {
    for (temporal, hash, _) in gpm::MIXED_REORDERED_VTM {
        let aus = without_suffix_sei(&gpm::mixed_reordered_chain(temporal));
        let mut order = VvcLayeredOutputOrder::default();
        for (i, au) in aus.iter().enumerate() {
            let step = order
                .observe_au(au, &[3 * i, 3 * i + 1, 3 * i + 2])
                .unwrap();
            let batch = &step[2].batch;
            let refs = &batch.references[0];
            if i == 2 {
                assert_eq!(batch.poc, 1);
                let list = usize::from(temporal);
                let future = VvcReferenceSource::Picture { id: 5, poc: 2 };
                assert_eq!(refs.lists[list][0].source, future);
                assert_eq!(
                    refs.lists[1 - list][0].source,
                    VvcReferenceSource::Picture { id: 6, poc: 1 }
                );
                assert_eq!(refs.collocated, temporal.then_some(future));
            } else if i == 3 {
                assert_eq!(
                    refs.collocated,
                    Some(VvcReferenceSource::Picture { id: 8, poc: 1 })
                );
            }
        }
        check_resampled_outputs(&aus, [gpm::SHARED_TMVP_HASHES[0], hash], |i, _, top| {
            if i == 2 {
                let (x, y, expected) = if temporal {
                    // §8.5.2.12. NoBackwardPredFlag=0. The bottom-right
                    // temporal corner uses ColPic's L0 for the L1 STRP.
                    (20, 24, [None, direct_vector(2)(-8, 8)])
                } else {
                    (32, 0, [direct_vector(2)(-2, -34), direct_vector(1)(2, 34)])
                };
                let block = top.at(x, y).unwrap();
                assert!(block.merge && block.skip);
                assert_eq!(top.subblock_at(x, y), Some(expected));
            } else if i == 3 {
                let expected = if temporal {
                    [direct_vector(3)(0, 0), direct_vector(1)(8, -4)]
                } else {
                    [direct_vector(1)(-28, 36), direct_vector(3)(-12, 16)]
                };
                assert_eq!(top.subblock_at(20, 24), Some(expected));
            }
        });
    }
}

#[test]
fn a_reordered_mixed_slice_cannot_use_the_scaled_base_as_colpic() {
    let mut data = gpm::mixed_reordered_chain(true);
    let good = without_suffix_sei(&data);
    data[1196] |= 0x80; // sh_collocated_from_l0_flag, upper POC 1.
    let bad = without_suffix_sei(&data);
    let upper = bad[2].pictures().nth(2).unwrap();
    assert_eq!(upper.poc(), 1);
    assert_eq!(
        upper.slices()[0].collocated_reference(upper.picture_header()),
        Some((0, 0))
    );
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    for au in &bad[..2] {
        decoder.decode_without_block_maps(au).unwrap();
    }
    assert!(matches!(
        failure(decoder.decode(&bad[2]), None),
        DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "incompatible collocated reference geometry"
        })
    ));
    assert!(matches!(
        failure(decoder.decode(&good[3]), None),
        DecodeError::MissingReference
    ));
    for au in &good {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn a_later_output_picture_must_already_be_a_usable_reference() {
    let mut data = gpm::reordered_tmvp_chain(true);
    data[886] |= 0x20; // ph_non_ref_pic_flag on the upper POC 2.
    let bad = without_suffix_sei(&data);
    let upper = bad[1].pictures().nth(2).unwrap();
    assert_eq!(upper.poc(), 2);
    assert!(upper.picture_header().prefix.ph_non_ref_pic_flag);
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    for au in &bad[..2] {
        decoder.decode_without_block_maps(au).unwrap();
    }
    let error = failure(decoder.decode(&bad[2]), None);
    assert!(
        matches!(
            error,
            DecodeError::Syntax(VvcCodecError::InvalidPicture {
                reason: "invalid reference picture"
            })
        ),
        "{error:?}"
    );
    assert!(matches!(
        failure(decoder.decode(&bad[3]), None),
        DecodeError::MissingReference
    ));
    for au in &without_suffix_sei(&gpm::reordered_tmvp_chain(true)) {
        decoder.decode(au).unwrap();
    }
}

#[test]
fn a_non_reference_picture_cannot_supply_either_temporal_hop() {
    for (offset, consumer) in [(882, 2), (1186, 3)] {
        let mut data = gpm::shared_tmvp_chain();
        data[offset] |= 0x20; // ph_non_ref_pic_flag
        let aus = without_suffix_sei(&data);
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        for au in &aus[..consumer] {
            decoder.decode_without_block_maps(au).unwrap();
        }
        assert!(matches!(
            failure(decoder.decode(&aus[consumer]), None),
            DecodeError::Syntax(VvcCodecError::InvalidPicture {
                reason: "invalid reference picture"
            })
        ));
    }
}

fn reject_mixed_prof(data: &[u8], reason: &str) {
    let bad = without_suffix_sei(data);
    let good = projected(AFFINE_PROJECTED);
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let check = |result| {
        assert!(matches!(
            failure(result, Some(2)),
            DecodeError::Unsupported(found) if found == reason
        ));
    };
    check(decoder.decode_without_block_maps(&bad[0]));
    check(LayeredDecoder::with_block_maps(0).decode(&bad[0]));
    verified(decoder.decode(&good[0]).unwrap());
    check(decoder.decode(&bad[0]));
    for next in [&bad[1], &good[1]] {
        assert!(matches!(
            failure(decoder.decode(next), None),
            DecodeError::MissingReference
        ));
    }
    for au in &good {
        verified(decoder.decode_without_block_maps(au).unwrap());
    }
}

#[test]
fn scaled_prediction_checks_both_lists_against_the_actual_lower_picture() {
    let aus = projected(SCALED_ILRP);
    let mut support = LayeredDecodeSupport::default();
    for (i, au) in aus.iter().enumerate() {
        let ids = [2 * i, 2 * i + 1];
        let row = preflight(&mut support, au, &ids);
        for list in &row[1].batch.references[0].lists {
            let binding = &list[0];
            assert_eq!(
                binding.source,
                VvcReferenceSource::Picture {
                    id: ids[0],
                    poc: i as i32
                }
            );
            assert!(binding.scale.unwrap().constraints_active);
        }
    }
}

#[test]
fn dependent_temporal_prediction_uses_the_bound_colpic_and_resets_on_a_gap() {
    let aus = projected(TMVP_LOCAL);
    let mut support = LayeredDecodeSupport::default();
    preflight(&mut support, &aus[0], &[0, 1]);
    assert!(
        support
            .advance(&aus[2], &[3], |_, _| unreachable!())
            .is_err()
    );
    assert!(
        support
            .advance(&aus[1], &[2], |_, _| unreachable!())
            .is_err()
    );
    preflight(&mut support, &aus[0], &[0, 1]);
    let second = preflight(&mut support, &aus[1], &[2]);
    let refs = &second[0].batch.references[0];
    assert_eq!(
        refs.collocated,
        Some(VvcReferenceSource::Picture { id: 1, poc: 0 })
    );

    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    decoder.decode_without_block_maps(&aus[0]).unwrap();
    assert!(matches!(
        failure(decoder.decode(&aus[2]), None),
        DecodeError::MissingReference
    ));
    assert!(matches!(
        failure(decoder.decode(&aus[1]), None),
        DecodeError::MissingReference
    ));
    for au in &aus[..3] {
        decoder.decode_without_block_maps(au).unwrap();
    }
    let result = decoder.decode(&aus[3]).unwrap();
    let pic = result[0].as_ref().unwrap();
    assert_eq!(pic.poc(), 1);
    // VTM D_BLOCK_STATISTICS_ALL. With no spatial neighbours or HMVP
    // the first 64×16 CU selects temporal merge candidate zero.
    let cu = pic.block_map().unwrap().at(0, 0).unwrap();
    assert_eq!(
        (cu.rect.width, cu.rect.height, cu.skip, cu.merge),
        (64, 16, true, true)
    );
    assert_eq!(
        cu.motion,
        InterMotion::Translational([(0, 72), (2, -72)].map(|(poc, dx_16)| Some(Translation {
            ref_idx: 0,
            reference: VvcReferenceSource::Picture { id: (), poc },
            dx_16,
            dy_16: 0,
        })))
    );
    assert_eq!(
        native_sha256(pic),
        "8c60b4c3c9839707d40a6b476d1b4180633140775d27b26dd9697f1e2c4dc7a9"
    );
}

#[test]
fn delivered_batches_cannot_replace_the_order_or_its_collocated_sources() {
    let aus = projected(ILRP);
    let mut support = LayeredDecodeSupport::default();
    let mut first = preflight(&mut support, &aus[0], &[0, 1]);
    first[0].id = 1;
    first[1].batch.skipped_rasl = true;
    first[1].retained_references.clear();
    first[1].batch.references.clear();
    let mut next = preflight(&mut support, &aus[1], &[2, 3]);
    next[1].batch.references[0].collocated = Some(VvcReferenceSource::Picture { id: 1, poc: 0 });
    next[1].retained_references.push((0, true));
    let last = preflight(&mut support, &aus[2], &[4, 5]);
    let mut order = VvcLayeredOutputOrder::default();
    order.observe_au(&aus[0], &[0, 1]).unwrap();
    order.observe_au(&aus[1], &[2, 3]).unwrap();
    assert_eq!(last, order.observe_au(&aus[2], &[4, 5]).unwrap());
}

#[test]
fn mixed_temporal_merge_and_amvp_use_the_signalled_inter_layer_slots() {
    let aus = projected(TMVP_MIXED);
    let mut order = VvcLayeredOutputOrder::default();
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    order.observe_au(&aus[0], &[0, 1]).unwrap();
    decoder.decode_without_block_maps(&aus[0]).unwrap();
    // D_BLOCK_STATISTICS_ALL. At POC 4 the upper-layer picture at POC 0
    // supplies a temporal candidate for L1[0] only. At POC 2 the upper
    // layer at POC 4 supplies that same vector to L0[2] with zero MVD.
    for (i, poc, list, slot, col, height) in [(1, 4, 1, 0, 0, 8), (2, 2, 0, 2, 4, 32)] {
        let base = 2 * i;
        let batches = order.observe_au(&aus[i], &[base, base + 1]).unwrap();
        let refs = &batches[1].batch.references[0];
        assert_eq!(
            refs.collocated,
            Some(VvcReferenceSource::Picture {
                id: base - 1,
                poc: col
            })
        );
        let binding = &refs.lists[list][slot];
        assert!(
            matches!(binding.target,VvcReferenceTarget::InterLayer { layer_id, poc: p } if layer_id.get()==0 && p == poc)
        );
        assert_eq!(
            binding.source,
            VvcReferenceSource::Picture { id: base, poc }
        );
        assert!(binding.scale.unwrap().constraints_active);
        let pictures = decoder.decode(&aus[i]).unwrap();
        let pic = pictures[1].as_ref().unwrap();
        let cu = pic.block_map().unwrap().at(0, 0).unwrap();
        assert_eq!(
            (cu.rect.width, cu.rect.height, cu.skip, cu.merge),
            (16, height, i == 1, i == 1)
        );
        let mut expected = [None; 2];
        expected[list] = Some(Translation {
            ref_idx: slot as u8,
            reference: VvcReferenceSource::Picture { id: (), poc },
            dx_16: 28,
            dy_16: 0,
        });
        assert_eq!(cu.motion, InterMotion::Translational(expected));
    }
}

#[test]
fn subblock_merge_checks_both_zero_slots_and_preserves_nonuniform_motion() {
    let good = projected(TMVP_GRID);
    let mut order = VvcLayeredOutputOrder::default();
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    let mut count = 0;
    for (i, au) in good.iter().enumerate() {
        let batches = order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
        let decoded = decoder.decode(au).unwrap();
        let pic = decoded[1].as_ref().unwrap();
        let map = pic.block_map().unwrap();
        let here = map
            .units()
            .iter()
            .filter(|cu| cu.motion == InterMotion::Subblock)
            .count();
        if here == 0 {
            continue;
        }
        count += here;
        let refs = &batches[1].batch.references[0];
        for list in &refs.lists {
            let r = &list[0];
            assert!(r.active && matches!(r.target, VvcReferenceTarget::ShortTerm(_)));
            assert!(!r.scale.unwrap().constraints_active);
        }
        assert!(
            refs.lists
                .iter()
                .flatten()
                .any(|r| r.active && matches!(r.target, VvcReferenceTarget::InterLayer { .. }))
        );
        if pic.poc() == 3 {
            // VTM MotionBuf at (64,16) uses only L0 in the top eight
            // rows, then both lists. Never report one vector for the CU.
            let cu = map.at(64, 16).unwrap();
            assert_eq!(
                (cu.rect.width, cu.rect.height, cu.motion),
                (32, 16, InterMotion::Subblock)
            );
            assert_eq!(map.at(95, 31).unwrap().rect, cu.rect);
        }
    }
    assert_eq!(count, 26);
}

#[test]
fn scaled_zero_slots_preserve_subblock_syntax_and_the_next_picture() {
    // VTM 24.0 D_BLOCK_STATISTICS_ALL, motion in 1/16 luma units.
    // POC 4 (32,0) uses only L1 (+24) or only L0 (+28). QP 19 POC 1
    // has no SbCol centre; (72,0) is bi-predicted affine zero padding
    // with residual. QP 31 POC 2 removes L0, keeps L1 (-64) and has
    // a nonzero neighbouring predictor (+128) in a 32×32 merge region.
    for (data, at, list, x, width, height, skip) in [
        (TMVP_SB_ILRP, 1, 1, 32, 16, 8, false),
        (TMVP_SB_L0, 1, 0, 32, 16, 8, false),
        (TMVP_SB_L0, 3, 0, 72, 8, 32, false),
        (TMVP_SB_MER, 2, 0, 16, 16, 8, true),
    ] {
        let aus = projected(data);
        let mut order = VvcLayeredOutputOrder::default();
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        for (i, au) in aus.iter().enumerate() {
            let base = 2 * i;
            let batches = order.observe_au(au, &[base, base + 1]).unwrap();
            if i < at {
                decoder.decode_without_block_maps(au).unwrap();
                continue;
            }
            let decoded = decoder.decode(au).unwrap();
            let pic = decoded[1].as_ref().unwrap();
            assert!(matches!(
                pic.hash_checks().next(),
                Some(HashCheck::Compared {
                    y: true,
                    chroma: Some([true, true]),
                    ..
                })
            ));
            if i != at {
                continue;
            }
            let refs = &batches[1].batch.references[0];
            let ilrp = refs.lists[list][0];
            assert!(ilrp.active && ilrp.scale.unwrap().constraints_active);
            assert_eq!(
                ilrp.source,
                VvcReferenceSource::Picture {
                    id: base,
                    poc: pic.poc()
                }
            );
            assert!(
                matches!(ilrp.target, VvcReferenceTarget::InterLayer{layer_id,poc} if layer_id.get()==0 && poc==pic.poc())
            );
            let local = refs.lists[1 - list][0];
            assert_eq!(refs.collocated, Some(local.source));
            assert_eq!(local.source.id(), Some(base - 1));
            assert!(local.active && matches!(local.target, VvcReferenceTarget::ShortTerm(_)));
            let map = pic.block_map().unwrap();
            let cu = map.at(x, 0).unwrap();
            assert_eq!(
                (cu.rect.x, cu.rect.y, cu.rect.width, cu.rect.height),
                (x, 0, width, height)
            );
            assert_eq!(
                (cu.motion, cu.skip, cu.merge),
                (InterMotion::Subblock, skip, true)
            );
            assert_eq!(map.at(x + width - 1, height - 1).unwrap().rect, cu.rect);
            if at == 3 {
                // AffineType=0. Zero displacement still selects both lists.
                for py in (0..height).step_by(4) {
                    for px in (x..x + width).step_by(4) {
                        let fields = map.subblock_at(px, py).unwrap();
                        assert_eq!(
                            fields.map(|field| field.map(|v| (v.ref_idx, v.dx_16, v.dy_16))),
                            [Some((0, 0, 0)); 2]
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn quarter_sample_subblocks_keep_the_original_cu_and_next_collocated_picture() {
    // VTM 24.0 D_BLOCK_STATISTICS_ALL, 1/16 luma samples. For both
    // POCs the left 16×64 uses L1 (+28,+128). The other 48×64 uses
    // L1 (-32,0) and L0 (-144,0) or (-72,0). The entire 64×64 is a
    // single coded leaf with residual. POC 3 uses POC 2 as ColPic.
    let aus = projected(TMVP_SB_QUARTER);
    let mut order = VvcLayeredOutputOrder::default();
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    for (i, au) in aus.iter().enumerate() {
        let base = 2 * i;
        let batches = order.observe_au(au, &[base, base + 1]).unwrap();
        if !matches!(i, 2 | 4) {
            decoder.decode_without_block_maps(au).unwrap();
            continue;
        }
        let upper = au.pictures().nth(1).unwrap();
        assert_eq!(
            upper.config().picture().pps_deblocking_filter_disabled_flag,
            Some(true)
        );
        let refs = &batches[1].batch.references[0];
        let (local, col) = if i == 2 { (1, 3) } else { (5, 5) };
        assert_eq!(refs.lists[0][0].source.id(), Some(local));
        assert_eq!(refs.collocated.unwrap().id(), Some(col));
        let ilrp = refs.lists[1][0];
        assert_eq!(ilrp.source.id(), Some(base));
        assert!(ilrp.active && ilrp.scale.unwrap().constraints_active);
        let pictures = decoder.decode(au).unwrap();
        let pic = pictures[1].as_ref().unwrap();
        let map = pic.block_map().unwrap();
        let cu = map.at(0, 0).unwrap();
        assert_eq!((cu.rect.width, cu.rect.height), (64, 64));
        assert_eq!(
            (cu.motion, cu.skip, cu.merge),
            (InterMotion::Subblock, false, true)
        );
        for y in (0..64).step_by(4) {
            for x in (0..64).step_by(4) {
                assert_eq!(map.at(x, y), Some(cu));
            }
        }
        assert!(matches!(
            pic.hash_checks().next(),
            Some(HashCheck::Compared {
                y: true,
                chroma: Some([true, true]),
                ..
            })
        ));
    }
}

#[test]
fn split_prediction_filters_only_coded_edges_and_retains_the_collocated_picture() {
    let aus = projected(TMVP_SB_SPLIT);
    let mut order = VvcLayeredOutputOrder::default();
    let refs = aus
        .iter()
        .enumerate()
        .map(|(i, au)| {
            order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap()[1]
                .batch
                .references[0]
                .clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(refs[2].lists[0][0].target, VvcReferenceTarget::ShortTerm(0));
    let ilrp = refs[2].lists[1][0];
    assert!(matches!(
        ilrp.target,
        VvcReferenceTarget::InterLayer { poc: 2, .. }
    ));
    assert!(ilrp.scale.unwrap().constraints_active);
    assert_eq!(refs[4].collocated.unwrap().id(), Some(5));
    let upper = aus[2].pictures().nth(1).unwrap();
    assert_eq!(
        upper.config().picture().pps_deblocking_filter_disabled_flag,
        Some(false)
    );
    assert!(upper.picture_header().ph_lmcs_aps_id.is_some());

    // Full maps, zero budget, no maps and a cold seek with only the
    // target map. The next two enhancement pictures use POC 2.
    for (first_map, budget) in [(0, 1 << 20), (0, 0), (aus.len(), 1 << 20), (4, 1 << 20)] {
        let mut decoder = LayeredDecoder::with_block_maps(budget);
        for (i, au) in aus.iter().enumerate() {
            let pictures = if i < first_map {
                decoder.decode_without_block_maps(au)
            } else {
                decoder.decode(au)
            }
            .unwrap();
            let pic = pictures[1].as_ref().unwrap();
            assert!(matches!(
                pic.hash_checks().next(),
                Some(HashCheck::Compared {
                    y: true,
                    chroma: Some([true, true]),
                    ..
                })
            ));
            if i < first_map {
                assert_eq!(pic.block_map(), Err(BlockMapError::Disabled));
            } else if budget == 0 {
                assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
            } else if i == 2 {
                let map = pic.block_map().unwrap();
                assert_eq!(map.units().len(), 4);
                // VTM D_BLOCK_STATISTICS_ALL. In the first leaf L1 changes
                // from −24 to −16 at x=32, where L0 (−144) also starts.
                // The neighbouring 32×64 uses L1 (+24) throughout.
                let motion = |x| {
                    map.subblock_at(x, 0).unwrap().map(|v| {
                        v.map(|v| (v.ref_idx, v.reference.poc().unwrap(), v.dx_16, v.dy_16))
                    })
                };
                assert_eq!(motion(31), [None, Some((0, 2, -24, 0))]);
                assert_eq!(motion(32), [Some((0, 0, -144, 0)), Some((0, 2, -16, 0))]);
                assert_eq!(motion(95), [None, Some((0, 2, 24, 0))]);
                for (x, width) in [(0, 64), (64, 32)] {
                    let cu = map.at(x, 0).unwrap();
                    assert_eq!((cu.rect.width, cu.rect.height, cu.qp_y), (width, 64, 54));
                    assert_eq!(
                        (cu.motion, cu.skip, cu.merge),
                        (InterMotion::Subblock, false, true)
                    );
                    assert_eq!(map.at(x + width - 1, 63), Some(cu));
                }
            } else {
                assert!(!pic.block_map().unwrap().units().is_empty());
            }
            if i == 2 {
                // D_REC_CB_*_LF, after LMCS inversion. An internal luma
                // motion edge and the actual bottom / right TU edges.
                assert_eq!(pic.rows(0).nth(32).unwrap()[32], 844);
                assert_eq!(pic.rows(0).nth(63).unwrap()[0], 206);
                assert_eq!(pic.rows(1).nth(7).unwrap()[31], 507);
                assert_eq!(pic.rows(2).nth(7).unwrap()[31], 568);
            }
        }
    }
}

#[test]
fn subquarter_motion_survives_ordinary_merge_and_later_picture_reuse() {
    for data in [TMVP_SB_PRECISION, TMVP_SB_FOLLOW] {
        let follow = data == TMVP_SB_FOLLOW;
        let aus = projected(data);
        let mut order = VvcLayeredOutputOrder::default();
        for (i, au) in aus.iter().enumerate() {
            let pus = order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
            if i == 5 && follow {
                let refs = &pus[1].batch.references[0];
                assert_eq!(refs.collocated.unwrap().id(), Some(3));
                let base = refs.lists[0][2];
                assert!(base.active && base.scale.unwrap().constraints_active);
                assert_eq!(base.source.id(), Some(10));
                assert_eq!(refs.lists[1][2].source.id(), Some(9));
            }
        }
        for (first_map, budget) in [(0, 1 << 20), (0, 0), (aus.len(), 1 << 20), (5, 1 << 20)] {
            let mut decoder = LayeredDecoder::with_block_maps(budget);
            for (i, au) in aus.iter().enumerate() {
                let pictures = if i < first_map {
                    decoder.decode_without_block_maps(au)
                } else {
                    decoder.decode(au)
                }
                .unwrap();
                let pic = pictures[1].as_ref().unwrap();
                assert!(matches!(
                    pic.hash_checks().next(),
                    Some(HashCheck::Compared {
                        y: true,
                        chroma: Some([true, true]),
                        ..
                    })
                ));
                if i < first_map {
                    assert_eq!(pic.block_map(), Err(BlockMapError::Disabled));
                } else if budget == 0 {
                    assert_eq!(pic.block_map(), Err(BlockMapError::BudgetExceeded));
                } else if i == 4 {
                    // POC 3 uses (72,−2) then (−72,0) in its first CU.
                    // The ordinary merge immediately to its right inherits
                    // the latter. Neither CU can be folded into the other.
                    let map = pic.block_map().unwrap();
                    assert_eq!(map.units().len(), 5);
                    assert_eq!(map.at(0, 0).unwrap().motion, InterMotion::Subblock);
                    assert_eq!(map.at(0, 0), map.at(31, 63));
                    assert!(map.at(32, 0).unwrap().merge);
                    assert_motion(pic, (32, 0), 0, 2, [-72, 0]);
                } else if i == 5 {
                    let map = pic.block_map().unwrap();
                    let tr = |ref_idx, poc, dx_16, dy_16| {
                        Some(Translation {
                            ref_idx,
                            reference: VvcReferenceSource::Picture { id: (), poc },
                            dx_16,
                            dy_16,
                        })
                    };
                    let motion = if follow {
                        [tr(2, 5, 0, 0), tr(2, 3, 0, 0)]
                    } else {
                        [tr(0, 4, 72, -2), tr(0, 5, -32, 0)]
                    };
                    assert_eq!(map.units().len(), 4);
                    for cu in map.units().iter().take(if follow { 4 } else { 1 }) {
                        assert_eq!((cu.skip, cu.merge), (follow, true));
                        assert_eq!(cu.motion, InterMotion::Translational(motion));
                    }
                }
            }
        }
    }
}

#[test]
fn a_control_point_mismatch_must_not_publish_an_approximation_or_seed_history() {
    let bad = projected(TMVP_SB_PROJECTION);
    let good = projected(TMVP_SB_SPLIT);
    assert_eq!(bad.len(), 6);
    let mut supported = None;
    for (first_map, budget) in [(0, 1 << 20), (0, 0), (bad.len(), 1 << 20), (4, 1 << 20)] {
        let mut decoder = LayeredDecoder::with_block_maps(budget);
        let mut decode = |i: usize| {
            if i < first_map {
                decoder.decode_without_block_maps(&bad[i])
            } else {
                decoder.decode(&bad[i])
            }
        };
        for i in 0..4 {
            assert_eq!(decode(i).unwrap().len(), 2);
        }
        // VTM POC 3, (64,64). All four 4×4 cells in the first 8×8
        // require L0 (72,0). If the inherited control points eventually
        // allow this, require the exact picture and its successor.
        let result = decode(4);
        assert_eq!(*supported.get_or_insert(result.is_ok()), result.is_ok());
        if let Ok(pictures) = &result {
            assert_eq!(
                native_sha256(pictures[1].as_ref().unwrap()),
                "c97a7faa7a596dff1225aa1c39e1dcec804982d6319d30afc99bf3e7df4b2ef2"
            );
            assert_eq!(
                native_sha256(decode(5).unwrap()[1].as_ref().unwrap()),
                "3264297ec13b8758fa732ea097e1955431831611cb044d85b88f330b94f7f18b"
            );
            continue;
        }
        assert!(matches!(
            failure(result, Some(1)),
            DecodeError::Unsupported("mixed SbTMVP motion projection")
        ));
        for i in [5, 4] {
            assert!(matches!(
                failure(decode(i), None),
                DecodeError::MissingReference
            ));
        }
        for au in &good[..4] {
            decoder.decode_without_block_maps(au).unwrap();
        }
        let pictures = decoder.decode(&good[4]).unwrap();
        assert_eq!(
            native_sha256(pictures[1].as_ref().unwrap()),
            "a9553b8d777241492d7e5ee8b2675816ba0852a9849469e8ec192bcacd265c3d"
        );
    }
}

#[test]
fn mmvd_checks_the_selected_base_before_any_layer_is_published() {
    let good = projected(MMVD_ILRP);
    let bad = projected(MMVD_HPEL);
    for budget in [None, Some(0), Some(1 << 20)] {
        let mut decoder = LayeredDecoder::with_block_maps(budget.unwrap_or_default());
        decoder.decode_without_block_maps(&bad[0]).unwrap();
        // POC 4, (64,0) 32×32: horizontal MVs 20 and 60 in 1/16 units
        // cannot be expressed on the inherited half-sample grid.
        let result = if budget.is_some() {
            decoder.decode(&bad[1])
        } else {
            decoder.decode_without_block_maps(&bad[1])
        };
        assert!(matches!(
            failure(result, Some(1)),
            DecodeError::Unsupported("mixed inter-layer MMVD precision")
        ));
        assert!(matches!(
            failure(decoder.decode(&bad[2]), None),
            DecodeError::MissingReference
        ));
        decoder.decode_without_block_maps(&good[0]).unwrap();
        let output = decoder.decode(&good[1]).unwrap();
        let upper = output[1].as_ref().unwrap();
        assert_eq!(
            native_sha256(upper),
            "048005be66ff5c902efe22b03fb9d8c1f1ebfc36c3f3f87d613268df30aa1aea"
        );
        if budget == Some(1 << 20) {
            // VTM signals MMVD here too, but both slots point to the
            // lower picture at POC 4. Equal distances take (557)–(560).
            let cu = upper.block_map().unwrap().at(72, 0).unwrap();
            assert_eq!((cu.rect.width, cu.rect.height), (16, 32));
            let motion = |ref_idx, dx_16| {
                Some(Translation {
                    ref_idx,
                    reference: VvcReferenceSource::Picture { id: (), poc: 4 },
                    dx_16,
                    dy_16: 0,
                })
            };
            assert_eq!(
                cu.motion,
                InterMotion::Translational([motion(1, -16), motion(0, 0)])
            );
        }
    }
}

#[test]
fn mmvd_preserves_both_reference_orders_and_the_original_skip_and_merge_flags() {
    // VTM D_SYNTAX, D_BLOCK_STATISTICS_ALL, POC 4. At (0,0) of
    // MMVD_MIXED the previous unmarked ILRP got 0 instead of -64.
    // In MMVD_HISTORY the ILRP is L1. The second CU carries residual.
    for (data, slot, pocs, expected) in [
        (
            MMVD_MIXED,
            1,
            [4, 0],
            &[(0, 0, true, [(-64, 0), (64, 0)])][..],
        ),
        (
            MMVD_NATIVE,
            0,
            [0, 4],
            &[(0, 32, true, [(0, 64), (0, -64)])][..],
        ),
        (
            MMVD_HISTORY,
            0,
            [0, 4],
            &[
                (0, 0, true, [(-8, 0), (8, 0)]),
                (8, 0, false, [(24, 0), (-24, 0)]),
                (36, 0, true, [(16, 0), (-16, 0)]),
                (64, 0, true, [(28, 0), (-28, 0)]),
                (0, 64, true, [(24, 0), (8, 0)]),
            ][..],
        ),
    ] {
        let aus = projected(data);
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        decoder.decode_without_block_maps(&aus[0]).unwrap();
        let output = decoder.decode(&aus[1]).unwrap();
        let picture = output[1].as_ref().unwrap();
        let map = picture.block_map().unwrap();
        for &(x, y, skip, motion) in expected {
            let cu = map.at(x, y).unwrap();
            assert_eq!(
                (cu.rect.x, cu.rect.y, cu.skip, cu.merge),
                (x, y, skip, true)
            );
            assert_eq!(
                cu.motion,
                InterMotion::Translational([0, 1].map(|list| Some(Translation {
                    ref_idx: slot,
                    reference: VvcReferenceSource::Picture {
                        id: (),
                        poc: pocs[list]
                    },
                    dx_16: motion[list].0,
                    dy_16: motion[list].1,
                })))
            );
        }
        for mut cold in [
            LayeredDecoder::default(),
            LayeredDecoder::with_block_maps(0),
        ] {
            cold.decode_without_block_maps(&aus[0]).unwrap();
            let replay = cold.decode(&aus[1]).unwrap();
            assert_eq!(
                native_sha256(replay[1].as_ref().unwrap()),
                native_sha256(picture)
            );
        }
    }
}

#[test]
fn scaled_prediction_does_not_depend_on_the_block_map_budget() {
    let aus = projected(SCALED_ILRP);
    let mut decoder = LayeredDecoder::with_block_maps(0);
    decoder.decode_without_block_maps(&aus[0]).unwrap();
    for au in &aus[1..] {
        let pictures = decoder.decode(au).unwrap();
        let upper = pictures[1].as_ref().unwrap();
        assert_eq!(upper.block_map(), Err(BlockMapError::BudgetExceeded));
        assert!(matches!(
            upper.hash_checks().collect::<Vec<_>>().as_slice(),
            [HashCheck::Compared {
                y: true,
                chroma: Some([true, true]),
                ..
            }]
        ));
    }
}

#[test]
fn the_block_map_budget_is_shared_even_when_the_previous_au_was_unobserved() {
    let aus = projected(GROUPED);
    let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
    decoder.decode_without_block_maps(&aus[0]).unwrap();
    let full = decoder.decode(&aus[1]).unwrap();
    let bytes = full[0]
        .as_ref()
        .unwrap()
        .block_map()
        .unwrap()
        .retained_bytes();
    let mut limited = LayeredDecoder::with_block_maps(bytes);
    limited.decode_without_block_maps(&aus[0]).unwrap();
    let out = limited.decode(&aus[1]).unwrap();
    assert_eq!(
        out[0]
            .as_ref()
            .unwrap()
            .block_map()
            .unwrap()
            .retained_bytes(),
        bytes
    );
    assert_eq!(
        out[1].as_ref().unwrap().block_map(),
        Err(BlockMapError::BudgetExceeded)
    );
    assert!(out[1].as_ref().unwrap().hash_checks().all(|check| matches!(
        check,
        HashCheck::Compared {
            y: true,
            chroma: Some([true, true]),
            ..
        }
    )));
}
