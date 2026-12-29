//! VTM 24.0 synthetic 8-bit 4:2:0 sequences encoded with controlled
//! long-term RPL entries. Independent DecoderApp output in POC order,
//! one byte per sample. Also verify the original per-picture DPH on
//! each plane and the selected slot from D_BLOCK_STATISTICS_ALL.
use super::*;

fn reference_output(bytes: &[u8], count: usize, expected: &str) -> Vec<Picture> {
    let mut pictures = blocks::alongside(bytes, 512 * 1024);
    assert_eq!(pictures.len(), count);
    pictures.sort_by_key(Picture::poc);
    let mut sum = Sha256::new();
    for (poc, pic) in pictures.iter().enumerate() {
        assert_eq!(pic.poc(), poc as i32);
        assert_eq!(
            pic.hash_checks().collect::<Vec<_>>(),
            [HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]
        );
        for component in 0..3 {
            for &value in pic.rows(component).flatten() {
                sum.update([u8::try_from(value).unwrap()]);
            }
        }
    }
    assert_eq!(format!("{:x}", sum.finalize()), expected);
    pictures
}

fn target(bytes: &[u8], poc: i32, slot: usize) -> VvcReferenceTarget {
    let mut order = VvcOutputOrder::default();
    for au in assemble(bytes) {
        let batch = order.observe(&au, ()).unwrap();
        if batch.poc == poc {
            return batch.references[0].lists[0][slot].target;
        }
    }
    panic!("missing POC {poc}");
}

#[test]
fn short_and_long_term_slots_stay_distinct_after_lsb_wrap() {
    let mixed = include_bytes!("../vtm-lt-mixed.vvc");
    let pics = reference_output(
        mixed,
        5,
        "21e3c58e137665685586198959ecdea0546fddb990cb3194ba0de288645be976",
    );
    assert_eq!(target(mixed, 2, 1), VvcReferenceTarget::LongTermLsb(0));
    assert_motion(&pics[2], (0, 0), 1, 0, [0, 0]);

    // Four-bit POC. Both retained pictures have LSB 0 at POC 17.
    let wrap = include_bytes!("../vtm-lt-wrap.vvc");
    let pics = reference_output(
        wrap,
        18,
        "76f11b8d9c0a24f0363f93940bde488500a87136c10fa8ec38b14b99736b1d9f",
    );
    assert_eq!(target(wrap, 17, 0), VvcReferenceTarget::LongTerm(0));
    assert_eq!(target(wrap, 17, 1), VvcReferenceTarget::ShortTerm(16));
    assert_motion(&pics[17], (0, 0), 0, 0, [0, 0]);
}

#[test]
fn two_long_term_distances_use_the_unscaled_collocated_vector() {
    let pics = reference_output(
        include_bytes!("../vtm-lt-tmvp.vvc"),
        3,
        "b5a213916b48a152c639f4cf4a662308398b1c3a854cca4bab6b31498fded85f",
    );
    // Both lists point at the same long-term picture from distances
    // one and two. Temporal prediction must not double the vector.
    assert_motion(&pics[2], (0, 0), 0, 0, [64, 0]);
}

#[test]
fn parallel_merge_excludes_the_long_term_neighbour_for_sbcol() {
    let pics = reference_output(
        include_bytes!("../vtm-lt-a1.vvc"),
        3,
        "36a8d9ee4577142079bcc0acfb6f92e2bb8997316ae673bd18b0a4c2c7262efe",
    );
    // In the 32×32 merge region, A1 cannot displace the collocated
    // samples for the right-hand 16×32 CU (§8.5.5.2).
    assert_motion(&pics[2], (0, 0), 1, 1, [0, 256]);
    let map = pics[2].block_map().unwrap();
    assert_eq!(map.at(16, 0).unwrap().motion, InterMotion::Subblock);
    for (y, dx_16) in [(0, 64), (16, -64)] {
        assert_eq!(
            map.subblock_at(16, y),
            Some([
                Some(Translation {
                    ref_idx: 0,
                    reference: VvcReferenceSource::Picture { id: (), poc: 0 },
                    dx_16,
                    dy_16: 0,
                }),
                None
            ])
        );
    }
}

#[test]
fn long_term_marking_changes_mmvd_and_symmetric_reference_selection() {
    let mixed = reference_output(
        include_bytes!("../vtm-lt-mmvd.vvc"),
        5,
        "7d61539ea999940dc17edddb22e7bc0e2f9a8f030447c31a0271ef0632d1bba3",
    );
    let smvd = reference_output(
        include_bytes!("../vtm-lt-symmetric.vvc"),
        5,
        "155ddf9e54aa3df5f5fc2bc7186d023b9211afe70b691d593c446d66925827ee",
    );
    // §8.5.2.7 uses opposite signs without distance scaling. §8.3.5
    // skips the closer long-term L0[0] for symmetric MVD.
    for (pic, idx, dx) in [(&mixed[1], 0, 16), (&smvd[3], 1, 48)] {
        let block = pic.block_map().unwrap().at(0, 0).unwrap();
        let mv = |ref_idx, poc, dx_16| {
            Some(Translation {
                ref_idx,
                reference: VvcReferenceSource::Picture { id: (), poc },
                dx_16,
                dy_16: 0,
            })
        };
        assert_eq!(
            block.motion,
            InterMotion::Translational([mv(idx, 0, dx), mv(0, 4, -dx)])
        );
    }
}

#[test]
fn long_term_resampling_and_explicit_weights_use_the_selected_reference() {
    let down = reference_output(
        include_bytes!("../vtm-lt-rpr.vvc"),
        4,
        "56962b551dff0e874e8f9b8ed2cc800fcf3502ecb3ee3f357fbc136adaf01ace",
    );
    assert_motion(&down[3], (0, 0), 2, 0, [0, 0]);
    let up = reference_output(
        include_bytes!("../vtm-lt-weighted.vvc"),
        3,
        "419aa08d2b2aea130d11cef4fc21d1eea2d827fd21e284637346c2939db9e670",
    );
    assert_motion(&up[2], (0, 0), 0, 1, [320, -960]);
}

#[test]
fn gdr_neutral_long_term_reference_is_hidden_until_the_clean_picture() {
    // DecoderApp 24.0. The cold prefix omits pictures 0..4 and the
    // four DPH messages before recovery. The final two keep their DPH.
    let full = reference_output(
        include_bytes!("../vtm-lt-gdr.vvc"),
        11,
        "6902c28c11642f97d5258ec8d2ef3551d7b46334062b386ddf56540a47d4bf78",
    );
    let cold = include_bytes!("../vtm-lt-gdr-cold.vvc");
    let frames = assemble(cold);
    assert_eq!(frames.len(), 6);
    let mut order = VvcOutputOrder::default();
    let mut support = DecodeSupport::default();
    for (index, au) in frames.iter().enumerate() {
        let batch = order.observe(au, index).unwrap();
        assert_eq!(batch.poc, index as i32 + 5);
        assert_eq!(batch.output == VvcPictureOutput::Hidden, index < 4);
        if index == 0 {
            let list = &batch.references[0].lists[0];
            assert_eq!(list[0].target, VvcReferenceTarget::LongTerm(4));
            assert_eq!(
                list.iter().map(|r| r.source).collect::<Vec<_>>(),
                [4, 3, 2, 1].map(|poc| VvcReferenceSource::Generated { poc })
            );
        }
        support.advance(au, &batch).unwrap();
    }
    let pics = blocks::alongside(cold, 512 * 1024);
    let first = pics[0].block_map().unwrap();
    for x in (16..64).step_by(4) {
        for y in (0..64).step_by(4) {
            assert!(matches!(
                first.at(x, y).unwrap().motion,
                InterMotion::Translational([
                    Some(Translation {
                        reference: VvcReferenceSource::Generated { poc: 4 },
                        ref_idx: 0,
                        ..
                    }),
                    None
                ])
            ));
        }
    }
    for (index, picture) in pics.iter().enumerate() {
        if index < 4 {
            assert_eq!(picture.hash_checks().count(), 0);
        } else {
            let continuous = &full[index + 5];
            assert!(picture.hash_checks().eq(continuous.hash_checks()));
            for component in 0..3 {
                assert!(picture.rows(component).eq(continuous.rows(component)));
            }
        }
    }
}
