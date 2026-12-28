//! VTM 24.0, OLS 1. The hidden ILRP base is also decoded independently
//! at OLS 0 to compare every sample of both layers.
use super::*;
use codec_vvc::{
    access::{
        VvcAccessUnitSplitter, VvcLayerSurvey, VvcLayeredAccessUnit, VvcLayeredAccessUnitAssembler,
        VvcOlsSelection,
    },
    decode::{LayeredDecodeSupport, LayeredDecoder},
    output::VvcLayeredOutputOrder,
};

const GROUPED: &[u8] = include_bytes!("../vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../vtm-ilrp.vvc");
// VTM 24.0 low-delay B, two_layers_ELonlyILP, 64² → 96². Layer 0's
// scaling window starts at (2, 4) luma samples. ALF, CIIP, affine and
// Geo are off. The first AUD allows the B slice in the enhancement layer.
const SCALED_ILRP: &[u8] = include_bytes!("../vtm-scaled-ilrp.vvc");
// VTM 24.0 random-access GOP16, two_layers_max_tid_ref_pic, 64×64 / 96×96,
// OLS 1:4. ALF, affine, Geo, CIIP, TMVP, MMVD, DMVR and BDOF off. The
// first AUD permits the B slice. The projected base keeps only POCs 0, 4.
const MIXED_ILRP: &[u8] = include_bytes!("../vtm-mixed-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../vtm-spatial.vvc");

fn projected(data: &[u8]) -> Vec<VvcLayeredAccessUnit> {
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
    let mut assembler = VvcLayeredAccessUnitAssembler::try_new(plan.clone()).unwrap();
    let mut output = Vec::new();
    for au in input {
        for (nal, _) in plan.extract_au(au).unwrap() {
            output.extend(assembler.push(nal, ()).unwrap());
        }
    }
    output.extend(assembler.finish().unwrap());
    output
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
    ] {
        let mut hashes = [Sha256::new(), Sha256::new()];
        let mut pocs = [Vec::new(), Vec::new()];
        let mut decoder = LayeredDecoder::with_block_maps(1 << 20);
        let mut support = LayeredDecodeSupport::default();
        let mut order = VvcLayeredOutputOrder::default();
        let aus = projected(data);
        for (i, au) in aus.iter().enumerate() {
            let ids = [2 * i, 2 * i + 1];
            let count = au.pictures().len();
            let batches = order.observe_au(au, &ids[..count]).unwrap();
            support.advance(au, &batches).unwrap();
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
                for channel in 0..3 {
                    for row in pic.rows(channel) {
                        for sample in row {
                            hashes[layer].update(sample.to_le_bytes());
                        }
                    }
                }
            }
        }
        if data == MIXED_ILRP {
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

#[test]
fn mixed_prediction_requires_the_base_in_the_same_au_and_resets_on_loss() {
    // Keep the AUD, removing layer 0's VCL and suffix hash at POC 4.
    let damaged = projected(&[&MIXED_ILRP[..760], &MIXED_ILRP[893..]].concat());
    let mut decoder = LayeredDecoder::default();
    decoder.decode(&damaged[0]).unwrap();
    assert!(matches!(
        decoder.decode(&damaged[1]),
        Err(DecodeError::Syntax(VvcCodecError::InvalidPicture {
            reason: "missing direct reference layer in this AU"
        }))
    ));
    assert!(matches!(
        decoder.decode(&damaged[2]),
        Err(DecodeError::MissingReference)
    ));
    let original = projected(MIXED_ILRP);
    assert!(matches!(
        decoder.decode(&original[1]),
        Err(DecodeError::MissingReference)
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
        decoder.decode(&broken[1]),
        Err(DecodeError::Backend(_))
    ));
    assert!(matches!(
        decoder.decode(&broken[2]),
        Err(DecodeError::MissingReference)
    ));
    decoder.decode(&original[0]).unwrap();
    assert!(matches!(
        decoder.decode(&broken[1]),
        Err(DecodeError::MissingReference)
    ));
    assert!(matches!(
        decoder.decode(&original[1]),
        Err(DecodeError::MissingReference)
    ));
    for au in &original {
        assert_eq!(decoder.decode(au).unwrap().len(), 2);
    }
}

#[test]
fn inter_layer_prediction_requires_the_exact_earlier_pu_and_supported_geometry() {
    let mut support = LayeredDecodeSupport::default();
    let mut order = VvcLayeredOutputOrder::default();
    let aus = projected(ILRP);
    let mut first = order.observe_au(&aus[0], &[0, 1]).unwrap();
    first[1].batch.references[0].lists[0][0].source = VvcReferenceSource::Picture { id: 1, poc: 0 };
    assert!(matches!(
        support.advance(&aus[0], &first),
        Err(DecodeError::MissingReference)
    ));
    let next = order.observe_au(&aus[1], &[2, 3]).unwrap();
    assert!(matches!(
        support.advance(&aus[1], &next),
        Err(DecodeError::MissingReference)
    ));
    // This sequence additionally uses ALF in the first scaled PU.
    let scaled = projected(SPATIAL);
    let first = order.observe_au(&scaled[0], &[0, 1]).unwrap();
    assert!(matches!(
        support.advance(&scaled[0], &first),
        Err(DecodeError::Unsupported("reference picture resampling"))
    ));
    let mut decoder = LayeredDecoder::default();
    assert!(matches!(
        decoder.decode(&scaled[0]),
        Err(DecodeError::Unsupported("reference picture resampling"))
    ));
    assert!(matches!(
        decoder.decode(&scaled[1]),
        Err(DecodeError::MissingReference)
    ));
}

#[test]
fn scaled_prediction_checks_both_lists_against_the_actual_lower_picture() {
    let aus = projected(SCALED_ILRP);
    let mut support = LayeredDecodeSupport::default();
    let mut order = VvcLayeredOutputOrder::default();
    let first = order.observe_au(&aus[0], &[0, 1]).unwrap();
    let next = order.observe_au(&aus[1], &[2, 3]).unwrap();
    let mut wrong_scale = first.clone();
    let binding = &mut wrong_scale[1].batch.references[0].lists[1][0];
    binding.scale.as_mut().unwrap().x += 1;
    assert!(matches!(
        support.advance(&aus[0], &wrong_scale),
        Err(DecodeError::InconsistentPicture)
    ));
    support.advance(&aus[0], &first).unwrap();
    let mut mixed = next.clone();
    mixed[1].batch.references[0].lists[1][0].target = VvcReferenceTarget::ShortTerm(0);
    assert!(matches!(
        support.advance(&aus[1], &mixed),
        Err(DecodeError::MissingReference)
    ));
    support.advance(&aus[0], &first).unwrap();
    let local = &mut mixed[1].batch.references[0].lists[1][0];
    local.source = VvcReferenceSource::Picture { id: 1, poc: 0 };
    let upper = |i: usize| {
        aus[i]
            .pictures()
            .nth(1)
            .unwrap()
            .config()
            .reference_geometry()
    };
    local.scale = Some(upper(1).reference_scale(upper(0), true).unwrap());
    assert!(matches!(
        support.advance(&aus[1], &mixed),
        Err(DecodeError::Unsupported("mixed inter-layer MMVD"))
    ));
    assert!(matches!(
        support.advance(&aus[1], &next),
        Err(DecodeError::MissingReference)
    ));
    support.advance(&aus[0], &first).unwrap();
    support.advance(&aus[1], &next).unwrap();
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
