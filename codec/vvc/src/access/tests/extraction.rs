//! Two independent copies of the VTM 24 reference pictures. FFmpeg
//! trace_headers verifies the VPS and both sets of parameter references.
//! Decoding each set under layer ID 0 produces identical raw 10-bit samples.
use super::*;
use crate::VvcNaluType::*;
use wire_codec::WireEncode;

fn two_layer_vps() -> VvcNalUnit {
    // VPS 1, layer IDs 0 and 3, one OLS per layer, shared Main 10 PTL.
    nal(VpsNut, &[0x10, 0x44, 0, 0xe0, 0, 2, 0x33, 0x80, 0, 0x40])
}

fn second_layer(index: usize, source: &VvcNalUnit) -> VvcNalUnit {
    // Distinct SPS/PPS IDs 1, LMCS ID 1, ALF ID 6. Expanding each PH
    // pps_id from ue(0) to ue(1) uses two former byte_alignment() zeros.
    // The original byte-aligned CABAC payload and DPH are left intact.
    let prefix: &[u8] = match index {
        1 => &[0x11],
        2 => &[4, 0x40],
        3 => &[0x21],
        4 => &[6],
        5 => &[0xc2, 0, 0xb5, 0x38, 6, 0xf8],
        8 => &[0x92, 1, 0xb4, 0x52, 0x81, 0xbc],
        11 => &[0x92, 2, 0xb4, 0x52, 0x92, 0x4f],
        _ => &[],
    };
    let mut bytes = source.payload().to_vec();
    bytes[..prefix.len()].copy_from_slice(prefix);
    let mut header = source.header();
    header.nuh_layer_id = VvcLayerId::try_from(3).unwrap();
    VvcNalUnit::try_new(header, bytes.into()).unwrap()
}

type Au = Vec<(VvcNalUnit, usize)>;

fn input() -> Vec<Au> {
    let mut base = vtm();
    base[1] = linked_sps(&base[1], false);
    let mut index = 0;
    [0..7, 7..10, 10..13]
        .into_iter()
        .map(|range| {
            let mut units = vec![base[range.start].clone()];
            if range.start == 0 {
                units.push(nal(OpiNut, &[0x4a])); // Htid = 0, OLS not signalled
                units.push(two_layer_vps());
            }
            let pictures = range.start + 1..range.end;
            units.extend(base[pictures.clone()].iter().cloned());
            units.extend(pictures.map(|i| second_layer(i, &base[i])));
            units
                .into_iter()
                .map(|nal| {
                    let tag = index;
                    index += 1;
                    (nal, tag)
                })
                .collect()
        })
        .collect()
}

fn plan(input: &[Au], index: u16) -> VvcIndependentSubBitstream {
    VvcIndependentSubBitstream::try_new(
        &two_layer_vps(),
        VvcOperatingPoint::try_new(index, 0).unwrap(),
        input.iter().flatten().map(|(n, _)| n.header()),
    )
    .unwrap()
}

#[test]
fn shared_annex_b_vector_is_reproducible_from_the_original_vtm_pictures() {
    let source = input();
    let mut bytes = Vec::new();
    for (nal, _) in source.into_iter().flatten() {
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend(nal.encode_to_vec().unwrap());
    }
    assert_eq!(&bytes[..], include_bytes!("../../../tests/vtm-ols.vvc"));
}

fn assemble(index: u16) -> Vec<VvcAccessUnit<VvcExtractionSource<usize>>> {
    let input = input();
    let plan = plan(&input, index);
    let mut parser = plan.assembler().unwrap();
    let mut output = Vec::new();
    for au in input {
        for (nal, source) in plan.extract_au(au).unwrap() {
            output.extend(parser.push(nal, source).unwrap());
        }
    }
    output.extend(parser.finish().unwrap());
    output
}

#[test]
fn two_independent_olss_keep_distinct_ids_physical_tags_and_output_order() {
    for (index, layer, tags) in [
        (
            0,
            0,
            vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 15, 16, 17, 20, 21, 22],
        ),
        (
            1,
            3,
            vec![0, 1, 2, 9, 10, 11, 12, 13, 14, 15, 18, 19, 20, 23, 24],
        ),
    ] {
        let original: Vec<_> = input().into_iter().flatten().collect();
        let out = assemble(index);
        assert_eq!(out.len(), 3);
        let mut order = crate::output::VvcOutputOrder::default();
        for (i, au) in out.iter().enumerate() {
            assert_eq!(au.layer_id().get(), layer);
            assert_eq!(
                au.operating_point(),
                VvcOperatingPoint::try_new(index, 0).unwrap()
            );
            assert_eq!(au.config().sps().parameter_set_id(), Some(index as u8));
            assert_eq!(au.config().pps().parameter_set_id(), Some(index as u8));
            assert_eq!(order.observe(au, i).unwrap().poc, i as i32);
        }
        let kept = out
            .iter()
            .flat_map(VvcAccessUnit::units)
            .map(|(nal, tag)| {
                match *tag {
                    VvcExtractionSource::Original(i) => assert_eq!(nal, &original[i].0),
                    VvcExtractionSource::Promoted(..) => panic!("no SEI promotion in this AU"),
                    VvcExtractionSource::Rewritten(i) => {
                        assert_eq!(i, 1);
                        assert_eq!(nal.header().nal_unit_type, OpiNut);
                        let bytes: &[u8] = if index == 0 { &[0xe5] } else { &[0xd1, 0x40] };
                        assert_eq!(nal.payload().as_ref(), bytes);
                        let encoded = nal.encode_to_bytes().unwrap();
                        let trace = VvcNalUnit::inspect_bytes(encoded.clone());
                        assert_eq!(trace.parsed.unwrap(), *nal);
                        assert_coverage(&trace.tree, encoded.len());
                    }
                }
                *tag.original()
            })
            .collect::<Vec<_>>();
        assert_eq!(kept, tags);
    }
}

#[cfg(feature = "decode")]
#[test]
fn nonzero_layer_and_base_layer_match_independent_ffmpeg_samples_and_vtm_dph() {
    use crate::decode::{Decoder, HashCheck, HashMethod};
    use sha2::{Digest, Sha256};
    for index in [0, 1] {
        let mut decoder = Decoder::default();
        let mut hash = Sha256::new();
        for (i, au) in assemble(index).iter().enumerate() {
            let picture = decoder.decode(au).unwrap().unwrap();
            assert_eq!(picture.poc(), i as i32);
            assert!(picture.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
            for plane in 0..3 {
                for sample in picture.rows(plane).flatten() {
                    hash.update(sample.to_le_bytes());
                }
            }
        }
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "4c6b867b466d668946f6f3d57544be145afb9ea1c8596eed7d3e12b33b262c4a"
        );
    }
}

#[test]
fn operating_points_use_external_then_opi_then_vps_and_keep_only_valid_history() {
    let first = assemble(1)[0].clone().into_nals();
    let mut no_opi = first.clone();
    no_opi.remove(1);
    // Default OLS 0 contains only layer 0. No implicit "first matching layer".
    assert!(VvcAccessUnit::try_new(None, no_opi.clone()).is_err());
    assert!(VvcAccessUnit::try_new(None, first[1..].to_vec()).is_err()); // missing AUD
    let mut reader = VvcAccessUnitAssembler::default();
    let read = |reader: &mut VvcAccessUnitAssembler, units: &[VvcNalUnit]| {
        for n in units {
            assert!(reader.push(n.clone(), ())?.is_none());
        }
        reader.finish()
    };
    let point = VvcOperatingPoint::try_new(1, 0).unwrap();
    for units in [&first, &no_opi] {
        let au = read(&mut reader, units).unwrap().unwrap();
        assert_eq!(au.operating_point(), point);
    }
    let mut external = VvcAccessUnitAssembler::default().with_operating_point(point);
    for _ in 0..2 {
        assert_eq!(
            read(&mut external, &no_opi)
                .unwrap()
                .unwrap()
                .operating_point(),
            point
        );
        external.reset();
    }
    let mut unknown = first.clone();
    unknown[1] = nal(OpiNut, &[0x9a]); // OLS index 2
    assert!(read(&mut external, &unknown).is_err());
    assert!(read(&mut external, &no_opi).unwrap().is_some());
    // An external Htid selects the decoded temporal range. OPI zero still
    // constrains the input pictures independently of this external choice.
    let mut base = vtm();
    base.insert(1, nal(OpiNut, &[0x42]));
    let mut reader = VvcAccessUnitAssembler::default()
        .with_operating_point(VvcOperatingPoint::try_new(0, 0).unwrap());
    assert!(read(&mut reader, &base[..8]).unwrap().is_some());
    assert!(read(&mut reader, &base[8..11]).is_err());
    let mut bad = vtm();
    bad.insert(8, nal(OpiNut, &[0x4a]));
    assert!(read(&mut reader, &bad[..7]).unwrap().is_some());
    assert!(read(&mut reader, &bad[7..11]).is_err()); // TRAIL
}

#[test]
fn stream_limits_bind_only_declared_dimensions_and_preserve_opi_zero() {
    let read = |reader: &mut VvcAccessUnitAssembler, units: &[VvcNalUnit]| {
        for n in units {
            assert!(reader.push(n.clone(), ())?.is_none());
        }
        reader.finish()
    };
    for (ols, tid) in [(Some(257), None), (None, Some(7))] {
        assert!(
            VvcAccessUnitAssembler::<()>::default()
                .with_operating_limits(ols, tid)
                .is_err()
        );
    }

    let first = assemble(1)[0].clone().into_nals();
    let mut no_opi = first.clone();
    no_opi.remove(1);
    let mut reader = VvcAccessUnitAssembler::default()
        .with_operating_limits(None, Some(6))
        .unwrap();
    assert!(read(&mut reader, &no_opi).is_err()); // default OLS 0
    let point = read(&mut reader, &first)
        .unwrap()
        .unwrap()
        .operating_point();
    assert_eq!(point, VvcOperatingPoint::try_new(1, 0).unwrap());
    let mut reader = VvcAccessUnitAssembler::default()
        .with_operating_limits(Some(1), None)
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            read(&mut reader, &no_opi)
                .unwrap()
                .unwrap()
                .operating_point(),
            point
        );
        reader.reset();
    }

    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../tests/vvenc-b.vvc")[..]).unwrap();
    let mut base: Vec<_> = stream.units()[..3].iter().map(|u| u.nal.clone()).collect();
    let mut reader = VvcAccessUnitAssembler::default()
        .with_operating_limits(None, Some(3))
        .unwrap();
    assert_eq!(
        read(&mut reader, &base)
            .unwrap()
            .unwrap()
            .operating_point()
            .highest_tid(),
        3
    );
    base.insert(0, nal(OpiNut, &[0x6a])); // htid_plus1 = 5 exceeds 3 + 1
    assert!(read(&mut reader, &base).is_err());
    base[0] = nal(OpiNut, &[0x52]); // narrower htid_plus1 = 2
    assert_eq!(
        read(&mut reader, &base)
            .unwrap()
            .unwrap()
            .operating_point()
            .highest_tid(),
        1
    );

    let mut base = vtm();
    base.insert(1, nal(OpiNut, &[0x42]));
    let au = read(&mut reader, &base[..8]).unwrap().unwrap();
    assert_eq!(au.operating_point().htid_plus1(), 0);
    assert!(read(&mut reader, &base[8..11]).is_err());
}

#[test]
fn late_opi_replaces_an_inherited_limit_for_the_whole_cvs_but_not_the_decode_target() {
    // VVenC CRA sequence. With external Htid 4, VTM 24 -t 4 decodes
    // both OPI placements to POCs 15, 31, 7, 15, 31 in display order.
    let d = include_bytes!("../../../tests/vvenc-cra.vvc");
    let low = &[0, 0, 0, 1, 0, 0x61, 0x4a][..]; // Htid 0
    let high = &[0, 0, 0, 1, 0, 0x61, 0x6a][..]; // Htid 4
    let cra = &d[2540..3083];
    let eob = &[0, 0, 0, 1, 0, 0xb1][..];
    let read = |parts: &[&[u8]], external| -> VvcCodecResult<Vec<u8>> {
        let input = VvcAnnexB::decode_exact(Bytes::from(parts.concat()))?;
        let mut reader = VvcAccessUnitAssembler::default();
        if external {
            reader = reader.with_operating_point(VvcOperatingPoint::try_new(0, 4)?);
        }
        let mut points = Vec::new();
        for (i, u) in input.units().iter().enumerate() {
            if let Some(au) = reader.push(u.nal.clone(), i)? {
                points.push(au.operating_point().highest_tid());
            }
        }
        if let Some(au) = reader.finish()? {
            points.push(au.operating_point().highest_tid());
        }
        Ok(points)
    };
    let split = |parts: &[&[u8]]| -> VvcCodecResult<usize> {
        let input = VvcAnnexB::decode_exact(Bytes::from(parts.concat()))?;
        let mut reader = VvcAccessUnitSplitter::default();
        let mut count = 0;
        for (i, u) in input.units().iter().enumerate() {
            count += usize::from(reader.push(u.nal.clone(), i)?.is_some());
        }
        Ok(count + usize::from(reader.finish()?.is_some()))
    };
    let first = &d[..480];
    let second = &d[..761];
    for end in [eob, &[]] {
        for parts in [
            [first, low, cra, second, high, cra, end],
            [first, low, cra, high, second, cra, end],
        ] {
            assert_eq!(read(&parts, true).unwrap(), [4; 5]);
            assert_eq!(split(&parts).unwrap(), 5);
        }
        assert!(read(&[first, low, cra, second, end], true).is_err());
        assert!(read(&[first, low, cra, second, low, cra, end], true).is_err());
        assert!(split(&[first, low, cra, second, end]).is_err());
        assert!(split(&[first, low, cra, second, low, cra, end]).is_err());
    }
    assert!(read(&[first, low, cra, second, high, first], true).is_err());
    assert!(split(&[first, low, cra, second, high, first]).is_err());
    assert_eq!(read(&[first, low, cra, first], false).unwrap(), [4; 3]);
}

#[test]
fn tracked_boundaries_keep_the_next_idr_and_report_only_terminal_opi_sources() {
    let no_sps = |_: &usize| panic!("no SPS redefinition");
    let d = include_bytes!("../../../tests/vvenc-cra.vvc");
    let low = &[0, 0, 0, 1, 0, 0x61, 0x4a][..];
    let input = [&d[..480], low, &d[2540..3083], &d[..761]].concat();
    let following = input.len();
    let stream = VvcAnnexB::decode_exact(Bytes::from(input)).unwrap();
    let idr = &stream.units()[..3];
    let radl = stream.units().last().unwrap();
    assert_eq!(radl.nal.header().nal_unit_type, RadlNut);
    let mut buffered = VvcAccessUnitAssembler::default();
    for unit in stream.units() {
        buffered.push(unit.nal.clone(), unit.packet.start).unwrap();
    }
    // The buffered RADL is the first picture violating the inherited
    // Htid 0. EOS, EOB and physical EOF must not become its source.
    for end in [None, Some(EosNut), Some(EobNut)] {
        let mut reader = buffered.clone();
        let mut source = None;
        let terminal = |tag: Option<&usize>| source = tag.copied();
        let result = if let Some(kind) = end {
            reader.push(nal(kind, &[]), following).unwrap();
            reader.finish_before_tracked(&idr[0].nal, no_sps, Err, terminal)
        } else {
            reader.finish_tracked(no_sps, Err, terminal)
        };
        assert!(result.is_err());
        assert_eq!(source, Some(radl.packet.start));
        assert!(reader.finish().unwrap().is_none());
    }

    let mut pending = buffered;
    let unit = pending.finish_before(&idr[0].nal).unwrap().unwrap();
    assert!(pending.has_pending_opi_conflict());
    assert_eq!(unit.units()[0].1, radl.packet.start);
    let mut no_buffer = pending.clone();
    let mut called = false;
    assert!(
        no_buffer
            .finish_tracked(no_sps, Err, |tag| {
                assert!(tag.is_none());
                called = true;
            })
            .is_err()
    );
    assert!(called);
    for unit in idr {
        assert!(
            pending
                .push(unit.nal.clone(), following + unit.packet.start)
                .unwrap()
                .is_none()
        );
    }
    assert!(pending.clone().finish().is_err());
    assert!(pending.clone().finish_before(&radl.nal).is_err());
    assert!(
        pending
            .clone()
            .push(radl.nal.clone(), following + 480)
            .is_err()
    );
    for eof in [false, true] {
        let mut reader = pending.clone();
        let mut reported = false;
        let previous = |_| {
            reported = true;
            Ok(())
        };
        let idr = if eof {
            reader.finish_tracked(no_sps, previous, |_| panic!("previous CVS only"))
        } else {
            reader
                .finish_before_tracked(&radl.nal, no_sps, previous, |_| panic!("previous CVS only"))
        };
        let idr = idr.unwrap().unwrap();
        assert_eq!(idr.random_access(), VvcRandomAccess::Idr);
        assert_eq!(idr.units()[0].1, following);
        assert!(reported);
        assert!(!reader.has_pending_opi_conflict());
    }
    let mut incomplete = VvcAccessUnitAssembler::default();
    incomplete.push(idr[0].nal.clone(), ()).unwrap();
    assert!(
        incomplete
            .finish_tracked(
                |_| panic!("no SPS redefinition"),
                Err,
                |_| panic!("missing picture")
            )
            .is_err()
    );
}

#[test]
fn a_late_ols_replaces_only_its_own_inherited_field() {
    // Both IDRs use POC 0. Descending layer IDs delimit distinct AUs.
    let first = assemble(1)[0].clone().into_nals();
    let mut next = assemble(0)[0].clone().into_nals();
    let mut late = next.clone();
    next.remove(1); // the layer-0 IDR does not carry an OPI
    // Keep the PH and use a non-CVSS CRA for the physical splitter.
    // Only physical AU grouping and OPI membership are under test here.
    let slice = late
        .iter_mut()
        .find(|n| n.header().nal_unit_type.is_vcl())
        .unwrap();
    let mut header = slice.header();
    header.nal_unit_type = CraNut;
    *slice = VvcNalUnit::try_new(header, slice.payload().clone()).unwrap();
    let split = |end: &[VvcNalUnit]| -> VvcCodecResult<usize> {
        let mut reader = VvcAccessUnitSplitter::default();
        let mut count = 0;
        for nal in first.iter().chain(&next).chain(end) {
            count += usize::from(reader.push(nal.clone(), ())?.is_some());
        }
        Ok(count + usize::from(reader.finish()?.is_some()))
    };
    assert!(split(&[]).is_err());
    assert_eq!(split(&late).unwrap(), 3);
    late[1] = nal(OpiNut, &[0x4a]); // TID only; inherited OLS 1 still excludes layer 0
    assert!(split(&late).is_err());
    late[1] = first[1].clone(); // an explicit repetition cannot clear the conflict
    assert!(split(&late).is_err());
}

#[test]
fn opi_maximum_index_and_empty_selection_are_checked_at_their_source_bits() {
    let legal = &[0, 0x61, 0xc0, 0x20, 0x25];
    let trace = VvcNalUnit::inspect_slice(legal);
    let nal = trace.parsed.unwrap();
    assert!(matches!(nal.syntax(), VvcSyntax::Opi(o) if o.opi_ols_idx == Some(256)));
    assert_coverage(&trace.tree, legal.len());
    assert!(VvcOperatingPoint::try_new(256, 6).is_ok());
    assert!(VvcOperatingPoint::try_new(257, 6).is_err());
    assert!(VvcOperatingPoint::try_new(0, 7).is_err());
    for (bytes, field, end) in [
        (
            &[0, 0x61, 0xc0, 0x20, 0x45][..],
            "opi_ols_idx",
            BitPos::new(4, 3),
        ),
        (
            &[0, 0x61, 0x10][..],
            "opi_extension_flag",
            BitPos::new(2, 3),
        ),
    ] {
        let report = VvcNalUnit::inspect_slice(bytes);
        let err = VvcNalUnit::decode_exact(bytes).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
        let node = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == field)
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!((node.span.start, node.span.end), (BitPos::new(2, 2), end));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        assert!(report.tree.diagnostics.iter().any(|d| d.node_id == node.id));
    }
}

#[test]
fn opi_rewrite_keeps_future_extension_bits_and_repositions_escapes() {
    let mut input = input();
    let plan = plan(&input, 1);
    input[0][1].0 = nal(OpiNut, &[0x4e, 0, 0, 3, 0, 0, 3, 0, 5]);
    let selected = plan.extract_au(input.remove(0)).unwrap();
    let (nal, source) = &selected[1];
    assert_eq!(source, &VvcExtractionSource::Rewritten(1));
    assert_eq!(&nal.payload()[..], &[0xd1, 0xc0, 0, 0, 3, 0, 0, 3, 0, 0xa0]);
    let bytes = nal.encode_to_bytes().unwrap();
    let report = VvcNalUnit::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), *nal);
    assert_eq!(report.tree.ebsp_escapes, [6, 9]);
    assert_coverage(&report.tree, bytes.len());
}

#[test]
fn extraction_preserves_remaining_parameters_and_changes_aud_only_for_refresh() {
    let input = input();
    let first = &input[0];
    let selected = plan(&input, 0);
    // Surviving layer 0 PPS in a layer 3-only AU remains in the stream
    // even though the entire VCL picture, AUD and OPI are removed.
    let removed = [0, 1, 4, 13, 14].map(|i| first[i].clone()).to_vec();
    assert_eq!(
        selected.extract_au(removed).unwrap(),
        [(first[4].0.clone(), VvcExtractionSource::Original(4))]
    );
    let mut mixed = first[..9].to_vec();
    mixed[0].0 = nal(AudNut, &[0x18]); // P/I AU with an IDR in layer 0
    mixed.extend_from_slice(&input[1][3..]);
    let kept = selected.extract_au(mixed).unwrap();
    assert_eq!(kept[0].1, VvcExtractionSource::Rewritten(0));
    assert_eq!(kept[0].0.payload().as_ref(), &[0x98]);
    let mut duplicated = first.clone();
    duplicated.push(first[7].clone());
    assert!(selected.extract_au(duplicated).is_err());
    assert!(selected.extract_au(first[..7].to_vec()).is_err());
    let mut different_vps = first.clone();
    different_vps[2].0 = nal(VpsNut, video::EACH);
    assert!(selected.extract_au(different_vps).is_err());
    for index in [1, 2] {
        let err = VvcIndependentSubBitstream::try_new(
            &nal(VpsNut, video::HIGHEST),
            VvcOperatingPoint::try_new(index, 0).unwrap(),
            [],
        )
        .unwrap_err();
        assert!(matches!(
            err,
            VvcCodecError::Unsupported {
                feature: "multi-layer target OLS"
            }
        ));
    }
}

#[test]
fn sei_layer_exceptions_and_promotions_depend_on_the_whole_input_vcl_layer_set() {
    let input = input();
    let mut base = input[0][..9].to_vec();
    // A direct PT with a different nuh_layer_id. An OLS 0 nested PT is
    // independently retained or promoted depending on §C.6 step 9.
    let pt = second_layer(6, &nal(PrefixSeiNut, &[1, 1, 0xe0, 0x80]));
    let nested = nal(PrefixSeiNut, &[133, 4, 0xb8, 1, 1, 0xe0, 0x80]);
    base.insert(7, (pt.clone(), 30));
    base.insert(8, (nested.clone(), 31));
    let one = plan(std::slice::from_ref(&base), 0);
    let kept = one.extract_au(base.clone()).unwrap();
    assert_eq!(kept[7], (pt, VvcExtractionSource::Original(30)));
    assert_eq!(kept[8], (nested, VvcExtractionSource::Original(31)));
    let mut assembler = one.assembler().unwrap();
    for (n, tag) in kept {
        assert!(assembler.push(n, tag).unwrap().is_none());
    }
    assert!(assembler.finish().unwrap().is_some());
    let two = plan(&input, 0);
    let reduced = two.extract_au(base).unwrap();
    assert!(!reduced.iter().any(|(_, s)| *s.original() == 30));
    let (promoted, source) = &reduced[7];
    let VvcExtractionSource::Promoted(31, origins) = source else {
        panic!("expected nested picture timing")
    };
    assert_eq!(origins.original_byte(2), Some(5));
    assert_eq!(origins.original_byte(3), None);
    assert_eq!(promoted.payload().as_ref(), &[1, 1, 0xe0, 0x80]);
    assert_eq!(promoted.header().nuh_layer_id, VvcLayerId::BASE);

    // An OLS 2 selector would otherwise be removed by step 8. The index is
    // invalid for this VPS and must be reported before filtering.
    let mut bad = input[0].clone();
    bad.insert(
        7,
        (nal(PrefixSeiNut, &[133, 4, 0xae, 1, 1, 0xe0, 0x80]), 32),
    );
    assert!(two.extract_au(bad.clone()).is_err());
    bad.truncate(10);
    let units = bad.into_iter().map(|(n, _)| n).collect();
    assert!(VvcAccessUnit::try_new(None, units).is_err());
}

#[test]
fn automatic_htid_is_an_upper_bound_even_when_the_recording_has_only_one_au() {
    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../tests/vvenc-b.vvc")[..]).unwrap();
    let mut reader = VvcAccessUnitSplitter::default();
    let mut survey = VvcLayerSurvey::default();
    for unit in &stream.units()[..3] {
        survey.observe(unit.nal.header());
        assert!(reader.push(unit.nal.clone(), ()).unwrap().is_none());
    }
    let first = reader.finish().unwrap().unwrap();
    let automatic = survey.select(&first, None, None).unwrap();
    assert!(automatic.operating_point().highest_tid() > 0);
    assert!(
        survey
            .select(&first, Some(automatic.operating_point()), None)
            .is_err()
    );
    assert_eq!(automatic.extract_au(first.into_units()).unwrap().len(), 3);
}

#[test]
fn vvenc_temporal_projection_keeps_a_valid_reference_chain() {
    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../tests/vvenc-b.vvc")[..]).unwrap();
    let config = VvcConfig::try_new(
        None,
        stream.units()[0].nal.clone(),
        stream.units()[1].nal.clone(),
    )
    .unwrap();
    let headers = || stream.units().iter().map(|n| n.nal.header());
    let plan = |tid| {
        VvcIndependentSubBitstream::for_config(
            &config,
            VvcOperatingPoint::try_new(0, tid).unwrap(),
            headers(),
        )
    };
    assert!(plan(1).is_err()); // no VCL with this TemporalId
    let plan = plan(3).unwrap();
    let mut reader = plan.assembler().unwrap();
    let mut out = Vec::new();
    let mut packet = Vec::new();
    for (i, unit) in stream.units().iter().enumerate() {
        packet.push((unit.nal.clone(), i));
        if unit.nal.header().nal_unit_type.is_vcl() {
            for (n, source) in plan.extract_au(std::mem::take(&mut packet)).unwrap() {
                out.extend(reader.push(n, source).unwrap());
            }
        }
    }
    out.extend(reader.finish().unwrap());
    assert_eq!(
        out.iter()
            .map(VvcAccessUnit::temporal_id)
            .collect::<Vec<_>>(),
        [0, 3, 3]
    );
    let mut order = crate::output::VvcOutputOrder::default();
    for (i, au) in out.iter().enumerate() {
        assert_eq!(au.operating_point(), plan.operating_point());
        assert!(order.observe(au, i).is_ok());
    }
}

#[test]
fn repeated_vps_keeps_the_latest_physical_header_without_changing_the_cvs() {
    let mut source = input();
    let base = two_layer_vps();
    let other = second_layer(6, &base);
    source[0].insert(3, (other.clone(), 25));
    source[1].insert(1, (base.clone(), 26));
    let projection = plan(&source, 0);
    let mut physical = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (nal, tag) in source.into_iter().flatten() {
        groups.extend(physical.push(nal, tag).unwrap());
    }
    groups.extend(physical.finish().unwrap());
    let mut reader = projection.assembler().unwrap();
    let mut output = Vec::new();
    for group in groups {
        for (nal, tag) in projection.extract_au(group.into_units()).unwrap() {
            output.extend(reader.push(nal, tag).unwrap());
        }
    }
    output.extend(reader.finish().unwrap());
    assert_eq!(output.len(), 3);
    assert_eq!(output[0].config().vps(), Some(&other));
    assert_eq!(output[1].config().vps(), Some(&base));
    assert!(output[0].config().same_base_sets(output[1].config()));
    assert_eq!(output[0].units()[3].1, VvcExtractionSource::Original(25));
}

#[test]
fn physical_au_splitter_uses_both_poc_and_layer_order_without_an_aud() {
    let mut source = input();
    // AU 0 contains both layers. AU 1 has only layer 0, AU 2 only layer
    // 3. The strictly increasing layer ID alone cannot reveal the second
    // boundary. The picture order counts are 1 and 2, respectively.
    source[1] = source[1][1..3].to_vec();
    source[2] = source[2][3..].to_vec();
    let mut reader = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (nal, tag) in source.iter().flatten().cloned() {
        groups.extend(reader.push(nal, tag).unwrap());
    }
    groups.extend(reader.finish().unwrap());
    assert_eq!(groups.len(), source.len());
    for (i, (group, expected)) in groups.iter().zip(&source).enumerate() {
        assert_eq!(group.units(), expected);
        assert_eq!(group.starts_cvs(), i == 0);
    }
    let survey = source
        .iter()
        .flatten()
        .map(|(n, _)| n.header())
        .collect::<VvcLayerSurvey>();
    assert!(survey.is_multilayer());
    for target in [None, Some(VvcOperatingPoint::try_new(1, 0).unwrap())] {
        let plan = survey.select(&groups[0], target, None).unwrap();
        assert_eq!(plan.layer_id().get(), if target.is_some() { 3 } else { 0 });
        let projected = plan.extract_au(source[0].clone()).unwrap();
        assert_eq!(
            projected[1].0,
            plan.rewrite().apply(&source[0][1].0).unwrap()
        );
        assert!(plan.rewrite().apply(&source[0][2].0).is_err());
    }
    assert!(survey.select(&groups[1], None, None).is_err());
}

#[test]
fn original_opi_is_checked_before_layer_and_temporal_rewriting() {
    let split = |source: Vec<Au>| -> VvcCodecResult<Vec<VvcPhysicalAccessUnit<usize>>> {
        let mut splitter = VvcAccessUnitSplitter::default();
        let mut groups = Vec::new();
        for (nal, tag) in source.into_iter().flatten() {
            groups.extend(splitter.push(nal, tag)?);
        }
        groups.extend(splitter.finish()?);
        Ok(groups)
    };
    for opi in [&[0xd1, 0x40][..], &[0x9a], &[0x42]] {
        let mut source = input();
        source[0][1].0 = nal(OpiNut, opi);
        assert!(split(source).is_err()); // extra VCL layer, unknown OLS, non-IRAP
    }
    let mut source = input();
    let mut upper = source[0].clone();
    upper.drain(3..9);
    upper[1].0 = nal(OpiNut, &[0xd1, 0x40]);
    source.push(upper.clone());
    upper.remove(1);
    upper.remove(1); // no new OPI or VPS, both persist from the preceding CVS
    source.push(upper);
    let survey = source
        .iter()
        .flatten()
        .map(|(n, _)| n.header())
        .collect::<VvcLayerSurvey>();
    let groups = split(source).unwrap();
    let prior = survey
        .select(&groups[0], None, None)
        .unwrap()
        .operating_point();
    assert_eq!(prior.ols_index(), 0);
    let next = survey
        .select(&groups[3], None, Some(prior))
        .unwrap()
        .operating_point();
    assert_eq!(next.ols_index(), 1);
    assert_eq!(
        survey
            .select(&groups[4], None, Some(next))
            .unwrap()
            .operating_point(),
        next
    );
}

#[test]
fn sei_repetition_is_per_physical_pu_even_before_layer_selection() {
    let source = input();
    let first = &source[0];
    let direct = nal(PrefixSeiNut, &[147, 1, 18, 0x80]);
    let four = nal(
        PrefixSeiNut,
        &[147, 1, 18, 147, 1, 18, 147, 1, 18, 147, 1, 18, 0x80],
    );
    let mut legal = first.clone();
    legal.insert(13, (second_layer(6, &four), 41));
    legal.insert(7, (four, 40));
    let mut splitter = VvcAccessUnitSplitter::default();
    let nested = nal(PrefixSeiNut, &[133, 4, 0x18, 147, 1, 18, 0x80]);
    for (index, fifth) in [
        (7, direct.clone()),
        (14, second_layer(6, &direct)),
        (14, second_layer(6, &nested)),
    ] {
        let mut wrong = legal.clone();
        wrong.insert(index + 1, (fifth, 42));
        for selection in [0, 1] {
            let selected = plan(&source, selection);
            assert!(selected.extract_au(legal.clone()).is_ok());
            assert!(matches!(
                selected.extract_au(wrong.clone()),
                Err(VvcCodecError::InvalidPicture {
                    reason: "more than four identical SEI payloads in a picture unit"
                })
            ));
        }
        for (n, tag) in wrong {
            assert!(splitter.push(n, tag).unwrap().is_none());
        }
        let mut at = None;
        let result =
            splitter.push_tracked(source[1][0].0.clone(), 50, |&t| at = Some(t), Err, |_| {});
        assert!(matches!(
            result,
            Err(VvcCodecError::InvalidPicture {
                reason: "more than four identical SEI payloads in a picture unit"
            })
        ));
        assert_eq!(at, Some(42));
    }
    for (n, tag) in legal {
        assert!(splitter.push(n, tag).unwrap().is_none());
    }
    assert_eq!(
        splitter.finish().unwrap().unwrap().units().len(),
        first.len() + 2
    );
}

fn checked_prefix(mut raw: Vec<u8>) -> VvcNalUnit {
    raw.push(0x80);
    VvcNalUnit::try_new(
        VvcNaluHeader::new(PrefixSeiNut),
        wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(raw),
    )
    .unwrap()
}

#[test]
fn sei_repetition_counts_wrappers_and_children_even_after_detail_omission() {
    let check = |n: VvcNalUnit| {
        let mut units = vtm()[..7].to_vec();
        units.insert(5, n);
        VvcAccessUnit::try_new(None, units)
    };
    let direct = [147, 1, 18];
    let wrapper = [133, 4, 0x18, 42, 1, 55];
    let nested = [133, 4, 0x18, 147, 1, 18];
    for record in [&direct[..], &wrapper[..]] {
        assert!(check(checked_prefix(record.repeat(4))).is_ok());
        assert!(matches!(
            check(checked_prefix(record.repeat(5))),
            Err(VvcCodecError::InvalidPicture {
                reason: "more than four identical SEI payloads in a picture unit"
            })
        ));
    }
    for count in [0, 4096] {
        let mut raw = [42, 1, 55].repeat(count);
        raw.extend(direct.repeat(3));
        raw.extend(nested);
        assert!(check(checked_prefix(raw.clone())).is_ok());
        raw.extend(nested);
        assert!(check(checked_prefix(raw)).is_err());
    }
    assert!(check(checked_prefix([228, 1, 0x55].repeat(5))).is_ok());
}

#[test]
fn sei_repetition_follows_the_picture_across_slices_and_stops_before_the_next_ph() {
    let direct = nal(PrefixSeiNut, &[147, 1, 18, 0x80]);
    let mut first = two_slices();
    let projection = VvcIndependentSubBitstream::for_config(
        VvcAccessUnit::try_new(None, first.clone())
            .unwrap()
            .config(),
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        first.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    // Three before the PH, one between the slices.
    first.insert(4, direct.clone());
    first.splice(2..2, [direct.clone(), direct.clone(), direct.clone()]);
    for extra in [false, true] {
        let mut current = first.clone();
        if extra {
            current.insert(8, direct.clone());
        }
        let units: Au = current.iter().cloned().zip(0..).collect();
        assert_eq!(projection.extract_au(units).is_err(), extra);
        assert_eq!(
            VvcAccessUnit::try_new(None, current.clone()).is_err(),
            extra
        );
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, n) in current.into_iter().enumerate() {
            assert!(splitter.push(n, i).unwrap().is_none());
        }
        // This prefix belongs to a new PH and does not add a fifth copy.
        assert!(splitter.push(direct.clone(), 20).unwrap().is_none());
        let next = two_slice_refresh(CraNut);
        assert!(splitter.push(next[2].clone(), 21).unwrap().is_none());
        let mut at = None;
        let result = splitter.push_tracked(next[3].clone(), 22, |&t| at = Some(t), Err, |_| {});
        if extra {
            assert!(result.is_err());
            assert_eq!(at, Some(8));
        } else {
            assert_eq!(result.unwrap().unwrap().units().len(), first.len());
            assert!(splitter.push(next[4].clone(), 23).unwrap().is_none());
            assert_eq!(splitter.finish().unwrap().unwrap().units()[0].1, 20);
        }
    }

    // Four legal repetitions do not move a subsequent VCL NAL type error
    // to a prefix, nor does a later slice mask the earlier fifth copy.
    for extra in [false, true] {
        let mut current = first[..first.len() - 1].to_vec();
        if extra {
            current.push(direct.clone());
        }
        let last = first.last().unwrap();
        let mut header = last.header();
        header.nal_unit_type = IdrWRadl;
        current.push(VvcNalUnit::try_new(header, last.payload().clone()).unwrap());
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in current.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|&t| at = Some(t), Err, |_| {});
        assert_eq!(at, Some(8));
        let Err(VvcCodecError::InvalidPicture { reason }) = result else {
            panic!()
        };
        assert_eq!(
            reason,
            if extra {
                "more than four identical SEI payloads in a picture unit"
            } else {
                "different VCL types in an unmixed picture"
            }
        );
    }
}

#[test]
fn sei_repetition_checks_suffix_hashes_and_resets_after_errors_and_picture_end() {
    let original = vtm();
    let mut reader = VvcAccessUnitAssembler::default();
    for copies in [5, 4] {
        for (i, n) in original[..6].iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        for i in 1..=copies {
            let result = reader.push(original[6].clone(), 5 + i);
            if i == 5 {
                assert!(matches!(result, Err(VvcCodecError::InvalidPicture { .. })));
            } else {
                assert!(result.unwrap().is_none());
            }
        }
    }
    // No previous DPH or pending source index can enter the next PU.
    assert!(reader.push(original[7].clone(), 20).unwrap().is_some());
    assert!(reader.push(original[8].clone(), 21).unwrap().is_none());
    for i in 0..4 {
        assert!(reader.push(original[9].clone(), 22 + i).unwrap().is_none());
    }
    assert!(reader.finish().unwrap().is_some());
}

#[test]
fn direct_sei_layer_is_checked_at_the_associated_vcl_before_extraction() {
    let source = input();
    let first = &source[0];
    let direct = nal(PrefixSeiNut, &[147, 1, 18, 0x80]);
    // §3.10 associates a prefix with the next VCL, a suffix with the
    // preceding one. Both layer IDs exist in this AU and in the VPS.
    let mut splitter = VvcAccessUnitSplitter::default();
    for (index, wrong) in [
        (7, second_layer(6, &direct)),
        (9, direct),
        (8, first[14].0.clone()),
        (14, first[8].0.clone()),
    ] {
        let mut units = first.clone();
        units.insert(index, (wrong, 40));
        // An externally delimited AU has not necessarily been through the
        // physical splitter. The invalid message may be filtered in step 3.
        for target in [0, 1] {
            assert!(matches!(
                plan(&source, target).extract_au(units.clone()),
                Err(VvcCodecError::InvalidPicture {
                    reason: "SEI layer disagrees with associated VCL"
                })
            ));
        }
        for (n, tag) in units {
            assert!(splitter.push(n, tag).unwrap().is_none());
        }
        let mut at = None;
        let result =
            splitter.push_tracked(source[1][0].0.clone(), 50, |&t| at = Some(t), Err, |_| {});
        assert!(matches!(
            result,
            Err(VvcCodecError::InvalidPicture {
                reason: "SEI layer disagrees with associated VCL"
            })
        ));
        assert_eq!(at, Some(40));
    }

    // A scalable nesting wrapper is not a direct declaration. It may
    // target layer 3 while preceding the picture in layer 0. §C.6 promotes
    // its child only in the layer 3 projection, where it now matches.
    let nested = second_layer(6, &nal(PrefixSeiNut, &[133, 4, 0x18, 147, 1, 18, 0x80]));
    let mut units = first.clone();
    units.insert(7, (nested, 40));
    for (n, tag) in units {
        assert!(splitter.push(n, tag).unwrap().is_none());
    }
    let physical = splitter.finish().unwrap().unwrap();
    for target in [0, 1] {
        let selected = plan(&source, target);
        let mut reader = selected.assembler().unwrap();
        for (n, tag) in selected.extract_au(physical.units().to_vec()).unwrap() {
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish().unwrap().unwrap();
        let declaration = au.units().iter().find(|(_, tag)| *tag.original() == 40);
        if target == 0 {
            assert!(declaration.is_none());
        } else {
            let (n, tag) = declaration.unwrap();
            assert!(
                matches!(tag, VvcExtractionSource::Promoted(40, origins) if origins.original_byte(2) == Some(5))
            );
            assert_eq!(n.header().nuh_layer_id, au.layer_id());
            assert_eq!(n.payload().as_ref(), &[147, 1, 18, 0x80]);
        }
    }
}

#[test]
fn direct_sei_requires_its_original_vcl_even_if_the_picture_is_removed() {
    let source = input();
    let base = plan(&source, 0);
    let prefix = nal(PrefixSeiNut, &[147, 1, 18, 0x80]);
    let upper = second_layer(6, &prefix);
    let first = &source[0];
    let removed = [first[13].clone(), first[14].clone()];
    let mut units = vec![first[0].clone(), (upper.clone(), 30), (upper.clone(), 31)];
    units.extend(removed.clone());
    assert!(base.extract_au(units.clone()).unwrap().is_empty());
    // Keep both orders. Replacing an outstanding prefix with just the
    // most recent one, or retaining only the first, would lose a mismatch.
    for i in [1, 2] {
        let mut conflicting = units.clone();
        conflicting[i].0 = prefix.clone();
        assert!(base.extract_au(conflicting).is_err());
    }
    let mut dangling = removed.to_vec();
    dangling.push((upper, 32));
    assert!(base.extract_au(dangling).is_err());
    let mut leading = removed.to_vec();
    leading.reverse();
    assert!(base.extract_au(leading).is_err());

    // Neither a nested declaration for layer 0 nor its discarded VCL
    // consumes the pending layer 3 prefix or changes the suffix's owner.
    let nested = nal(PrefixSeiNut, &[133, 4, 0x18, 147, 1, 18, 0x80]);
    let mut header = first[7].0.header();
    header.nuh_reserved_zero_bit = true;
    let discarded = VvcNalUnit::try_new(header, first[7].0.payload().clone()).unwrap();
    units.insert(2, (nested, 33));
    units.insert(4, (discarded.clone(), 34));
    units.insert(6, (discarded, 35));
    let kept = plan(&source, 1).extract_au(units).unwrap();
    assert!(
        kept.iter()
            .map(|(_, tag)| *tag.original())
            .eq([0, 30, 31, 13, 14])
    );
}

#[test]
fn a_partial_idr_becomes_a_refresh_au_only_in_the_selected_ols() {
    // VTM 24.0. Layer 0 retains its POC 1 TRAIL. Replace layer 3 with
    // its IDR at POC 1, retaining the original CABAC and per-plane DPH.
    // §7.4.3.8 permits ph_gdr_or_irap_pic_flag = 0 for an IRAP picture.
    for hinted in [true, false] {
        let mut source = input();
        source.truncate(2);
        let idr = &source[0][13].0;
        let mut payload = idr.payload().to_vec();
        payload[1] = 1;
        if !hinted {
            // Remove ph_gdr_pic_flag and realign the slice data.
            payload[..6].copy_from_slice(&[0x84, 3, 0x6a, 0x70, 0x0d, 0xf0]);
        }
        let idr = VvcNalUnit::try_new(idr.header(), payload.into()).unwrap();
        assert_eq!(
            idr.picture_header().unwrap().ph_gdr_or_irap_pic_flag,
            hinted
        );
        source[1][3].0 = idr;
        source[1][4].0 = source[0][14].0.clone();

        let mut splitter = VvcAccessUnitSplitter::default();
        let mut groups = Vec::new();
        for (nal, tag) in source.iter().flatten() {
            groups.extend(splitter.push(nal.clone(), *tag).unwrap());
        }
        groups.extend(splitter.finish().unwrap());
        assert_eq!(groups.len(), 2);
        assert!(!groups[1].starts_cvs());
        for target in [0, 1] {
            let selected = plan(&source, target);
            let mut reader = selected.assembler().unwrap();
            let mut pictures = Vec::new();
            for group in &groups {
                let projected = selected.extract_au(group.units().to_vec()).unwrap();
                for (n, tag) in projected {
                    pictures.extend(reader.push(n, tag).unwrap());
                }
            }
            pictures.extend(reader.finish().unwrap());
            assert_eq!(pictures.len(), 2);
            let (aud, tag) = &pictures[1].units()[0];
            let refresh = target == 1;
            assert!(matches!(aud.syntax(), VvcSyntax::Aud(a) if a.aud_irap_or_gdr_flag == refresh));
            assert_eq!(
                aud.encode_to_vec().unwrap(),
                [0, 0xa1, if refresh { 0x98 } else { 0x18 }]
            );
            assert_eq!(*tag.original(), 15);
            assert_eq!(matches!(tag, VvcExtractionSource::Rewritten(_)), refresh);
            let last = &pictures[1];
            assert_eq!(last.can_start_stream(), refresh);
            assert_eq!(last.is_decoding_refresh(), refresh);
            if refresh {
                // The selected IDR carries no parameters of its own.
                let units = last.clone().into_nals();
                assert!(VvcAccessUnit::try_new(None, units.clone()).is_err());
                let mut cold = VvcAccessUnitAssembler::with_config(pictures[0].config().clone())
                    .with_operating_point(last.operating_point());
                for unit in units {
                    assert!(cold.push(unit, ()).unwrap().is_none());
                }
                let cold = cold.finish().unwrap().unwrap();
                assert_eq!(cold, last.clone().without_sources());
                let batch = crate::output::VvcOutputOrder::default()
                    .observe(&cold, ())
                    .unwrap();
                assert!(batch.reset);
                assert_eq!(batch.poc, 1);
                #[cfg(feature = "decode")]
                assert!(
                    crate::decode::Decoder::default()
                        .decode(&cold)
                        .unwrap()
                        .is_some()
                );
            }
            #[cfg(feature = "decode")]
            {
                let mut decoder = crate::decode::Decoder::default();
                for au in &pictures {
                    let picture = decoder.decode(au).unwrap().unwrap();
                    assert!(
                        picture
                            .hash_checks()
                            .eq([crate::decode::HashCheck::Compared {
                                method: crate::decode::HashMethod::Md5,
                                y: true,
                                chroma: Some([true, true]),
                            }])
                    );
                }
            }
        }
    }
}

// D.2.2 counts identical payloads per PU, but requires equal content per
// targeted layer or subpicture over the whole AU, including nested messages.
#[test]
fn au_content_is_compared_before_layer_extraction_and_attributed_to_the_second_nal() {
    let source = input();
    let first = &source[0];
    let upper = second_layer(6, &nal(PrefixSeiNut, &[147, 1, 16, 0x80]));
    let direct = nal(PrefixSeiNut, &[147, 1, 18, 0x80]);
    let local = nal(PrefixSeiNut, &[133, 4, 0x18, 147, 1, 18, 0x80]);
    let all = nal(PrefixSeiNut, &[133, 4, 0x30, 147, 1, 18, 0x80]);
    // Additional layer 3 (the VPS contains only layers 0 and 3).
    let both = nal(PrefixSeiNut, &[133, 5, 0x08, 0x38, 147, 1, 18, 0x80]);
    let mut splitter = VvcAccessUnitSplitter::default();
    for (prefix, conflict) in [
        (direct, false),
        (second_layer(6, &local), true),
        (both, true),
        (all, true),
        (local, false),
    ] {
        let mut units = first.clone();
        units.insert(13, (upper.clone(), 42));
        units.insert(7, (prefix, 41));
        for selection in [0, 1] {
            assert_eq!(
                plan(&source, selection).extract_au(units.clone()).is_err(),
                conflict
            );
        }
        for (n, tag) in units {
            assert!(splitter.push(n, tag).unwrap().is_none());
        }
        let mut at = None;
        let result = splitter.finish_tracked(|&t| at = Some(t), Err, |_| {});
        assert_eq!(result.is_err(), conflict);
        if conflict {
            assert_eq!(at, Some(42));
            assert!(matches!(
                result,
                Err(VvcCodecError::InvalidPicture {
                    reason: "different SEI payloads for the same AU target"
                })
            ));
        }
    }
}

#[test]
fn au_content_respects_nested_subpicture_intersections_and_single_subpicture_inference() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let multi: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    let single = vtm()[..7].to_vec();
    let sub3 = &[133, 5, 0x5a, 0xe0, 147, 1, 18][..];
    let sub1 = &[133, 5, 0x5a, 0x60, 147, 1, 16][..];
    let sub31 = &[133, 5, 0x54, 0xb6, 147, 1, 18][..];
    let all = &[147, 1, 18][..];
    for (base, slot) in [(&multi, 2), (&single, 5)] {
        for (first, conflict) in [(sub3, slot == 5), (sub31, true), (all, true)] {
            for skip in [0, 4096] {
                let mut units = base.clone();
                let mut raw = [42, 1, 55].repeat(skip);
                raw.extend(first);
                raw.extend(sub1);
                units.insert(slot, checked_prefix(raw));
                assert_eq!(
                    VvcAccessUnit::try_new(None, units.clone()).is_err(),
                    conflict
                );
                let mut reader = VvcAccessUnitSplitter::default();
                for (i, n) in units.into_iter().enumerate() {
                    assert!(reader.push(n, i).unwrap().is_none());
                }
                let mut at = None;
                let result = reader.finish_tracked(|&t| at = Some(t), Err, |_| {});
                assert_eq!(result.is_err(), conflict);
                if conflict {
                    assert_eq!(at, Some(slot));
                }
            }
        }
    }
    // A late whole-layer declaration must match both preceding targets.
    let mut units = multi;
    units.insert(2, checked_prefix([sub3, sub1, all].concat()));
    assert!(VvcAccessUnit::try_new(None, units).is_err());
}

#[test]
fn au_content_checks_earlier_conflicts_before_the_following_slice_or_ph() {
    let mut units = two_slices();
    let last = units.pop().unwrap();
    let mut header = last.header();
    header.nal_unit_type = IdrWRadl;
    units.insert(2, checked_prefix(vec![147, 1, 18]));
    units.push(checked_prefix(vec![147, 1, 16]));
    units.push(VvcNalUnit::try_new(header, last.payload().clone()).unwrap());
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, nal) in units.into_iter().enumerate() {
        assert!(splitter.push(nal, i).unwrap().is_none());
    }
    let mut at = None;
    let result = splitter.finish_tracked(|&t| at = Some(t), Err, |_| {});
    assert!(matches!(
        result,
        Err(VvcCodecError::InvalidPicture {
            reason: "different SEI payloads for the same AU target"
        })
    ));
    assert_eq!(at, Some(5));
}

#[test]
fn au_content_uses_complete_rbsp_bytes_and_resets_at_au_boundaries() {
    let check = |payload: Vec<u8>| {
        let mut input = vtm()[..7].to_vec();
        input.insert(5, checked_prefix(payload));
        VvcAccessUnit::try_new(None, input)
    };
    for code in [
        142, 201, 210, 211, 213, 214, 219, 220, 221, 222, 223, 224, 228,
    ] {
        assert!(check(vec![code, 1, 18, code, 1, 16]).is_ok());
    }
    for payload in [
        vec![147, 1, 18, 147, 1, 16],
        vec![4, 3, 181, 0, 1, 147, 1, 18, 147, 1, 16],
        vec![147, 2, 18, 0x80, 147, 2, 18, 0x40],
        vec![147, 1, 18, 133, 4, 0x18, 147, 1, 16],
        vec![3, 1, 0xff, 3, 2, 0xff, 0xff],
        vec![227, 4, 0, 0, 3, 0, 227, 4, 0, 0, 3, 1],
    ] {
        assert!(matches!(
            check(payload),
            Err(VvcCodecError::InvalidPicture {
                reason: "different SEI payloads for the same AU target"
            })
        ));
    }
    assert!(check([3, 1, 0xff].repeat(5)).is_ok());
    let mut units = vtm();
    // Filler has no CLVS persistence rule. Different AUs can use
    // different sizes even when their target layer is the same.
    units.insert(8, checked_prefix(vec![3, 2, 0xff, 0xff]));
    units.insert(5, checked_prefix(vec![3, 1, 0xff]));
    let mut reader = VvcAccessUnitAssembler::default();
    for unit in units {
        reader.push(unit, ()).unwrap();
    }
    assert!(reader.finish().unwrap().is_some());
}

#[test]
fn sei_composition_is_checked_between_slices_and_before_filtering_a_layer() {
    let mixed = checked_prefix(vec![3, 1, 0xff, 42, 1, 0x59]);
    let mut units = two_slices();
    units.insert(4, mixed.clone());
    assert!(VvcAccessUnit::try_new(None, units.clone()).is_err());
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, n) in units.into_iter().enumerate() {
        assert!(splitter.push(n, i).unwrap().is_none());
    }
    let mut at = None;
    assert!(
        splitter
            .finish_tracked(|&t| at = Some(t), Err, |_| {})
            .is_err()
    );
    assert_eq!(at, Some(4));

    let source = input();
    let mut first = source[0].clone();
    first.insert(13, (second_layer(6, &mixed), 60));
    assert!(plan(&source, 0).extract_au(first).is_err());
    // T.35 plus a reserved type can be placed between the slices.
    let mut valid = two_slices();
    valid.insert(4, checked_prefix(vec![4, 3, 181, 0, 1, 42, 1, 0x59]));
    valid.push(nal(SuffixSeiNut, &[3, 1, 0xff, 0x80]));
    assert!(VvcAccessUnit::try_new(None, valid).is_ok());
}

fn sps_with_common_pt(common: bool) -> Vec<VvcNalUnit> {
    let mut units = vtm()[..7].to_vec();
    // NAL HRD, variable common PT, no DU parameters, zero scales, one
    // NAL CPB, duration of one tick. The original SPS follows unchanged.
    let schedule = [if common { 0xa0 } else { 0x80 }, 0x0f, 0x84];
    units[1] = with_timing(&units[1], 1001, 30000, &schedule);
    units
}

#[test]
fn sei_composition_uses_active_sps_timing_in_each_entry_point() {
    for common in [false, true] {
        let mut base = sps_with_common_pt(common);
        let first = VvcAccessUnit::try_new(None, base.clone()).unwrap();
        assert_eq!(
            first
                .config()
                .sequence()
                .timing_hrd
                .as_ref()
                .unwrap()
                .general
                .general_same_pic_timing_in_all_ols_flag,
            Some(common)
        );
        let plan = VvcIndependentSubBitstream::for_config(
            first.config(),
            VvcOperatingPoint::try_new(0, 0).unwrap(),
            base.iter().map(VvcNalUnit::header),
        )
        .unwrap();
        base.insert(5, checked_prefix(vec![0, 1, 0x59, 1, 1, 0x51]));
        assert_eq!(VvcAccessUnit::try_new(None, base.clone()).is_err(), common);
        assert_eq!(
            plan.extract_au(base.iter().cloned().zip(0..).collect())
                .is_err(),
            common
        );
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, nal) in base.into_iter().enumerate() {
            assert!(splitter.push(nal, i).unwrap().is_none());
        }
        let mut at = None;
        assert_eq!(
            splitter
                .finish_tracked(|&t| at = Some(t), Err, |_| {})
                .is_err(),
            common
        );
        if common {
            assert_eq!(at, Some(5));
        }
    }
}

#[test]
fn sei_composition_preserves_common_pt_when_the_full_stream_has_other_layers() {
    let pt = checked_prefix(vec![1, 1, 0xe0]);
    let nested = checked_prefix(vec![133, 4, 0xb8, 1, 1, 0xe0]);
    for common in [false, true] {
        let mut source = sps_with_common_pt(common);
        source.insert(5, pt.clone());
        let mut reader = VvcAccessUnitSplitter::default();
        let mut survey = VvcLayerSurvey::default();
        // A later CVS has a VPS and layers 0 and 3. C.6 step 9 uses
        // the entire stream. Common timing applies to both CVSs.
        let mut groups = Vec::new();
        for (i, nal) in source
            .into_iter()
            .chain(input().remove(0).into_iter().map(|(n, _)| n))
            .enumerate()
        {
            survey.observe(nal.header());
            groups.extend(reader.push(nal, i).unwrap());
        }
        groups.extend(reader.finish().unwrap());
        assert_eq!(groups.len(), 2);
        let au = groups.remove(0);
        let plan = survey.select(&au, None, None).unwrap();
        let projected = plan.extract_au(au.into_units()).unwrap();
        assert_eq!(
            projected
                .iter()
                .any(|(n, t)| *t.original() == 5 && n == &pt),
            common
        );
        let plan = survey
            .select(
                &groups[0],
                Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
                None,
            )
            .unwrap();
        // During replay an OLS 0 wrapper could be lifted only if timing
        // is not common. A forbidden nested PT must fail before rewriting.
        let rewritten = plan.rewrite().apply(&nested);
        if common {
            assert!(matches!(rewritten, Err(VvcCodecError::Sei(_))));
        } else {
            assert_eq!(rewritten.unwrap(), pt);
        }
    }
}

#[test]
fn general_hrd_is_bitstream_wide_even_for_an_inactive_sps() {
    let first = sps_with_common_pt(true);
    let original = &vtm()[1];
    let readers = || {
        let mut assemble = VvcAccessUnitAssembler::default();
        let mut split = VvcAccessUnitSplitter::default();
        for (i, nal) in first.iter().chain(&first[..1]).enumerate() {
            assert_eq!(assemble.push(nal.clone(), i).unwrap().is_some(), i == 7);
            assert_eq!(split.push(nal.clone(), i).unwrap().is_some(), i == 7);
        }
        (assemble, split)
    };
    // §7.4.6.1 includes the CPB count but not individual schedules.
    let different_rate = with_timing(original, 1001, 30000, &[0xa0, 0x0e, 0xa1]);
    let two_schedules = with_timing(original, 1001, 30000, &[0xa0, 0x05, 0xd1, 0x42]);
    for (sps, count) in [(&different_rate, 1), (&two_schedules, 2)] {
        let hrd = VvcSequenceHeader::inspect_bytes(sps.payload().clone())
            .parsed
            .unwrap()
            .timing_hrd
            .unwrap();
        assert_eq!(hrd.sublayers[0].nal_schedules.len(), count);
    }
    for sps in [&first[1], original, &different_rate] {
        let (mut single, mut physical) = readers();
        single.push(sps.clone(), 8).unwrap();
        physical.push(sps.clone(), 8).unwrap();
    }
    for sps in [
        sps_with_common_pt(false)[1].clone(),
        with_timing(original, 2002, 60000, &[0xa0, 0x0f, 0x84]),
        two_schedules,
    ] {
        // Neither activation nor a second picture header is required.
        for other in [sps.clone(), edited(&sps, |p| p[0] |= 0x10)] {
            let (mut single, mut physical) = readers();
            let mut at = None;
            assert!(single.push(other.clone(), 8).is_err());
            assert!(
                physical
                    .push_tracked(other, 8, |&i| at = Some(i), Err, |_| {})
                    .is_err()
            );
            assert_eq!(at, Some(8));
            // Failure resets both readers, including the bitstream-wide check.
            single.push(sps.clone(), 9).unwrap();
            physical.push(sps.clone(), 9).unwrap();
        }
    }
}

#[test]
fn a_parameter_snapshot_establishes_general_hrd_only_when_activated() {
    const CONFLICT: &str = "inconsistent general HRD parameters in bitstream";
    let timed = sps_with_common_pt(true);
    let changed = sps_with_common_pt(false);
    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets(&timed[1..5]).unwrap();
    for (i, nal) in changed.iter().enumerate() {
        reader.push(nal.clone(), i).unwrap();
    }
    reader.finish().unwrap().unwrap();

    let config = VvcAccessUnit::try_new(None, timed.clone())
        .unwrap()
        .config()
        .clone();
    let mut reader = VvcAccessUnitAssembler::with_config(config);
    assert!(matches!(
        reader.push(changed[1].clone(), 0),
        Err(VvcCodecError::InvalidPicture { reason: CONFLICT })
    ));

    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets(&timed[1..5]).unwrap();
    for i in [0, 5, 6] {
        reader.push(timed[i].clone(), i).unwrap();
    }
    assert!(reader.push(changed[0].clone(), 7).unwrap().is_some());
    assert!(matches!(
        reader.push(changed[1].clone(), 8),
        Err(VvcCodecError::InvalidPicture { reason: CONFLICT })
    ));
}

#[test]
fn sei_composition_honours_bitstream_timing_across_cvs_and_resets_on_failure() {
    let mut second = vtm()[..7].to_vec();
    second.insert(5, checked_prefix(vec![0, 1, 0x59, 1, 1, 0x51]));
    let mut split = VvcAccessUnitSplitter::default();
    let mut assemble = VvcAccessUnitAssembler::default();
    // The second IDR replaces the first SPS without signalling a new
    // general_timing_hrd_parameters(). The bitstream-level flag still applies.
    for (i, nal) in sps_with_common_pt(true)
        .into_iter()
        .chain(second.clone())
        .enumerate()
    {
        assert_eq!(assemble.push(nal.clone(), i).unwrap().is_some(), i == 7);
        assert_eq!(split.push(nal, i).unwrap().is_some(), i == 7);
    }
    assert!(assemble.finish().is_err());
    assert!(split.finish().is_err());
    // Each failure resets the parser. No timing from a previous input leaks.
    for (i, nal) in second.into_iter().enumerate() {
        assert!(assemble.push(nal.clone(), i).unwrap().is_none());
        assert!(split.push(nal, i).unwrap().is_none());
    }
    assert!(assemble.finish().unwrap().is_some());
    assert!(split.finish().unwrap().is_some());
}
