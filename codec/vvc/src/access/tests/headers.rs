use super::*;
use VvcNaluType::*;
use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};

// Coordinates in the two_slices() vectors were checked with trace_headers.
// They include the 16-bit NAL header and exclude emulation prevention bytes.
fn copy(w: &mut MsbBitWriter, source: &VvcNalUnit, range: std::ops::Range<usize>) {
    let mut b = RbspBitReader::new(source.payload());
    b.skip_bits((range.start - 16) as u32).unwrap();
    for _ in range {
        w.write_bit(b.read_bit().unwrap());
    }
}

fn header(kind: VvcNaluType, write: impl FnOnce(&mut MsbBitWriter)) -> VvcNalUnit {
    let mut w = MsbBitWriter::new();
    write(&mut w);
    w.write_rbsp_trailing_bits();
    if kind.is_vcl() {
        // Synthetic CABAC subsets, two bytes each, for header framing only.
        w.write_bytes(&[0xab, 0xcd, 0xef, 0x80]).unwrap();
    }
    VvcNalUnit::try_new(VvcNaluHeader::new(kind), w.into_ebsp_bytes()).unwrap()
}

fn inspect(unit: &VvcAccessUnit) {
    for (nal, _) in unit.units() {
        let bytes = nal.payload().clone();
        let n = bytes.len();
        match nal.header().nal_unit_type {
            PpsNut => {
                let report =
                    VvcPictureParameters::inspect_bytes_with(bytes, unit.config().sequence());
                assert_eq!(&report.parsed.unwrap(), unit.config().picture());
                assert_coverage(&report.tree, n);
            }
            PhNut => {
                let report = VvcPictureHeader::inspect_bytes_with(bytes, unit.config());
                assert_eq!(&report.parsed.unwrap(), unit.picture_header());
                assert_coverage(&report.tree, n);
            }
            kind if kind.is_vcl() => {
                let report = VvcSliceHeader::inspect_bytes_with(
                    bytes,
                    VvcSliceContext {
                        config: unit.config(),
                        picture_header: Some(unit.picture_header()),
                        kind,
                        temporal_id: 0,
                    },
                );
                let sh = report.parsed.unwrap();
                assert_eq!(sh, unit.slices()[sh.picture_address() as usize]);
                assert_coverage(&report.tree, n);
            }
            _ => {}
        }
    }
}

fn end_two_tiles(w: &mut MsbBitWriter) {
    w.write_bit(true); // dependent quantization
    w.write_ue(0).unwrap(); // one-bit entry point offset
    w.write_bit(true); // two bytes in the first subset
}

fn grid_pps(source: &VvcNalUnit, grid: impl FnOnce(&mut MsbBitWriter)) -> VvcNalUnit {
    header(PpsNut, |w| {
        copy(w, source, 16..62);
        grid(w);
        copy(w, source, 76..95);
    })
}

fn subpictures(in_pps: bool, multiple: bool, second_id: u64) -> Vec<VvcNalUnit> {
    let mut nals = two_slices();
    nals[0] = header(SpsNut, |w| {
        copy(w, &nals[0], 16..96);
        w.write_bit(true);
        w.write_ue(1).unwrap(); // two subpictures
        w.write_bits(4, 0b1110).unwrap(); // independent, same size, 2 x 1 CTUs
        w.write_ue(1).unwrap(); // two-bit IDs
        w.write_bit(true);
        w.write_bit(!in_pps);
        if !in_pps {
            w.write_bits(2, 3).unwrap();
            w.write_bits(2, second_id).unwrap();
        }
        copy(w, &nals[0], 97..899);
    });
    nals[1] = header(PpsNut, |w| {
        copy(w, &nals[1], 16..59);
        w.write_bit(in_pps);
        if in_pps {
            w.write_ue(1).unwrap();
            w.write_ue(1).unwrap();
            w.write_bits(2, 3).unwrap();
            w.write_bits(2, second_id).unwrap();
        }
        copy(w, &nals[1], 60..68);
        w.write_bit(!multiple);
        if multiple {
            w.write_ue(3).unwrap(); // four 1 x 1 tile slices
            w.write_bits(4, 0b0111).unwrap(); // raster order, widths and first height
        }
        copy(w, &nals[1], 76..95);
    });
    nals.truncate(3);
    for id in [3, second_id] {
        for address in 0..=u64::from(multiple) {
            nals.push(header(IdrNLp, |w| {
                w.write_bits(3, id).unwrap(); // separate PH, then subpicture ID
                if multiple {
                    w.write_bit(address != 0);
                }
                w.write_bits(6, 0b001001).unwrap(); // IRAP, ALF, QP, SAO, dep quant
                if !multiple {
                    w.write_bits(2, 3).unwrap();
                }
            }));
        }
    }
    nals
}

#[test]
fn an_unhinted_irap_uses_the_complete_slice_grid() {
    use wire_codec::WireEncode;
    // VTM 24.0 vtm-slices-cra.vvc. Both changes preserve the original
    // CABAC data and three-plane picture hashes. Allow inter in the IDR
    // PH but write sh_slice_type = I in both SHs. The CRA infers I.
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../tests/vtm-slices-cra.vvc").as_slice())
            .unwrap();
    let mut nals: Vec<_> = stream.units()[..12].iter().map(|n| n.nal.clone()).collect();
    nals[2] = nal(PhNut, &[0x38, 0, 0x40]);
    for (slice, first) in nals[3..5].iter_mut().zip([0x18, 0x58]) {
        *slice = edited(slice, |p| {
            p[..5].copy_from_slice(&[first, 0x27, 0x16, 0x59, 0x78])
        });
    }
    nals[8] = nal(PhNut, &[0x11, 2]);
    let idr = VvcAccessUnit::try_new(None, nals[..6].to_vec()).unwrap();
    let cra = VvcAccessUnit::try_new(None, nals[6..].to_vec()).unwrap();
    for (au, key) in [(&idr, true), (&cra, false)] {
        inspect(au);
        assert_eq!(au.picture_header().prefix.ph_gdr_pic_flag, None);
        assert_eq!(au.picture_header().prefix.ph_inter_slice_allowed_flag, key);
        assert!(
            au.slices()
                .iter()
                .all(|s| s.sh_slice_type == key.then_some(VvcSliceType::I))
        );
        assert_eq!(au.is_random_access(), key);
        assert_eq!(au.can_start_stream(), key);
        assert!(au.is_decoding_refresh());
        let batch = crate::output::VvcOutputOrder::default()
            .observe(au, ())
            .unwrap();
        assert!(batch.reset && !batch.skipped_rasl);
        #[cfg(feature = "decode")]
        {
            use crate::decode::{Decoder, HashCheck, HashMethod};
            let picture = Decoder::default().decode(au).unwrap().unwrap();
            assert!(picture.hash_checks().eq([HashCheck::Compared {
                method: HashMethod::Md5,
                y: true,
                chroma: Some([true, true]),
            }]));
        }
    }

    // Completing the grid with P or B fails at the actual second SH.
    let ctx = VvcNalContext::Picture {
        config: idr.config(),
        picture_header: Some(idr.picture_header()),
    };
    let mut reader = VvcAccessUnitAssembler::default();
    for (byte, width) in [(0x50, 3), (0x60, 1)] {
        for (index, n) in nals[..4].iter().enumerate() {
            assert!(reader.push(n.clone(), index).unwrap().is_none());
        }
        let bad = edited(&nals[4], |p| p[0] = byte);
        let report = VvcInspectedNal::inspect_bytes_with(bad.encode_to_bytes().unwrap(), ctx);
        let error = reader.push(bad, 4).unwrap_err();
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        let field = report.tree.find_by_path("sh_slice_type").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(
            (field.span.start.to_wire_bits(), field.span.effective_bits),
            (18, width)
        );
        assert_eq!(
            report.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
        assert!(reader.finish().unwrap().is_none());
    }
}

fn mixed_subpictures(second: Option<VvcNaluType>) -> Vec<VvcNalUnit> {
    let mut nals = subpictures(false, false, 1);
    nals[1] = edited(&nals[1], |b| b[1] |= 0x20);
    nals[2] = header(PhNut, |w| {
        w.write_bits(4, 1).unwrap(); // non-IRAP picture, intra-only, PPS 0
        w.write_bits(8, 0).unwrap();
        w.write_bits(3, 1).unwrap(); // LMCS, partition override, joint sign
    });
    if let Some(kind) = second {
        nals[4] = header(kind, |w| {
            w.write_bits(3, 1).unwrap(); // standalone PH, subpicture 1
            if kind.is_irap() {
                w.write_bit(false);
            }
            w.write_bit(false); // ALF
            w.write_bits(3, 0b011).unwrap(); // local empty RPL pair
            w.write_bits(3, 0b100).unwrap(); // QP delta and SAO
            end_two_tiles(w);
        });
    }
    nals
}

#[test]
fn mixed_subpictures_never_promote_a_partial_idr_to_random_access() {
    // A mixed PPS requires at least two different VCL types.
    assert!(VvcAccessUnit::try_new(None, mixed_subpictures(None)).is_err());
    assert!(VvcAccessUnit::try_new(None, mixed_subpictures(Some(CraNut))).is_err());
    let mut nals = mixed_subpictures(Some(TrailNut));
    let au = VvcAccessUnit::try_new(None, nals.clone()).unwrap();
    inspect(&au);
    assert_eq!(au.slices()[0].nal_unit_type, IdrNLp);
    assert_eq!(au.slices()[1].nal_unit_type, TrailNut);
    // D.6.2: only subpicture 1 is TRAIL. The first VCL is an IDR
    // belonging to subpicture 3, outside that indication's scope.
    for (id, accepted) in [(1, true), (3, false)] {
        let mut scoped = nals.clone();
        scoped.insert(4, prefix(0, vec![133, 4, 0x5a, (id << 6) | 0x20, 145, 0]));
        assert_eq!(VvcAccessUnit::try_new(None, scoped).is_ok(), accepted);
    }
    let mut whole = nals.clone();
    whole.insert(4, prefix(0, vec![145, 0]));
    assert!(VvcAccessUnit::try_new(None, whole).is_err());
    assert_eq!(au.random_access(), VvcRandomAccess::None);
    assert!(!au.can_start_stream());
    assert!(
        crate::output::VvcOutputOrder::default()
            .observe(&au, ())
            .is_err()
    );
    let aud = au.make_aud().unwrap();
    assert!(matches!(aud.syntax(), VvcSyntax::Aud(a) if !a.aud_irap_or_gdr_flag));
    nals.insert(0, aud);
    let plan = VvcIndependentSubBitstream::for_config(
        au.config(),
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        nals.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    let original: Vec<_> = nals.iter().cloned().map(|n| (n, ())).collect();
    let projected = plan.extract_au(original).unwrap();
    assert_eq!(projected[0].0, nals[0]);
    assert_eq!(projected[0].1, VvcExtractionSource::Original(()));
    assert!(VvcAccessUnit::try_new(None, nals).is_ok());
}

#[test]
fn subpicture_ids_resolve_before_local_addresses_and_cannot_alias() {
    for in_pps in [false, true] {
        for multiple in [false, true] {
            let nals = subpictures(in_pps, multiple, 1);
            let au = VvcAccessUnit::try_new(None, nals.clone()).unwrap();
            inspect(&au);
            let sps = VvcSequenceHeader::inspect_bytes(nals[0].payload().clone());
            assert_eq!(&sps.parsed.unwrap(), au.config().sequence());
            assert_coverage(&sps.tree, nals[0].payload().len());
            let layout = au.config().sequence().subpictures.as_ref().unwrap();
            assert_eq!(layout.regions[1].bounds(), [0, 1, 2, 2]);
            assert_eq!(
                au.config().picture().address_count(),
                if multiple { 4 } else { 2 }
            );
            for (i, sh) in au.slices().iter().enumerate() {
                assert_eq!(sh.picture_address(), i as u32);
                assert_eq!(
                    sh.sh_subpic_id,
                    Some(if i < au.slices().len() / 2 { 3 } else { 1 })
                );
                assert_eq!(sh.sh_slice_address, multiple.then_some(i as u32 % 2));
            }
            let invalid = edited(&nals[3], |b| b[0] &= !0x60);
            let report = VvcSliceHeader::inspect_bytes_with(
                invalid.payload().clone(),
                VvcSliceContext {
                    config: au.config(),
                    picture_header: Some(au.picture_header()),
                    kind: IdrNLp,
                    temporal_id: 0,
                },
            );
            assert!(report.parsed.is_err());
            let field = report.tree.find_by_path("ebsp.rbsp.sh_subpic_id").unwrap();
            assert_eq!(field.span.start, BitPos::new(0, 1));
            assert_eq!(field.span.end, BitPos::new(0, 3));
            assert_eq!(field.status, NodeStatus::Invalid);
        }
        let duplicate = subpictures(in_pps, false, 3);
        let e = VvcAccessUnit::try_new(None, duplicate).unwrap_err();
        assert!(
            matches!(e, VvcCodecError::InvalidField {field, value: 3} if field == if in_pps { "pps_subpic_id" } else { "sps_subpic_id" })
        );
    }
}

#[test]
fn wpp_counts_tile_specific_rows_in_rectangles_raster_runs_and_split_tiles() {
    let nals = two_slices();
    let sync = edited(&nals[0], |b| b[10] |= 0x08);
    for (raster, bits) in [(false, 0b011), (true, 0)] {
        let pps = grid_pps(&nals[1], |w| {
            w.write_bits(3, 0b111).unwrap(); // two columns one CTU each
            w.write_ue(1).unwrap(); // one tile row two CTUs tall
            w.write_bits(if raster { 2 } else { 3 }, bits).unwrap();
        });
        let slice = |wpp: bool| {
            let mut w = MsbBitWriter::new();
            w.write_bit(false);
            if raster {
                w.write_bit(false);
                w.write_ue(1).unwrap(); // two tiles
            }
            w.write_bits(6, 0b001001).unwrap(); // IRAP, ALF, QP, SAO, dep quant
            w.write_ue(0).unwrap();
            for _ in 0..if wpp { 3 } else { 1 } {
                w.write_bit(true);
            }
            w.write_rbsp_trailing_bits();
            w.write_bytes(&[0xab, 0xcd, 0xef, 0xdc, 0xba, 0xab, 0xcd, 0x80])
                .unwrap();
            VvcNalUnit::try_new(VvcNaluHeader::new(IdrNLp), w.into_ebsp_bytes()).unwrap()
        };
        for wpp in [false, true] {
            let sps = if wpp { sync.clone() } else { nals[0].clone() };
            let au =
                VvcAccessUnit::try_new(None, vec![sps, pps.clone(), nals[2].clone(), slice(wpp)])
                    .unwrap();
            inspect(&au);
            let offsets = &au.slices()[0].controls.sh_entry_point_offset_minus1;
            assert_eq!(offsets, &vec![1; if wpp { 3 } else { 1 }]);
        }
    }
    let pps = grid_pps(&nals[1], |w| {
        w.write_bits(2, 3).unwrap();
        w.write_ue(1).unwrap();
        w.write_ue(1).unwrap(); // one tile 2 x 2
        w.write_bit(false);
        w.write_ue(1).unwrap(); // two slices
        w.write_ue(1).unwrap(); // only the first height is explicit
        w.write_ue(0).unwrap();
    });
    let mut units = vec![sync, pps, nals[2].clone()];
    for address in 0..2 {
        units.push(header(IdrNLp, |w| {
            w.write_bits(2, address).unwrap();
            w.write_bits(6, 0b001001).unwrap();
        }));
    }
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    inspect(&au);
    let slices = au
        .config()
        .picture()
        .grid
        .as_ref()
        .unwrap()
        .rectangular_slices();
    assert_eq!(slices[1].top_in_ctus, 1);
    assert_eq!(slices[1].height_in_ctus, 1);
    assert!(
        au.slices()
            .iter()
            .all(|s| s.controls.sh_entry_point_offset_minus1.is_empty())
    );
}

#[test]
fn rectangular_tile_deltas_preserve_the_signalled_order_and_reject_overlaps() {
    let nals = two_slices();
    let pps = |second| {
        grid_pps(&nals[1], |w| {
            w.write_bits(7, 0b1111010).unwrap(); // 2 x 2 tiles, rectangular
            w.write_ue(3).unwrap();
            w.write_bit(true);
            w.write_bits(2, 3).unwrap(); // address zero covers tile zero
            w.write_se(2).unwrap();
            w.write_ue(0).unwrap(); // tile two is in the final row
            w.write_se(second).unwrap();
            w.write_ue(0).unwrap(); // tile one is in the final column
            w.write_se(2).unwrap(); // inferred last slice covers tile three
        })
    };
    let good = pps(-1);
    let mut units = vec![nals[0].clone(), good, nals[2].clone()];
    for address in 0..4 {
        units.push(header(IdrNLp, |w| {
            w.write_bits(3, address).unwrap();
            w.write_bits(6, 0b001001).unwrap();
        }));
    }
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    inspect(&au);
    let grid = au.config().picture().grid.as_ref().unwrap();
    assert_eq!(grid.pps_tile_idx_delta_val, [Some(2), Some(-1), Some(2)]);
    assert_eq!(
        grid.rectangular_slices()
            .iter()
            .map(|r| r.first_tile)
            .collect::<Vec<_>>(),
        [0, 2, 1, 3]
    );
    // The bottom-right tile is unoccupied but both neighbours are missing.
    let gap = grid_pps(&nals[1], |w| {
        w.write_bits(7, 0b1111010).unwrap();
        w.write_ue(3).unwrap();
        w.write_bits(3, 7).unwrap();
        w.write_se(3).unwrap();
    });
    let invalid =
        VvcPictureParameters::inspect_bytes_with(gap.payload().clone(), au.config().sequence());
    assert!(invalid.parsed.is_err());
    assert_eq!(
        invalid
            .tree
            .find_by_path("rbsp.tile_grid.next_tile[0].pps_tile_idx_delta_val")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    for delta in [0, -2, 2] {
        let bad = pps(delta);
        let report =
            VvcPictureParameters::inspect_bytes_with(bad.payload().clone(), au.config().sequence());
        let err = VvcConfig::try_new(None, nals[0].clone(), bad).unwrap_err();
        assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
        let field = report
            .tree
            .find_by_path("rbsp.tile_grid.next_tile[1].pps_tile_idx_delta_val")
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(
            report.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
    }
}

fn extended_sps(profile: u64, depth_minus8: u64, tools: u64) -> VvcNalUnit {
    let source = &two_slices()[0];
    header(SpsNut, |w| {
        copy(w, source, 16..32);
        w.write_bits(7, profile).unwrap();
        copy(w, source, 39..97);
        w.write_ue(depth_minus8).unwrap();
        copy(w, source, 100..898);
        w.write_bits(9, 0b1_1_0000000).unwrap();
        w.write_bits(5, tools).unwrap();
    })
}

#[test]
fn profile_table_a1_distinguishes_extension_presence_from_enabled_tools() {
    use crate::access::constraints::BoundConstraints;

    let check = |profile, depth, tools| {
        let payload = extended_sps(profile, depth, tools).payload().clone();
        let recorded = VvcSequenceHeader::inspect_bytes(payload.clone());
        let seq = VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(payload)).unwrap();
        assert_eq!(recorded.parsed.unwrap(), seq);
        BoundConstraints::new(&seq, None)
            .single
            .check_slice(IdrNLp, true, true)
    };
    for profile in [2, 10, 66] {
        check(profile, 4, 0).unwrap();
        for tool in [1, 2, 4, 8, 16] {
            assert!(matches!(
                check(profile, 4, tool),
                Err(VvcCodecError::InvalidPicture {
                    reason: "profile excludes SPS range extension tools"
                })
            ));
        }
    }
    for profile in [34, 42, 98] {
        check(profile, 4, 31).unwrap();
        assert!(check(profile, 5, 0).is_err());
    }
    for profile in [35, 43, 99] {
        check(profile, 8, 31).unwrap();
    }
}

#[test]
fn range_extension_uses_the_bit_depth_and_controls_both_slice_fields() {
    let mut units = two_slices();
    let bad = VvcSequenceHeader::inspect_bytes(extended_sps(34, 2, 31).payload().clone());
    assert!(bad.parsed.is_err());
    assert_eq!(
        bad.tree
            .find_by_path("rbsp.sps_range_extension_flag")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    units[0] = extended_sps(34, 4, 31);
    let sps = VvcSequenceHeader::inspect_bytes(units[0].payload().clone());
    assert!(
        sps.parsed
            .unwrap()
            .range_extension
            .unwrap()
            .sps_extended_precision_flag
    );
    assert_coverage(&sps.tree, units[0].payload().len());
    for unit in &mut units[3..] {
        *unit = header(IdrNLp, |w| {
            copy(w, unit, 16..24);
            w.write_bits(4, 0b1111).unwrap();
            copy(w, unit, 24..26);
        });
    }
    for (profile, expected) in [
        (1, "sps_bitdepth_minus8 exceeds profile limit"),
        (2, "profile excludes SPS range extension tools"),
    ] {
        let mut invalid = units.clone();
        invalid[0] = edited(&invalid[0], |s| s[2] = profile << 1);
        assert!(matches!(VvcAccessUnit::try_new(None,invalid),
            Err(VvcCodecError::InvalidPicture{ reason }) if reason==expected));
    }
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    inspect(&au);
    for s in au.slices() {
        assert_eq!(s.controls.sh_ts_residual_coding_rice_idx_minus1, Some(7));
        assert_eq!(s.controls.sh_reverse_last_sig_coeff_flag, Some(true));
    }
}

fn scaled(source: &VvcNalUnit, offsets: [i64; 4], wrap: Option<u64>) -> VvcNalUnit {
    header(PpsNut, |w| {
        copy(w, source, 16..56);
        w.write_bit(true);
        for v in offsets {
            w.write_se(v).unwrap();
        }
        copy(w, source, 57..83);
        w.write_bit(wrap.is_some());
        if let Some(offset) = wrap {
            w.write_ue(offset).unwrap();
        }
        copy(w, source, 84..95);
    })
}

#[test]
fn bdof_control_in_the_sps_disables_refinement_when_the_picture_omits_the_flag() {
    for control in [None, Some(false), Some(true)] {
        let mut units = two_slices();
        units[0] = header(SpsNut, |w| {
            copy(w, &units[0], 16..862);
            w.write_bit(control.is_some());
            if let Some(control) = control {
                w.write_bit(control);
            }
            copy(w, &units[0], 863..899);
        });
        let au = VvcAccessUnit::try_new(None, units).unwrap();
        inspect(&au);
        let sps = au.config().sequence();
        let ph = au.picture_header();
        assert_eq!(sps.sps_bdof_enabled_flag, control.is_some());
        assert_eq!(sps.sps_bdof_control_present_in_ph_flag, control);
        assert_eq!(ph.ph_bdof_disabled_flag, None);
        assert_eq!(ph.bdof_disabled(sps), control != Some(false));
    }
}

#[test]
fn crei_uses_inferred_dmvr_and_the_active_pps_not_sps_wraparound_permission() {
    // As in two_slices(), only the header syntax is significant here.
    let original = two_slices();
    let slice = |kind: VvcNaluType, address| {
        header(kind, |w| {
            w.write_bits(2, address).unwrap();
            if kind.is_irap() {
                w.write_bit(false);
            }
            w.write_bit(false); // ALF
            w.write_bits(3, 0b011).unwrap(); // two empty local lists
            w.write_bits(6, 0b100111).unwrap(); // QP, SAO, dep quant, entry point
        })
    };
    for control in [None, Some(false), Some(true)] {
        let sps = header(SpsNut, |w| {
            copy(w, &original[0], 16..858);
            w.write_bit(true);
            copy(w, &original[0], 859..864);
            w.write_bit(control.is_some());
            if let Some(control) = control {
                w.write_bit(control);
            }
            copy(w, &original[0], 865..899);
        });
        let mut cra = vec![
            sps,
            original[1].clone(),
            prefix(0, vec![207, 0]),
            nal(PhNut, &[0x88, 0x21, 0x80]),
            slice(CraNut, 0),
            slice(CraNut, 1),
        ];
        let mut reader = VvcAccessUnitAssembler::default();
        let push = super::sei_declarations::single;
        push(&mut reader, &cra).unwrap();
        let mut rasl = vec![
            nal(PhNut, &[0x10, 0x23]),
            slice(RaslNut, 0),
            slice(RaslNut, 1),
        ];
        // I slices omit the PH flag. An enabled SPS with no per-picture
        // control is the only case in which the inferred value is zero.
        assert_eq!(
            push(&mut reader.clone(), &rasl),
            if control == Some(false) {
                Err(0)
            } else {
                Ok(())
            }
        );
        if control != Some(false) {
            let pps = scaled(&original[1], [0; 4], Some(14));
            rasl.insert(0, pps.clone());
            assert_eq!(push(&mut reader.clone(), &rasl), Err(0));
            cra[1] = pps;
            let mut fresh = VvcAccessUnitAssembler::default();
            push(&mut fresh, &cra).unwrap();
            assert_eq!(push(&mut fresh, &rasl[1..]), Err(0));
        }
    }
}

#[test]
fn scaling_offsets_and_wraparound_are_checked_in_chroma_and_block_units() {
    let mut units = two_slices();
    units[0] = header(SpsNut, |w| {
        copy(w, &units[0], 16..858);
        w.write_bit(true);
        copy(w, &units[0], 859..899);
    });
    let pps = units[1].clone();
    units[1] = scaled(&pps, [-960, 63, 47, 0], Some(14));
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    inspect(&au);
    let p = au.config().picture();
    assert_eq!(p.pps_scaling_win_left_offset, Some(-960));
    assert_eq!(p.pps_scaling_win_right_offset, Some(63));
    assert_eq!(p.pps_pic_width_minus_wraparound_offset, Some(14));
    for (offsets, wrap, name) in [
        ([-961, 0, 0, 0], 14, "pps_scaling_win_left_offset"),
        ([32, 32, 0, 0], 14, "pps_scaling_win_right_offset"),
        ([0, 0, 48, 0], 14, "pps_scaling_win_top_offset"),
        ([0, 0, -720, -1], 14, "pps_scaling_win_bottom_offset"),
        ([0; 4], 15, "pps_pic_width_minus_wraparound_offset"),
    ] {
        let bad = scaled(&pps, offsets, Some(wrap));
        let report =
            VvcPictureParameters::inspect_bytes_with(bad.payload().clone(), au.config().sequence());
        assert!(report.parsed.is_err());
        let node = report.tree.find_by_path(&format!("rbsp.{name}")).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn reference_geometry_uses_inferred_windows_and_checks_resampling_ratios() {
    let units = two_slices();
    let geometry = |sps, pps| {
        VvcConfig::try_new(None, sps, pps)
            .unwrap()
            .reference_geometry()
    };
    let with_offsets = |v| geometry(units[0].clone(), scaled(&units[1], v, None));
    let base = geometry(units[0].clone(), units[1].clone());
    assert_eq!(base.coded_size(), (128, 96));
    assert_eq!(base.window_size(), [128, 96]);
    assert!(base.collocated_compatible(base));
    let shifted = with_offsets([1, -1, -2, 2]);
    assert_eq!(
        base.reference_scale(shifted, true).unwrap(),
        VvcReferenceScale {
            x: 1 << 14,
            y: 1 << 14,
            constraints_active: true,
            translation: Some([2, -4]),
        }
    );
    assert_eq!(
        shifted.reference_scale(base, true).unwrap().translation,
        Some([-2, 4])
    );
    assert_eq!(
        base.reference_scale(base, true).unwrap().translation,
        Some([0, 0])
    );
    assert_eq!(
        with_offsets([1, 0, 0, 0])
            .reference_scale(base, true)
            .unwrap()
            .translation,
        None
    );
    assert!(!base.collocated_compatible(shifted));
    let no_rpr = header(SpsNut, |w| {
        copy(w, &units[0], 16..65);
        w.write_bit(false);
        copy(w, &units[0], 67..899);
    });
    let no_rpr = geometry(no_rpr, units[1].clone());
    assert!(no_rpr.reference_scale(shifted, true).is_err());
    assert!(no_rpr.reference_scale(shifted, false).is_ok());
    assert!(
        !no_rpr
            .reference_scale(base, true)
            .unwrap()
            .constraints_active
    );
    let crop = header(SpsNut, |w| {
        copy(w, &units[0], 16..95);
        w.write_bit(true);
        for offset in [1, 2, 3, 4] {
            w.write_ue(offset).unwrap();
        }
        copy(w, &units[0], 96..899);
    });
    let cfg = VvcConfig::try_new(None, crop, units[1].clone()).unwrap();
    assert_eq!((cfg.width(), cfg.height()), (122, 82));
    assert_eq!(cfg.reference_geometry(), with_offsets([1, 2, 3, 4]));
    assert_eq!(cfg.reference_geometry().window_size(), [122, 82]);
    assert_eq!(
        with_offsets([1, 0, 0, 0])
            .reference_scale(base, true)
            .unwrap()
            .x,
        16644
    );
    assert_eq!(
        base.reference_scale(with_offsets([56, 0, 0, 0]), true)
            .unwrap()
            .x,
        2048
    );
    for offsets in [[57, 0, 0, 0], [-5, 0, 0, 0], [0, 0, 0, -49]] {
        assert!(base.reference_scale(with_offsets(offsets), true).is_err());
    }
    assert!(
        base.reference_scale(with_offsets([-4, 0, 0, 0]), true)
            .is_ok()
    );
    let seq = vtm();
    let larger_ctus = geometry(seq[1].clone(), seq[2].clone());
    assert!(!larger_ctus.collocated_compatible(base));
    assert!(
        !larger_ctus
            .reference_scale(base, true)
            .unwrap()
            .constraints_active
    );
    let sub = subpictures(false, false, 1);
    let sub = geometry(sub[0].clone(), sub[1].clone());
    assert!(sub.reference_scale(base, true).unwrap().constraints_active);
    assert_eq!(sub.reference_scale(base, true).unwrap().translation, None);
    assert!(!sub.collocated_compatible(base));
}

#[test]
fn sparse_extra_header_bits_and_reserved_extensions_obey_their_independent_bounds() {
    let mut units = two_slices();
    let sps = |length| {
        header(SpsNut, |w| {
            copy(w, &units[0], 16..107);
            w.write_bits(2, length).unwrap();
            w.write_bits(8, 0x81).unwrap();
            w.write_bits(2, 2).unwrap();
            w.write_bits(16, 0x2004).unwrap();
            copy(w, &units[0], 111..898);
            w.write_bits(9, 0b1_0000_0001).unwrap();
            w.write_bits(25, 3).unwrap();
        })
    };
    let bad = VvcSequenceHeader::inspect_bytes(sps(3).payload().clone());
    assert!(bad.parsed.is_err());
    assert_eq!(
        bad.tree
            .find_by_path("rbsp.sps_num_extra_ph_bytes")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    units[0] = sps(1);
    let report = VvcSequenceHeader::inspect_bytes(units[0].payload().clone());
    assert_eq!(report.parsed.unwrap().extension_data_bits, 25);
    assert_coverage(&report.tree, units[0].payload().len());
    let field = report
        .tree
        .find_by_path("rbsp.sps_extension_data_flag")
        .unwrap();
    assert_eq!(field.span.effective_bits, 25);
    units[2] = header(PhNut, |w| {
        copy(w, &units[2], 16..29);
        w.write_bits(2, 2).unwrap();
        copy(w, &units[2], 29..32);
    });
    for unit in &mut units[3..5] {
        *unit = header(IdrNLp, |w| {
            copy(w, unit, 16..18);
            w.write_bits(2, 1).unwrap();
            copy(w, unit, 18..26);
        });
    }
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    inspect(&au);
    assert_eq!(au.picture_header().ph_extra_bit, [true, false]);
    assert_eq!(au.slices()[1].sh_extra_bit, [false, true]);
}

#[test]
fn picture_level_filters_qp_lists_and_extensions_keep_their_signalling_site() {
    let mut nals = two_slices();
    nals[1] = header(PpsNut, |w| {
        copy(w, &nals[1], 16..86);
        w.write_bit(true); // chroma tool offsets
        w.write_se(0).unwrap();
        w.write_se(0).unwrap();
        w.write_bit(true); // joint CbCr
        w.write_se(-2).unwrap();
        w.write_bit(false); // no slice offsets
        w.write_bit(true); // CU offset list
        w.write_ue(1).unwrap();
        for offset in [-12, 1, -2, 3, 12, 7] {
            w.write_se(offset).unwrap();
        }
        w.write_bits(4, 0b1111).unwrap(); // DBF override, disabled in PPS, in PH
        w.write_bits(6, 0b111111).unwrap(); // RPL, SAO, ALF, QP, PH & SH extension
        w.write_bits(4, 0b1010).unwrap(); // extension flag and three reserved bits
    });
    nals[2] = header(PhNut, |w| {
        copy(w, &nals[2], 16..29);
        w.write_bits(11, 0b10011110000).unwrap(); // one luma ALF APS, id 7
        w.write_bit(false); // LMCS
        w.write_bits(3, 0b011).unwrap(); // local L0 and L1, empty
        w.write_bit(true); // partition override
        for value in [1, 1, 2, 3, 2, 0] {
            w.write_ue(value).unwrap();
        }
        w.write_ue(8).unwrap(); // maximum chroma offset subdivision
        w.write_se(-4).unwrap();
        w.write_bits(3, 0b110).unwrap(); // joint CbCr sign, SAO Y only
        w.write_bit(true); // DBF override, re-enabled without a disabled bit
        for offset in [-12, 12, 0, 4, -4, 8] {
            w.write_se(offset).unwrap();
        }
        w.write_ue(2).unwrap();
        w.write_bits(16, 0xcafe).unwrap();
    });
    for i in 0..2 {
        nals[3 + i] = header(IdrNLp, |w| {
            w.write_bits(3, (i as u64) << 1).unwrap(); // address, no prior output suppression
            w.write_bit(true); // CU chroma offset enabled
            w.write_bit(true); // dependent quantization
            w.write_ue(1).unwrap();
            w.write_bits(8, 0xee).unwrap();
            w.write_bits(2, 3).unwrap(); // one two-byte subset before the rest
        });
    }
    assert!(matches!(
        VvcAccessUnit::try_new(None, nals.clone()),
        Err(VvcCodecError::MissingParameterSet { id: 7, .. })
    ));
    let alf = vtm()[4].clone();
    nals.insert(2, alf.clone());
    let unit = VvcAccessUnit::try_new(None, nals).unwrap();
    inspect(&unit);
    assert!(unit.references_aps(&alf));
    let pps = unit.config().picture();
    assert_eq!(pps.pps_cr_qp_offset_list, [1, 12]);
    assert_eq!(pps.pps_joint_cbcr_qp_offset_list, [-2, 7]);
    assert_eq!(pps.extension_data_bits, 3);
    let ph = unit.picture_header();
    assert_eq!(ph.ph_alf_aps_id_luma, [7]);
    assert_eq!(ph.ph_qp_delta, Some(-4));
    // H.266 D.12.14. Both slices inherit the PH delta.
    assert_eq!(
        unit.output_signals().optimization.unwrap().pic_quant,
        26 + pps.pps_init_qp_minus26 - 4
    );
    assert_eq!(ph.ph_cu_chroma_qp_offset_subdiv_intra_slice, Some(8));
    assert_eq!(ph.ph_log2_diff_max_tt_min_qt_intra_slice_luma, Some(3));
    assert_eq!(ph.ph_max_mtt_hierarchy_depth_intra_slice_chroma, Some(0));
    assert_eq!(ph.ph_sao_luma_enabled_flag, Some(true));
    assert_eq!(ph.ph_sao_chroma_enabled_flag, Some(false));
    assert_eq!(ph.ph_deblocking_filter_disabled_flag, None);
    assert_eq!(ph.ph_cr_tc_offset_div2, Some(8));
    assert_eq!(
        ph.ph_extension_data_byte.as_deref(),
        Some(&[0xca, 0xfe][..])
    );
    for sh in unit.slices() {
        assert!(sh.controls.lists.is_empty());
        assert_eq!(sh.reference_lists(ph).len(), 2);
        assert_eq!(sh.sh_alf_enabled_flag, None);
        assert_eq!(sh.controls.sh_qp_delta, None);
        assert_eq!(sh.controls.sh_sao_luma_used_flag, None);
        assert_eq!(sh.controls.sh_deblocking_params_present_flag, None);
        assert_eq!(sh.controls.sh_cu_chroma_qp_offset_enabled_flag, Some(true));
        assert_eq!(
            sh.controls.sh_slice_header_extension_data_byte.as_deref(),
            Some(&[0xee][..])
        );
    }
}

fn weighted_sps(source: &VvcNalUnit) -> VvcNalUnit {
    header(SpsNut, |w| {
        copy(w, source, 16..233);
        // Weighted P and B, no long-term or IDR RPL, both SPS lists empty.
        w.write_bits(6, 0b110011).unwrap();
        copy(w, source, 858..899);
    })
}

fn write_weights(w: &mut MsbBitWriter, in_ph: bool, chroma_offset: i64) {
    w.write_ue(4).unwrap();
    w.write_se(-4).unwrap();
    if in_ph {
        w.write_ue(1).unwrap();
    }
    w.write_bits(2, 3).unwrap();
    for v in [-128, 127, 0, -512, 1, chroma_offset] {
        w.write_se(v).unwrap();
    }
    if in_ph {
        w.write_ue(1).unwrap();
    }
    w.write_bits(2, 0b10).unwrap();
    w.write_se(1).unwrap();
    w.write_se(-1).unwrap();
}

fn weighted(in_ph: bool, chroma_offset: i64) -> Vec<VvcNalUnit> {
    let mut nals = two_slices();
    nals[0] = weighted_sps(&nals[0]);
    nals[1] = header(PpsNut, |w| {
        copy(w, &nals[1], 16..81);
        w.write_bits(2, 3).unwrap();
        copy(w, &nals[1], 83..88);
        w.write_bits(3, 0b100).unwrap(); // RPL in PH
        w.write_bit(in_ph);
        w.write_bits(4, 0).unwrap();
    });
    nals[2] = header(PhNut, |w| {
        w.write_bits(5, 0b00101).unwrap(); // inter only, PPS 0
        w.write_bits(8, 2).unwrap();
        w.write_bit(false); // LMCS
        for negative in [true, false] {
            w.write_ue(1).unwrap();
            w.write_ue(0).unwrap();
            w.write_bit(negative);
        }
        w.write_bits(6, 0b010000).unwrap(); // temporal MVP with collocated L1
        if in_ph {
            write_weights(w, true, chroma_offset);
        }
        w.write_bit(true); // joint CbCr sign
    });
    for i in 0..2 {
        nals[3 + i] = header(TrailNut, |w| {
            w.write_bits(2, i as u64).unwrap();
            w.write_ue(0).unwrap(); // B
            w.write_bit(false); // ALF
            if !in_ph {
                write_weights(w, false, chroma_offset);
            }
            w.write_se(0).unwrap();
            w.write_bits(2, 0).unwrap(); // SAO
            end_two_tiles(w);
        });
    }
    nals
}

#[test]
fn prediction_weight_tables_share_signed_bounds_with_distinct_header_sites() {
    for in_ph in [false, true] {
        let au = VvcAccessUnit::try_new(None, weighted(in_ph, 508)).unwrap();
        inspect(&au);
        let ph = au.picture_header();
        assert_eq!(ph.ph_collocated_from_l0_flag, Some(false));
        for sh in au.slices() {
            assert_eq!(sh.active_counts(), [1, 1]);
            assert_eq!(sh.collocated_reference(ph), Some((1, 0)));
            assert_eq!(sh.reference_lists(ph), ph.lists);
            assert_eq!(sh.controls.weights.is_none(), in_ph);
            assert_eq!(ph.weights.is_some(), in_ph);
            let table = ph
                .weights
                .as_deref()
                .or(sh.controls.weights.as_deref())
                .unwrap();
            assert_eq!(table.delta_chroma_log2_weight_denom, Some(-4));
            assert_eq!(table.delta_luma_weight_l0, [Some(-128)]);
            assert_eq!(table.delta_chroma_offset_l0, [Some([-512, 508])]);
            assert_eq!(table.luma_offset_l1, [Some(-1)]);
            assert_eq!(table.delta_chroma_weight_l1, [None]);
            assert!(table.check_active([2, 1]).is_err());
            let mut full = table.clone();
            full.delta_luma_weight_l0 = vec![Some(0); 9];
            full.delta_chroma_weight_l0 = vec![Some([0; 2]); 9];
            assert!(full.check_active([8, 0]).is_ok()); // Exactly 24 active flags.
            assert!(full.check_active([8, 1]).is_err()); // 25 across L0 and L1.
        }
        let bad = weighted(in_ph, 509);
        let e = VvcAccessUnit::try_new(None, bad.clone()).unwrap_err();
        let cfg = VvcConfig::try_new(None, bad[0].clone(), bad[1].clone()).unwrap();
        let (tree, err, root) = if in_ph {
            let r = VvcPictureHeader::inspect_bytes_with(bad[2].payload().clone(), &cfg);
            (r.tree, r.parsed.unwrap_err(), "rbsp")
        } else {
            let ph = VvcPictureHeader::inspect_bytes_with(bad[2].payload().clone(), &cfg)
                .parsed
                .unwrap();
            let r = VvcSliceHeader::inspect_bytes_with(
                bad[3].payload().clone(),
                VvcSliceContext {
                    config: &cfg,
                    picture_header: Some(&ph),
                    kind: TrailNut,
                    temporal_id: 0,
                },
            );
            (r.tree, r.parsed.unwrap_err(), "ebsp.rbsp.slice_controls")
        };
        assert_eq!(e.to_string(), err.to_string());
        let field = tree
            .find_by_path(&format!(
                "{root}.pred_weight_table.l0_weight[0].component[1].delta_chroma_offset_l0"
            ))
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    }
}

fn zero_reference_vps(zero: bool) -> VvcNalUnit {
    // VTM grouped PTLs and DPB with the lower picture as the sole
    // reference layer, vps_ols_mode_idc=0 and a 128x128 DPB bound.
    let mut bytes = vec![
        0x10, 0x40, 0, 0x58, 0, 0x60, 0x02, 0x33, 0x80, 0, 0x22, 0x33, 0xc0, 0, 0x8a, 0x15, 1, 2,
        2, 5, 0x64,
    ];
    if !zero {
        bytes[3] |= 1;
    }
    let vps = VvcNalUnit::try_new(VvcNaluHeader::new(VpsNut), bytes.into()).unwrap();
    let video = VvcVideoParameters::inspect_bytes(vps.payload().clone())
        .parsed
        .unwrap();
    assert_eq!(
        video.additional_layers[0].references[0].vps_max_tid_il_ref_pics_plus1,
        Some(u8::from(!zero))
    );
    vps
}

fn linked_subpictures(mut units: Vec<VvcNalUnit>) -> Vec<VvcNalUnit> {
    // subpictures(false, false, 1) adds 16 bits before the IDR RPL
    // flag compared to linked_sps. Insert the inter-layer flag there.
    units[0] = header(SpsNut, |w| {
        w.write_bits(8, 1).unwrap();
        copy(w, &units[0], 24..252);
        w.write_bit(false);
        copy(w, &units[0], 252..915);
    });
    units
}

#[test]
fn zero_reference_mixed_bound_picture_checks_the_actual_irap_slice() {
    for zero in [false, true] {
        let vps = zero_reference_vps(zero);
        let mut units = linked_subpictures(mixed_subpictures(Some(TrailNut)));
        units.insert(0, vps.clone());
        let config =
            VvcConfig::try_new(Some(vps.clone()), units[1].clone(), units[2].clone()).unwrap();
        let mut selected = VvcAccessUnitAssembler::default()
            .with_operating_point(VvcOperatingPoint::try_new(0, 0).unwrap());
        for (i, n) in units.iter().take(4).enumerate() {
            selected.push(n.clone(), i).unwrap();
        }
        let slice = selected.push(units[4].clone(), 4);
        assert_eq!(slice.is_err(), zero, "{slice:?}");
        if !zero {
            selected.push(units[5].clone(), 5).unwrap();
            selected.finish().unwrap().unwrap();
        }
        let ph = VvcPictureHeader::decode_wire_with(
            &mut ByteReader::from_bytes(units[3].payload().clone()),
            &config,
        )
        .unwrap();
        for (index, n) in units[4..].iter().enumerate() {
            let ctx = VvcSliceContext {
                config: &config,
                kind: n.header().nal_unit_type,
                temporal_id: 0,
                picture_header: Some(&ph),
            };
            let mut bytes = ByteReader::from_bytes(n.payload().clone());
            let direct = VvcSliceHeader::decode_wire_with(&mut bytes, ctx);
            let (inspected, rem) = VvcSliceHeader::inspect_prefix_with(n.payload().clone(), ctx);
            assert_eq!(direct.is_err(), zero && index == 0);
            assert_eq!(
                direct.map_err(|e| e.to_string()),
                inspected.parsed.map_err(|e| e.to_string())
            );
            assert_eq!(bytes.remaining(), rem.len());
        }
        let mut first = linked_subpictures(subpictures(false, false, 1));
        first.insert(0, vps);
        first.insert(0, nal(AudNut, &[0x88]));
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in first.into_iter().enumerate() {
            reader.push(n, i).unwrap();
        }
        reader
            .finish_access_unit_tracked(|_| {}, Err)
            .unwrap()
            .unwrap();
        for (i, n) in units.into_iter().enumerate().skip(2) {
            reader.push(n, i).unwrap();
        }
        let mut at = None;
        let result = reader.finish_access_unit_tracked(|&tag| at = Some(tag), Err);
        assert_eq!(result.is_err(), zero, "{:?}", result.err());
        if zero {
            assert_eq!(at, Some(4));
        }
    }
}

#[test]
fn zero_reference_mixed_external_requires_two_distinct_slice_types() {
    for zero in [false, true] {
        let vps = zero_reference_vps(zero);
        let units = mixed_subpictures(Some(TrailNut));
        let plan = VvcIndependentSubBitstream::try_new(
            &vps,
            VvcOperatingPoint::try_new(0, 0).unwrap(),
            units.iter().map(VvcNalUnit::header),
        )
        .unwrap();
        for (indices, fail) in [(&[2, 3][..], false), (&[2, 3, 4], zero), (&[2, 4, 3], zero)] {
            let input = indices
                .iter()
                .map(|&i: &usize| (units[i].clone(), i))
                .collect();
            assert_eq!(plan.extract_au(input).is_err(), fail);
        }
    }
}

#[test]
fn zero_reference_mixed_only_uses_direct_edges_of_the_actual_layer() {
    // In OLS 2, layer 0 is an indirect dependency with a zero derived
    // count. Only layer 1 has an actual zero edge, even though OLS 1
    // also carries it up to TemporalId 2.
    let vps = edited(&nal(VpsNut, video::HIGHEST), |b| b[5] &= !8);
    let v = VvcVideoParameters::inspect_bytes(vps.payload().clone())
        .parsed
        .unwrap();
    assert_eq!(
        v.output_layer_sets[2].sublayers,
        [Some(0), Some(0), Some(3)]
    );
    assert_eq!(v.output_layer_sets[1].sublayers[1], Some(3));
    let units = mixed_subpictures(Some(TrailNut));
    for j in 0..3 {
        let layer = v.layer_id(j).unwrap();
        assert_eq!(v.layer_binding(layer).unwrap().rules.no_mixed_irap, j == 1);
        for kind in [IdrWRadl, IdrNLp, CraNut] {
            let mut nals = Vec::new();
            if j != 0 {
                nals.extend([units[2].clone(), units[4].clone()]);
            }
            for (n, ty) in units[2..].iter().zip([PhNut, kind, TrailNut]) {
                let mut h = VvcNaluHeader::new(ty);
                h.nuh_layer_id = layer;
                nals.push(VvcNalUnit::try_new(h, n.payload().clone()).unwrap());
            }
            let plan = VvcIndependentSubBitstream::try_new(
                &vps,
                VvcOperatingPoint::try_new(0, 0).unwrap(),
                nals.iter().map(VvcNalUnit::header),
            )
            .unwrap();
            let result = plan.extract_au(nals.into_iter().map(|n| (n, ())).collect());
            assert_eq!(result.is_err(), j == 1, "{j} {kind:?} {:?}", result.err());
        }
    }
}
