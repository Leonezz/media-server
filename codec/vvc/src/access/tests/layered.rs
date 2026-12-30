//! VTM 24.0 independent output-layer groups and actual inter-layer prediction.
use super::*;

const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../tests/vtm-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../tests/vtm-spatial.vvc");

#[test]
fn parameter_sets_must_precede_the_ph_and_first_vcl_even_before_projection() {
    let nals = two_slices();
    let mut splitter = VvcAccessUnitSplitter::default();
    for i in [3, 4] {
        for (tag, n) in nals[..i].iter().enumerate() {
            assert!(splitter.push(n.clone(), tag).unwrap().is_none());
        }
        let mut at = None;
        let mut push = |n: &VvcNalUnit, tag| {
            splitter.push_tracked(n.clone(), tag, |&t| at = Some(t), Err, |_| {})
        };
        let result = if i == 3 {
            push(&nals[0], 10)
        } else {
            // This SEI might belong to this picture. Only the following
            // slice proves that the SPS did not start a new PU.
            push(&nal(VvcNaluType::PrefixSeiNut, &[1, 1, 0xe0, 0x80]), 9).unwrap();
            push(&nals[0], 10).unwrap();
            push(&nals[i], i)
        };
        assert!(matches!(result, Err(VvcCodecError::InvalidPicture { .. })));
        assert_eq!(at, Some(10));
    }
}

#[test]
fn physical_slice_order_is_checked_before_ols_filtering() {
    use VvcNaluType::*;
    let base = two_slices();
    let prefix = &vtm()[3];
    // T0 extraction would remove a misplaced TID 1 APS before the
    // selected assembler sees it.
    let mut header = VvcNaluHeader::new(SuffixApsNut);
    header.nuh_temporal_id_plus1 = VvcTemporalIdPlus1::try_from(2).unwrap();
    let suffix = VvcNalUnit::try_new(header, prefix.payload().clone()).unwrap();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut reject = |nals: &[VvcNalUnit], source, expected| {
        let mut at = None;
        let result = nals.iter().enumerate().try_for_each(|(tag, n)| {
            splitter
                .push_tracked(n.clone(), tag, |&t| at = Some(t), Err, |_| {})
                .map(|_| ())
        });
        assert!(
            matches!(result, Err(VvcCodecError::InvalidPicture { reason }) if reason == expected)
        );
        assert_eq!(at, Some(source));
    };
    for item in [
        suffix.clone(),
        nal(SuffixSeiNut, &[4, 2, 181, 1, 0x80]),
        nal(FdNut, &[0xff, 0x80]),
        nal(Unspec30, &[0x80]),
        nal(Unspec31, &[0x80]),
    ] {
        let mut nals = base.clone();
        nals.insert(3, item);
        reject(&nals, 3, "suffix before first slice");
    }
    for (item, reason) in [
        (prefix.clone(), "picture prefix between slices"),
        (suffix.clone(), "suffix APS before last slice"),
        (nal(EosNut, &[]), "EOS before last slice"),
    ] {
        let mut nals = base.clone();
        nals.insert(4, item);
        // A discarded VCL cannot hide an earlier invalid NAL.
        nals.insert(5, nal(RsvVcl4, &[0x80]));
        reject(&nals, 4, reason);
    }
    // The next VCL decides whether UNSPEC_28 starts a new PU. A suffix
    // after this tentative prefix must not be assigned to the previous PU.
    let mut next = base.clone();
    next.extend([nal(Unspec28, &[0x80]), nal(Unspec30, &[0x80])]);
    next.extend_from_slice(&base[2..]);
    reject(&next, 6, "suffix before first slice");

    // A suffix APS before a tentative prefix still belongs to this
    // picture, but only if the previous slice really was the last one.
    let mut nals = base.clone();
    nals.insert(4, suffix.clone());
    nals.insert(5, nal(Unspec28, &[0x80]));
    reject(&nals, 4, "suffix APS before last slice");
    nals.swap(4, 5);
    reject(&nals, 5, "suffix APS before last slice");

    nals.insert(5, prefix.clone());
    reject(&nals, 5, "picture prefix between slices");

    // After rejection the same splitter must retain exact physical tags
    // for the legal mix on both sides of the first VCL.
    let between = [
        nal(PrefixSeiNut, &[4, 2, 181, 1, 0x80]),
        nal(Unspec28, &[0x80]),
        nal(Unspec29, &[0x80]),
    ];
    let mut nals = base[..3].to_vec();
    nals.push(prefix.clone());
    nals.extend_from_slice(&between);
    nals.push(base[3].clone());
    nals.extend(between);
    nals.extend([
        nal(SuffixSeiNut, &[4, 2, 181, 1, 0x80]),
        nal(FdNut, &[0xff, 0x80]),
        nal(Unspec30, &[0x80]),
        nal(Unspec31, &[0x80]),
        nal(SuffixApsNut, &[0xe0, 0x20]), // reserved APS type
        base[4].clone(),
        VvcNalUnit::try_new(VvcNaluHeader::new(SuffixApsNut), prefix.payload().clone()).unwrap(),
        nal(EosNut, &[]),
        nal(EosNut, &[]),
    ]);
    for (tag, n) in nals.iter().enumerate() {
        assert!(splitter.push(n.clone(), tag).unwrap().is_none());
    }
    let au = splitter.finish().unwrap().unwrap();
    assert!(
        au.units()
            .iter()
            .map(|(n, tag)| (*tag, n))
            .eq(nals.iter().enumerate())
    );
    assert_eq!(
        VvcAccessUnit::try_new(None, nals).unwrap().slices().len(),
        2
    );
}

#[test]
fn physical_clvs_checks_referenced_sps_before_ols_selection() {
    let stream = VvcAnnexB::decode_exact(GROUPED).unwrap();
    let units = stream.units();
    // OLS 0 would discard layer 1. Its second picture can activate the
    // spare SPS 2 only when that layer itself starts a new CLVS.
    let mut splitter = VvcAccessUnitSplitter::default();
    for (selects_new, idr) in [(false, false), (true, false), (true, true)] {
        for (i, unit) in units[..16].iter().enumerate() {
            let ready = splitter.push(unit.nal.clone(), i).unwrap();
            assert_eq!(ready.is_some(), i == 13);
        }
        let spare = edited(&units[8].nal, |v| v[0] = 0x21);
        splitter.push(spare, 40).unwrap();
        if selects_new {
            splitter
                .push(edited(&units[9].nal, |v| v[1] = 0x80), 41)
                .unwrap();
        }
        let upper = if idr {
            edited(&units[11].nal, |v| v[1] = 1)
        } else {
            units[16].nal.clone()
        };
        splitter.push(upper, 42).unwrap();
        let mut at = None;
        let result = splitter.finish_tracked(|&id| at = Some(id), Err, |_| {});
        if selects_new && !idr {
            assert!(matches!(
                result,
                Err(VvcCodecError::InvalidPicture {
                    reason: "SPS identifier changed within a CLVS"
                })
            ));
            assert_eq!(at, Some(42));
        } else {
            let au = result.unwrap().unwrap();
            assert!(!au.starts_cvs());
            assert_eq!(au.pictures[1].clvss, idr);
        }
    }
}

#[test]
fn physical_clvs_checks_each_slice_and_preserves_the_preceding_au() {
    use VvcNaluType::*;
    let units = vtm();
    let mut extra = units[..6].to_vec();
    extra.push(edited(&units[5], |v| v[0] &= 0x7f));
    assert_eq!(super::physical(extra).err(), Some(6));

    // Standalone IDR PH followed by an embedded CRA PH (POC 1).
    // Only the prefix is consumed by the physical splitter.
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, unit) in two_slices().into_iter().enumerate() {
        assert!(splitter.push(unit, i).unwrap().is_none());
    }
    let first = splitter
        .push(nal(CraNut, &[0xc4, 0x04, 0xc0]), 5)
        .unwrap()
        .unwrap();
    assert_eq!(first.units().len(), 5);
    let mut at = None;
    let result = splitter.finish_tracked(|&id| at = Some(id), Err, |_| {});
    assert!(matches!(
        result,
        Err(VvcCodecError::InvalidPicture {
            reason: "PH placement changed within a CLVS"
        })
    ));
    assert_eq!(at, Some(5));
}

#[test]
fn physical_clvs_resets_the_active_sps_on_eos_not_an_in_stream_cra_or_gdr() {
    use VvcNaluType::*;
    for kind in [CraNut, GdrNut] {
        for eos in [false, true] {
            let mut first = two_slices();
            if eos {
                first.push(nal(EosNut, &[]));
            }
            let mut second = two_slice_refresh(kind);
            second[0] = edited(&second[0], |v| v[0] |= 0x10);
            second[1] = edited(&second[1], |v| v[1] |= 0x40);
            let mut splitter = VvcAccessUnitSplitter::default();
            for (i, unit) in first.into_iter().chain(second).enumerate() {
                splitter.push(unit, i).unwrap();
            }
            let mut at = None;
            let result = splitter.finish_tracked(|&id| at = Some(id), Err, |_| {});
            if eos {
                assert!(result.unwrap().unwrap().starts_cvs());
            } else {
                assert!(matches!(
                    result,
                    Err(VvcCodecError::InvalidPicture {
                        reason: "SPS identifier changed within a CLVS"
                    })
                ));
                assert_eq!(at, Some(8));
            }
        }
    }
}

#[test]
fn all_layers_share_sps_ids_until_an_entire_au_starts_a_cvs() {
    let stream = VvcAnnexB::decode_exact(GROUPED).unwrap();
    let units = stream.units();
    // Spare SPS 15 is never referenced by either layer. Use each layer's
    // parameter set to exercise both the high ID and distinct layer headers.
    let spare = |index: usize| edited(&units[index].nal, |v| v[0] |= 0xf0);
    let first = spare(3);
    let other = spare(8);
    assert_ne!(first.payload(), other.payload());
    let moved = VvcNalUnit::try_new(other.header(), first.payload().clone()).unwrap();
    assert_ne!(moved.header().nuh_layer_id, first.header().nuh_layer_id);
    for second_au in [false, true] {
        for (replacement, same) in [(&first, true), (&other, false), (&moved, false)] {
            let mut splitter = VvcAccessUnitSplitter::default();
            // POC 0 has two IDRs. At POC 1 keep the base-layer TRAIL
            // and issue an IDR only in the upper layer (PPS 1, 8-bit LSB).
            let (insertion, end) = if second_au { (16, 17) } else { (8, 13) };
            let mut original = None;
            for (i, n) in units[..end].iter().enumerate() {
                if i == 3 {
                    splitter.push(first.clone(), 30).unwrap();
                }
                if i == insertion {
                    splitter.push(replacement.clone(), 40).unwrap();
                }
                let n = if i == 16 {
                    edited(&units[11].nal, |payload| payload[1] = 1)
                } else {
                    n.nal.clone()
                };
                if let Some(au) = splitter.push(n, i).unwrap() {
                    assert!(second_au && au.starts_cvs());
                }
            }
            let result = splitter.finish_tracked(|&t| original = Some(t), Err, |_| {});
            if same {
                let au = result.unwrap().unwrap();
                assert_eq!(au.starts_cvs(), !second_au);
                assert_eq!(au.pictures.len(), 2);
                assert_eq!(au.pictures[0].clvss, !second_au);
                assert!(au.pictures[1].clvss);
            } else {
                assert!(matches!(
                    result,
                    Err(VvcCodecError::InvalidPicture {
                        reason: "conflicting SPS in one CVS"
                    })
                ));
                assert_eq!(original, Some(40));
            }
        }
    }
}

#[test]
fn eos_closes_its_pu_even_when_a_following_suffix_would_be_filtered() {
    use VvcNaluType::*;
    let nals = vtm();
    let mut header = VvcNaluHeader::new(SuffixApsNut);
    header.nuh_temporal_id_plus1 = VvcTemporalIdPlus1::try_from(2).unwrap();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut group = nals[..7].to_vec();
    group.extend([nal(EosNut, &[]), nal(RsvNvcl26, &[0x80])]);
    for suffix in [
        VvcNalUnit::try_new(header, nals[3].payload().clone()).unwrap(),
        nal(SuffixSeiNut, &[4, 2, 181, 1, 0x80]),
        nal(FdNut, &[0xff, 0x80]),
        nal(Unspec30, &[0x80]),
        nal(Unspec31, &[0x80]),
    ] {
        for (tag, n) in group.iter().enumerate() {
            assert!(splitter.push(n.clone(), tag).unwrap().is_none());
        }
        let mut at = None;
        let result = splitter.push_tracked(suffix, 9, |&t| at = Some(t), Err, |_| {});
        assert!(matches!(
            result,
            Err(VvcCodecError::InvalidPicture {
                reason: "NAL after end of sequence in the same PU"
            })
        ));
        assert_eq!(at, Some(9));
    }
    // The next PU may begin immediately after EOS. Multiple EOS and
    // a final EOB remain legal, even with a discarded NAL between them.
    group.extend([nal(EosNut, &[]), nal(EobNut, &[])]);
    for (tag, n) in group[..9].iter().enumerate() {
        splitter.push(n.clone(), tag).unwrap();
    }
    let mut lengths = Vec::new();
    for (tag, n) in group.into_iter().enumerate() {
        if let Some(au) = splitter.push(n, tag).unwrap() {
            lengths.push(au.units().len());
        }
    }
    assert_eq!(lengths, [9, 11]);
    assert!(splitter.has_ended());
    assert!(splitter.push(nal(EobNut, &[]), 11).is_err());
}

#[test]
fn discarded_headers_neither_hide_an_opi_nor_supply_its_refresh_picture() {
    use VvcNaluType::*;
    let source = vtm();
    let ignored = nal(RsvNvcl26, &[0x80]);
    let opi = nal(OpiNut, &[0x4a]);
    let mut units = vec![
        ignored.clone(),
        source[0].clone(),
        ignored.clone(),
        opi.clone(),
    ];
    units.extend_from_slice(&source[1..7]);
    let mut splitter = VvcAccessUnitSplitter::default();
    for (tag, n) in units.iter().enumerate() {
        assert!(splitter.push(n.clone(), tag).unwrap().is_none());
    }
    let mut header = source[5].header();
    header.nuh_reserved_zero_bit = true;
    let discarded_idr = VvcNalUnit::try_new(header, source[5].payload().clone()).unwrap();
    let first = splitter.push(source[7].clone(), 10).unwrap().unwrap();
    assert!(
        first
            .units()
            .iter()
            .map(|(n, tag)| (*tag, n))
            .eq(units.iter().enumerate())
    );
    for (tag, n) in [
        (11, ignored),
        (12, opi),
        (13, discarded_idr),
        (14, source[8].clone()),
    ] {
        assert!(splitter.push(n, tag).unwrap().is_none());
    }
    let mut at = None;
    let result = splitter.finish_tracked(|&t| at = Some(t), Err, |_| {});
    assert!(matches!(
        result,
        Err(VvcCodecError::InvalidPicture {
            reason: "OPI outside an IRAP or GDR picture"
        })
    ));
    assert_eq!(at, Some(12));
}

#[test]
fn physical_eob_commits_the_complete_au_and_rejects_every_trailing_nal() {
    let nals = vtm();
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, n) in nals[..7].iter().enumerate() {
        assert!(splitter.push(n.clone(), i).unwrap().is_none());
    }
    let au = splitter
        .push(nal(VvcNaluType::EobNut, &[]), 7)
        .unwrap()
        .unwrap();
    assert!(au.starts_cvs());
    assert_eq!(au.units().len(), 8);
    assert!(splitter.has_ended());
    for (i, n) in nals[..7].iter().enumerate() {
        let mut at = None;
        let error = splitter.push_tracked(n.clone(), i + 8, |&tag| at = Some(tag), Err, |_| {});
        assert!(matches!(
            error,
            Err(VvcCodecError::InvalidPicture {
                reason: "NAL after end of bitstream"
            })
        ));
        assert_eq!(at, Some(i + 8));
    }
    assert!(splitter.finish().unwrap().is_none());
}

#[test]
fn physical_au_checks_the_original_delimiter_and_non_vcl_headers_per_pu() {
    use VvcNaluType::*;
    let stream = VvcAnnexB::decode_exact(GROUPED).unwrap();
    let original: Vec<_> = stream.units()[..13].iter().map(|n| n.nal.clone()).collect();
    let check = |units: &[VvcNalUnit], expected: Option<(usize, &str)>| {
        let mut splitter = VvcAccessUnitSplitter::default();
        for (tag, n) in units.iter().enumerate() {
            assert!(splitter.push(n.clone(), tag).unwrap().is_none());
        }
        let mut at = None;
        let result = splitter.finish_tracked(|&tag| at = Some(tag), Err, |_| {});
        if let Some((pos, why)) = expected {
            assert!(matches!(result, Err(VvcCodecError::InvalidPicture {reason}) if reason == why));
            assert_eq!(at, Some(pos));
        } else {
            assert_eq!(result.unwrap().unwrap().pictures.len(), 2);
        }
    };
    check(
        &original[1..],
        Some((5, "multi-layer VPS refresh AU requires an AUD")),
    );
    let mut units = original.clone();
    units[0] = edited(&units[0], |p| p[0] ^= 0x80);
    units.insert(0, nal(RsvNvcl26, &[0x80]));
    check(&units, Some((1, "AUD refresh flag disagrees with AU")));

    // §7.4.2.2 requires the same NAL type across pictures of a refresh AU,
    // even when both VCL types would independently start an IDR picture.
    check(&original, None);
    for (first, second) in [(IdrNLp, IdrWRadl), (IdrWRadl, IdrNLp)] {
        let mut mixed = original.clone();
        let mut last = None;
        for (pos, nal) in mixed.iter_mut().enumerate() {
            let mut header = nal.header();
            if !header.nal_unit_type.is_vcl() {
                continue;
            }
            header.nal_unit_type = if header.nuh_layer_id.get() == 0 {
                first
            } else {
                last.get_or_insert(pos);
                second
            };
            *nal = VvcNalUnit::try_new(header, nal.payload().clone()).unwrap();
        }
        check(
            &mixed,
            Some((last.unwrap(), "different NAL types in a refresh AU")),
        );
    }

    let mut slices = two_slices();
    slices[4] =
        VvcNalUnit::try_new(VvcNaluHeader::new(TrailNut), slices[4].payload().clone()).unwrap();
    check(
        &slices,
        Some((4, "different VCL types in an unmixed picture")),
    );

    let fd = nal(FdNut, &[0xff, 0x80]);
    for (pos, layer) in [(8, 0), (13, 1)] {
        let mut units = original.clone();
        for target in [layer, layer ^ 1] {
            let mut h = fd.header();
            h.nuh_layer_id = VvcLayerId::try_from(target).unwrap();
            units.insert(pos, VvcNalUnit::try_new(h, fd.payload().clone()).unwrap());
            check(
                &units,
                (target != layer).then_some((pos, "PH or FD layer disagrees with picture")),
            );
            units.remove(pos);
        }
    }

    for pos in [0, 7, 12] {
        let mut units = original.clone();
        let n = &units[pos];
        let mut h = n.header();
        h.nuh_temporal_id_plus1 = VvcTemporalIdPlus1::try_from(2).unwrap();
        units[pos] = VvcNalUnit::try_new(h, n.payload().clone()).unwrap();
        check(&units, Some((pos, "non-VCL temporal ID disagrees with AU")));
    }
}

#[test]
fn filtered_radl_cannot_hide_a_parameter_set_below_its_temporal_id() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../tests/vvenc-b.vvc").as_slice()).unwrap();
    let units = stream.units();
    assert_eq!(units[3].nal.header().temporal_id(), 3);
    for param in [&units[0].nal, &units[1].nal, &vtm()[3]] {
        let mut splitter = VvcAccessUnitSplitter::default();
        for n in &units[..3] {
            splitter.push(n.nal.clone(), 0).unwrap();
        }
        splitter.push(param.clone(), 20).unwrap();
        assert!(splitter.push(units[3].nal.clone(), 3).unwrap().is_some());
        let mut at = None;
        let result = splitter.finish_tracked(|&t| at = Some(t), Err, |_| {});
        assert!(matches!(
            result,
            Err(VvcCodecError::InvalidPicture {
                reason: "non-VCL temporal ID disagrees with AU"
            })
        ));
        assert_eq!(at, Some(20));
    }
}

#[test]
fn physical_ols_failure_names_the_original_opi_at_aud_or_eof() {
    let mut bytes = include_bytes!("../../../tests/vtm-ols.vvc").to_vec();
    bytes[13] = 0xe5; // OLS 0 excludes the layer 3 VCL in this AU.
    let stream = VvcAnnexB::decode_exact(bytes.as_slice()).unwrap();
    for eof in [false, true] {
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, unit) in stream.units()[..15].iter().enumerate() {
            assert!(splitter.push(unit.nal.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        let track = |&tag: &usize| at = Some(tag);
        let result = if eof {
            splitter.finish_tracked(track, Err, |_| {})
        } else {
            splitter.push_tracked(stream.units()[15].nal.clone(), 15, track, Err, |_| {})
        };
        assert!(matches!(
            result,
            Err(VvcCodecError::InvalidPicture {
                reason: "CVS layer outside signalled OPI"
            })
        ));
        assert_eq!(at, Some(1));
    }
}

#[test]
fn a_deferred_ols_error_tracks_the_excluded_pu_and_distinguishes_two_cvs_failures() {
    let b = include_bytes!("../../../tests/vtm-ols.vvc");
    let mut first = b[..389].to_vec();
    first[13] = 0xe5; // OLS 0, one layer. A subsequent CVSS adds layer 3.
    let bytes = [first.as_slice(), &b[..7], &b[14..748]].concat();
    let stream = VvcAnnexB::decode_exact(Bytes::from(bytes)).unwrap();
    let input = stream.units();
    for another_cvs in [false, true] {
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, u) in input.iter().enumerate() {
            if let Some(au) = splitter.push(u.nal.clone(), i).unwrap() {
                assert_eq!(i, 9);
                assert_eq!(au.pending_opi_source(), None);
            }
        }
        let group = splitter
            .finish_before_tracked(&input[0].nal, |_| {}, Err)
            .unwrap()
            .unwrap();
        assert_eq!(group.pending_opi_source(), Some(&21));
        assert_eq!(input[21].nal.header().nuh_layer_id.get(), 3);
        if another_cvs {
            for (i, u) in input[9..].iter().enumerate() {
                assert!(
                    splitter
                        .push(u.nal.clone(), input.len() + i)
                        .unwrap()
                        .is_none()
                );
            }
        }
        let mut previous = false;
        let mut terminal = None;
        let result = splitter.finish_tracked(
            |_| {},
            |e| {
                assert!(matches!(
                    e,
                    VvcCodecError::InvalidPicture {
                        reason: "CVS layer outside signalled OPI"
                    }
                ));
                previous = true;
                Ok(())
            },
            |source| terminal = Some(source.copied()),
        );
        assert!(result.is_err());
        assert_eq!(previous, another_cvs);
        // With no buffered picture EOF has no tag of its own. Otherwise
        // it confirms the *new* CVS's separate layer-3 violation as well.
        assert_eq!(terminal, Some(another_cvs.then_some(input.len() + 12)));
        assert!(splitter.finish().unwrap().is_none());
    }
}

fn physical(data: impl Into<Bytes>) -> (VvcLayerSurvey, Vec<VvcPhysicalAccessUnit<usize>>) {
    let stream = VvcAnnexB::decode_exact(data.into()).unwrap();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut survey = VvcLayerSurvey::default();
    let mut units = Vec::new();
    for (i, record) in stream.units().iter().enumerate() {
        let nal = &record.nal;
        survey.observe(nal.header());
        if let Some(au) = splitter
            .push(nal.clone(), i)
            .unwrap_or_else(|e| panic!("physical NAL {i} {:?}: {e:?}", nal.header()))
        {
            units.push(au);
        }
    }
    units.extend(splitter.finish().unwrap());
    (survey, units)
}

#[test]
fn vps_layer_membership_is_per_cvs_and_timing_sei_removal_is_stream_wide() {
    const SEPARATE: &[u8] = include_bytes!("../../../tests/vtm-ols.vvc");
    let (survey, input) = physical([VTM, SEPARATE, ILRP].concat());
    assert_eq!(input.len(), 9);
    let mut selected = None;
    for (i, au) in input.into_iter().enumerate() {
        if au.starts_cvs() {
            let previous = selected.as_ref().map(VvcOlsSelection::operating_point);
            let plan = survey.select_ols(&au, None, previous).unwrap();
            assert_eq!(plan.operating_point().ols_index(), u16::from(i == 6));
            if i == 0 || i == 6 {
                // The same pictures in isolation would keep timing SEI.
                let (local, groups) = physical(if i == 0 { VTM } else { ILRP });
                let isolated = local.select_ols(&groups[0], None, None).unwrap();
                assert_ne!(plan.rewrite(), isolated.rewrite());
            }
            selected = Some(plan);
        }
        let layers: Vec<_> = selected
            .as_ref()
            .unwrap()
            .extract_au(au)
            .unwrap()
            .into_iter()
            .filter(|(n, _)| n.header().nal_unit_type.is_vcl())
            .map(|(n, _)| n.header().nuh_layer_id.get())
            .collect();
        assert_eq!(layers, if i < 6 { vec![0] } else { vec![0, 1] });
    }
}

fn grouped(
    data: &'static [u8],
    point: Option<VvcOperatingPoint>,
) -> Vec<VvcLayeredAccessUnit<VvcExtractionSource<usize>>> {
    let (survey, input) = physical(data);
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&input[0], point, None).unwrap() else {
        panic!("expected a grouped OLS")
    };
    let mut reader = plan.assembler().unwrap();
    let mut output = Vec::new();
    for physical in input {
        for (nal, tag) in plan.extract_au(physical).unwrap() {
            let i = *tag.original();
            if let Some(au) = reader
                .push(nal, tag)
                .unwrap_or_else(|e| panic!("projected NAL {i}: {e:?}"))
            {
                output.push(au);
            }
        }
    }
    output.extend(reader.finish().unwrap());
    output
}

#[test]
fn an_indexed_au_boundary_keeps_real_parameter_slots_and_validates_the_next_vcl() {
    let (survey, input) = physical(GROUPED);
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&input[0], None, None).unwrap() else {
        panic!()
    };
    let groups: Vec<_> = input
        .into_iter()
        .map(|au| plan.extract_au(au).unwrap())
        .collect();
    let mut reader = plan.assembler().unwrap();
    let mut history = Vec::new();
    for group in &groups {
        for (n, t) in group {
            assert!(reader.push(n.clone(), t.clone()).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        assert!(reader.finish_access_unit().unwrap().is_none());
        assert_eq!(au.units(), group);
        assert_eq!(au.operating_point(), plan.operating_point());
        history.push(au);
    }
    assert!(
        history[0]
            .units()
            .iter()
            .any(|(n, _)| n.header().nal_unit_type == VvcNaluType::OpiNut)
    );
    for pair in history.windows(2) {
        assert!(pair[1].follows(&pair[0].position()));
        for (prior, next) in pair[0].pictures().zip(pair[1].pictures()) {
            assert!(!next.config().aps().is_empty());
            assert_eq!(next.config().aps(), prior.config().aps());
            assert_eq!(next.poc(), prior.poc() + 1);
        }
    }
    assert!(reader.finish().unwrap().is_none());
    // EOF ended the history, so a non-CVSS cannot reuse the old SPS.
    assert!(
        groups[1]
            .iter()
            .any(|(n, t)| reader.push(n.clone(), t.clone()).is_err())
    );
    let mut reader = plan.assembler().unwrap();
    for (n, t) in &groups[0] {
        assert!(reader.push(n.clone(), t.clone()).unwrap().is_none());
    }
    reader.finish_access_unit().unwrap().unwrap();
    let (aud, t) = &groups[1][0];
    reader.push(aud.clone(), t.clone()).unwrap();
    assert!(reader.finish_access_unit().is_err());
    assert!(
        groups[1]
            .iter()
            .any(|(n, t)| reader.push(n.clone(), t.clone()).is_err())
    );
    for (n, t) in &groups[0] {
        assert!(reader.push(n.clone(), t.clone()).unwrap().is_none());
    }
    assert!(
        !reader
            .finish_access_unit()
            .unwrap()
            .unwrap()
            .follows(&history[0].position())
    );

    // An external boundary cannot turn the next layer of this very AU
    // into the start of a different AU with the same POC.
    let mut reader = plan.assembler().unwrap();
    let mut pus = history[0].pictures();
    for (n, t) in pus.next().unwrap().units() {
        assert!(reader.push(n.clone(), t.clone()).unwrap().is_none());
    }
    reader.finish_access_unit().unwrap().unwrap();
    assert!(pus.next().unwrap().units().iter().any(|(n, t)| matches!(
        reader.push(n.clone(), t.clone()),
        Err(VvcCodecError::InvalidPicture {
            reason: "delimiter inside a physical AU"
        })
    )));
}

#[test]
fn a_delimited_au_can_defer_an_inherited_opi_until_the_true_end() {
    let b = include_bytes!("../../../tests/vtm-ols.vvc");
    let mut first = b[..389].to_vec();
    first[13] = 0xe5; // The first OPI selects only layer 0.
    let bytes = [first.as_slice(), &b[..7], &b[14..748]].concat();
    let stream = VvcAnnexB::decode_exact(Bytes::from(bytes)).unwrap();
    let mut splitter = VvcAccessUnitSplitter::default();
    let input = stream.units();
    for (i, n) in input.iter().enumerate() {
        if i == 9 {
            let au = splitter
                .finish_access_unit_tracked(|_| {}, Err)
                .unwrap()
                .unwrap();
            assert_eq!(au.pending_opi_source(), None);
        }
        assert!(splitter.push(n.nal.clone(), i).unwrap().is_none());
    }
    let au = splitter
        .finish_access_unit_tracked(|_| {}, Err)
        .unwrap()
        .unwrap();
    assert_eq!(au.pending_opi_source(), Some(&21));
    assert!(matches!(
        splitter.finish(),
        Err(VvcCodecError::InvalidPicture {
            reason: "CVS layer outside signalled OPI"
        })
    ));
}

#[test]
fn vtm_independent_group_keeps_both_output_layers() {
    let output = grouped(GROUPED, None);
    assert_eq!(output.len(), 3);
    for (i, au) in output.iter().enumerate() {
        assert_eq!(au.starts_cvs(), i == 0);
        assert_eq!(au.pictures().len(), 2);
        for (j, pu) in au.pictures().enumerate() {
            assert!(pu.is_independent_layer() && pu.is_output_layer());
            assert_eq!(pu.layer_id().get() as usize, j);
            assert_eq!(pu.starts_clvs(), i == 0);
            assert_eq!(pu.poc(), i as i32);
            assert_eq!(pu.units(), &au.units()[pu.unit_range()]);
        }
    }
}

#[test]
fn a_cvss_requires_an_irap_or_gdr_au_in_addition_to_individual_layer_starts() {
    use VvcNaluType::{AudNut, GdrNut};
    let stream = VvcAnnexB::decode_exact(GROUPED).unwrap();
    for gdr in [[false, false], [true, true], [true, false], [false, true]] {
        let mixed = gdr[0] != gdr[1];
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, record) in stream.units()[..13].iter().enumerate() {
            let mut n = record.nal.clone();
            let mut h = n.header();
            if h.nal_unit_type.is_vcl() && gdr[usize::from(h.nuh_layer_id.get())] {
                // Only the PH order prefix is needed here. The bit after
                // the eight-bit POC in each VTM header is 1, i.e. ue(0)
                // for recovery_poc_cnt once ph_gdr_pic_flag is set.
                h.nal_unit_type = GdrNut;
                let mut payload = n.payload().to_vec();
                payload[0] |= 0x10;
                n = VvcNalUnit::try_new(h, payload.into()).unwrap();
            } else if i == 0 && mixed {
                n = nal(AudNut, &[0x08]);
            }
            assert!(splitter.push(n, i).unwrap().is_none());
        }
        if mixed {
            assert!(matches!(
                splitter.finish(),
                Err(VvcCodecError::InvalidPicture {
                    reason: "missing initial CVSS AU"
                })
            ));
        } else {
            let au = splitter.finish().unwrap().unwrap();
            assert!(au.starts_cvs());
            assert!(au.pictures.iter().all(|pu| pu.clvss && pu.immediate));
        }
    }
}

#[test]
fn eos_targets_its_header_layer_and_only_future_aus_of_its_dependents() {
    let split = |data: &'static [u8],
                 after: usize,
                 layer: u8,
                 next: &[usize]|
     -> VvcCodecResult<Vec<bool>> {
        let stream = VvcAnnexB::decode_exact(Bytes::from_static(data))?;
        let mut splitter = VvcAccessUnitSplitter::default();
        let mut header = VvcNaluHeader::new(VvcNaluType::EosNut);
        header.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
        let mut starts = Vec::new();
        for i in (0..13).chain(next.iter().copied()) {
            let n = stream.units()[i].nal.clone();
            if let Some(au) = splitter.push(n, ())? {
                starts.push(au.starts_cvs());
            }
            if i == after {
                let eos = VvcNalUnit::try_new(header, Bytes::new())?;
                assert!(splitter.push(eos, ())?.is_none());
            }
        }
        if let Some(au) = splitter.finish()? {
            starts.push(au.starts_cvs());
        }
        Ok(starts)
    };
    // After either PU the EOS belongs to layer 0. A later layer 1
    // picture can continue without a refresh only in the independent OLS.
    for after in [7, 12] {
        let next = &[13, 16, 17];
        assert_eq!(split(GROUPED, after, 0, next).unwrap(), [true, false]);
        assert!(matches!(
            split(ILRP, after, 0, next),
            Err(VvcCodecError::InvalidPicture {
                reason: "dependent layer did not restart after EOS"
            })
        ));
        assert_eq!(split(ILRP, after, 0, &[]).unwrap(), [true]);
    }
    assert!(matches!(
        split(ILRP, 12, 2, &[]),
        Err(VvcCodecError::InvalidPicture {
            reason: "EOS layer absent from CVS"
        })
    ));
    assert!(split(GROUPED, 12, 0, &[13, 14, 15]).is_err());
}

#[test]
fn vtm_dependent_b_slice_in_idr_references_same_au_base_layer() {
    let output = grouped(ILRP, None);
    assert_eq!(output.len(), 3);
    for (i, au) in output.iter().enumerate() {
        assert_eq!(au.dpb_parameters().dpb_max_dec_pic_buffering_minus1, 15);
        if i != 0 {
            assert!(au.follows(&output[i - 1].position()));
        }
        let mut pictures = au.pictures();
        let base = pictures.next().unwrap();
        let enhanced = pictures.next().unwrap();
        assert!(base.is_independent_layer() && !base.is_output_layer());
        assert!(!enhanced.is_independent_layer() && enhanced.is_output_layer());
        assert_eq!(base.poc(), i as i32);
        assert_eq!(enhanced.poc(), base.poc());
        let config = enhanced.config();
        let sets = || {
            config
                .vps()
                .into_iter()
                .chain([config.sps(), config.pps()])
                .chain(config.aps())
        };
        assert_eq!(
            VvcConfig::try_from_active_parameter_sets_in_layer(sets(), enhanced.layer_id())
                .unwrap(),
            *config
        );
        assert!(VvcConfig::try_from_active_parameter_sets(sets()).is_err());
        assert!(
            VvcConfig::try_from_active_parameter_sets_in_layer(sets(), base.layer_id()).is_err()
        );
        let slice = &enhanced.slices()[0];
        assert_eq!(slice.slice_type(), VvcSliceType::B);
        assert_eq!(slice.active_counts(), [1, 1]);
        let selected = slice.reference_lists(enhanced.picture_header())[0]
            .selected(enhanced.config().sequence(), 0)
            .unwrap();
        assert_eq!(selected.entries[0].ilrp_idx, Some(0));
        assert_eq!(
            enhanced.direct_reference(0).unwrap().layer_id,
            base.layer_id()
        );
        assert!(enhanced.direct_reference(1).is_none());
    }
}

#[test]
fn layer_parameters_can_be_supplied_out_of_band_without_fake_origins() {
    let (survey, input) = physical(ILRP);
    let selection = survey.select_ols(&input[0], None, None).unwrap();
    let transformed = selection
        .extract_au(input.into_iter().next().unwrap())
        .unwrap();
    let (sets, picture): (Vec<_>, Vec<_>) = transformed
        .into_iter()
        .partition(|(nal, _)| selection.includes_parameter(nal.header()));
    let VvcOlsSelection::Layered(plan) = selection else {
        panic!()
    };
    let mut reader = VvcLayeredAccessUnitAssembler::try_with_parameter_sets(
        plan.clone(),
        sets.iter().map(|(nal, _)| nal),
    )
    .unwrap();
    for (nal, source) in picture {
        assert!(reader.push(nal, source).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    assert_eq!(au.pictures().len(), 2);
    assert!(
        au.units()
            .iter()
            .all(|(nal, _)| !nal.header().nal_unit_type.is_parameter_set())
    );
    assert!(
        VvcLayeredAccessUnitAssembler::<()>::try_with_parameter_sets(plan, [&au.units()[0].0])
            .is_err()
    );
}

#[test]
fn vtm_ilrp_fields_point_to_the_original_header_and_reject_unknown_direct_layers() {
    let output = grouped(ILRP, None);
    let pu = output[0].pictures().nth(1).unwrap();
    let ctx = VvcNalContext::Picture {
        config: pu.config(),
        picture_header: None,
    };
    // VTM 24 D_HEADER, first enhancement IDR at bytes [451,504).
    // L0 and L1 each contain a single inter_layer_ref_pic_flag and ue(0).
    let bytes = Bytes::from_static(&ILRP[451..504]);
    let trace = VvcInspectedNal::inspect_bytes_with(bytes.clone(), ctx);
    let plain =
        VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(bytes.clone()), ctx).unwrap();
    assert_eq!(trace.parsed.unwrap(), plain);
    assert_coverage(&trace.tree, bytes.len());
    for (list, offset) in [(0, 1), (1, 6)] {
        let prefix = format!("ref_pic_lists[{list}].ref_pic_list_struct.reference[0]");
        let flag = trace
            .tree
            .find_by_path(&format!("{prefix}.inter_layer_ref_pic_flag"))
            .unwrap();
        assert_eq!(flag.value, SyntaxValue::Bool(true));
        assert_eq!(flag.span.start, BitPos::new(6, offset));
        let field = trace
            .tree
            .find_by_path(&format!("{prefix}.ilrp_idx"))
            .unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(0));
        assert_eq!(field.span.start, BitPos::new(6, offset + 1));
        assert_eq!(
            trace.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
    }
    let mut corrupt = bytes.to_vec();
    assert_eq!(corrupt[6], 0x6b);
    corrupt[6] = 0x53; // L0 ilrp_idx = ue(1), only direct layer index 0 exists
    let bad = Bytes::from(corrupt);
    let mut reader = ByteReader::from_bytes(bad.clone());
    let plain = VvcInspectedNal::decode_wire_with(&mut reader, ctx).unwrap_err();
    let (trace, rest) = VvcInspectedNal::inspect_prefix_with(bad, ctx);
    assert_eq!(reader.remaining(), rest.len());
    assert_eq!(trace.parsed.unwrap_err().to_string(), plain.to_string());
    let field = trace
        .tree
        .find_by_path("ref_pic_lists[0].ref_pic_list_struct.reference[0].ilrp_idx")
        .unwrap();
    assert_eq!(field.span.start, BitPos::new(6, 2));
    assert_eq!(field.status, NodeStatus::Invalid);
    assert!(trace.tree.diagnostics.iter().any(|d| d.node_id == field.id));
}

#[test]
fn a_late_ilrp_error_preserves_the_failing_source_instead_of_the_delimiter() {
    for flush in [true, false] {
        let (survey, input) = physical(ILRP);
        let VvcOlsSelection::Layered(plan) = survey.select_ols(&input[0], None, None).unwrap()
        else {
            panic!()
        };
        let mut assembler = plan.assembler().unwrap();
        let mut groups = input.into_iter();
        for (mut nal, tag) in plan.extract_au(groups.next().unwrap()).unwrap() {
            if *tag.original() == 11 {
                nal = edited(&nal, |payload| payload[4] = 0x53);
            }
            assert!(assembler.push(nal, tag).unwrap().is_none());
        }
        let mut at = None;
        let locate = |tag: &VvcExtractionSource<usize>| at = Some(*tag.original());
        let result = if flush {
            assembler.finish_tracked(locate)
        } else {
            let (aud, tag) = plan.extract_au(groups.next().unwrap()).unwrap().remove(0);
            assert_eq!(*tag.original(), 13);
            assembler.push_tracked(aud, tag, locate)
        };
        assert!(result.is_err());
        assert_eq!(at, Some(11));
        assert!(assembler.finish().unwrap().is_none());
    }
}

#[test]
fn vtm_spatial_substream_uses_actual_layer_temporal_limits() {
    let (survey, input) = physical(SPATIAL);
    assert!(
        survey
            .select_ols(
                &input[0],
                Some(VvcOperatingPoint::try_new(1, 1).unwrap()),
                None
            )
            .is_err()
    );
    for (tid, n) in [(0, 1), (2, 2), (3, 3), (4, 5)] {
        let point = VvcOperatingPoint::try_new(1, tid).unwrap();
        let output = grouped(SPATIAL, Some(point));
        assert_eq!(output.len(), n);
        for (i, au) in output.iter().enumerate() {
            assert_eq!(au.operating_point(), point);
            assert_eq!(au.pictures().len(), if i < 2 { 2 } else { 1 });
            for pu in au.pictures() {
                let width = if pu.is_output_layer() { 96 } else { 64 };
                assert_eq!((pu.config().width(), pu.config().height()), (width, width));
                assert_eq!(pu.poc(), [0, 4, 2, 1, 3][i]);
                assert_eq!(pu.temporal_id(), [0, 2, 3, 4, 4][i]);
            }
        }
    }
}
