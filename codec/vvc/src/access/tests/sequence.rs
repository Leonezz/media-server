use super::*;
use codec_h26x::{ColourDescription, VideoSignal, vui::AspectRatioIdc};
use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader, WireCodecError};

// Two VTM streams with opposite subpicture treatment. Keep both original
// pictures on SPS 0 and signal variants of an unreferenced SPS 1.
fn subpicture_stream() -> (Vec<VvcNalUnit>, VvcNalUnit, VvcNalUnit) {
    let left =
        VvcAnnexB::decode_exact(&include_bytes!("../../../tests/vtm-subpic-half-left.vvc")[..])
            .unwrap();
    let right =
        VvcAnnexB::decode_exact(&include_bytes!("../../../tests/vtm-subpic-half-right.vvc")[..])
            .unwrap();
    let spare = |annex: &VvcAnnexB| edited(&annex.units()[0].nal, |v| v[0] |= 0x10);
    (
        left.units().iter().map(|unit| unit.nal.clone()).collect(),
        spare(&left),
        spare(&right),
    )
}

fn assembled(
    assembler: &mut VvcAccessUnitAssembler<usize>,
    units: &[VvcNalUnit],
) -> VvcCodecResult<VvcAccessUnit<usize>> {
    for (i, n) in units.iter().enumerate() {
        assert!(assembler.push(n.clone(), i)?.is_none());
    }
    Ok(assembler.finish_access_unit_tracked(|_| {}, Err)?.unwrap())
}

#[test]
fn an_unused_sps_cannot_be_redefined_in_a_cvs() {
    let (nals, old, new) = subpicture_stream();
    // An SPS identical to the external slot still counts once it occurs
    // in the bitstream. Cloned assemblers retain independent histories.
    let mut assembler = VvcAccessUnitAssembler::try_with_parameter_sets([&old]).unwrap();
    let mut idr = nals[..6].to_vec();
    idr.insert(1, old.clone());
    let first = assembled(&mut assembler, &idr).unwrap();
    assert_eq!(first.config().sps(), &nals[0]);
    let mut picture = nals[6..].to_vec();
    picture.insert(0, old);
    let repeat = assembled(&mut assembler.clone(), &picture).unwrap();
    assert_eq!(repeat.units()[0], (picture[0].clone(), 0));
    assert_eq!(repeat.config(), first.config());
    picture[0] = new.clone();
    assert!(matches!(
        assembled(&mut assembler, &picture),
        Err(VvcCodecError::InvalidPicture {
            reason: "conflicting SPS in one CVS"
        })
    ));
    // On failure even the active PPS is gone. The next IDR can recover.
    assert!(matches!(
        assembled(&mut assembler, &nals[6..]),
        Err(VvcCodecError::MissingParameterSet { kind: "PPS", .. })
    ));
    idr[1] = new;
    assert!(assembled(&mut assembler, &idr).unwrap().is_random_access());
}

#[test]
fn only_in_band_sps_units_in_the_current_cvs_participate() {
    let (nals, old, new) = subpicture_stream();
    let idr = &nals[..6];
    let mut restart = idr.to_vec();
    restart.insert(1, new.clone());
    let mut picture = nals[6..].to_vec();
    picture.insert(0, new);
    // External transport declarations do not fabricate NALs in the CVS.
    for before in [true, false] {
        let mut state = if before {
            VvcAccessUnitAssembler::try_with_parameter_sets([&old]).unwrap()
        } else {
            VvcAccessUnitAssembler::default()
        };
        assert_eq!(assembled(&mut state, idr).unwrap().units().len(), idr.len());
        if !before {
            state.supply_missing_parameters([&old]).unwrap();
        }
        let au = assembled(&mut state, &picture).unwrap();
        assert_eq!(au.into_nals(), picture);
    }
    let mut initial = idr.to_vec();
    initial.insert(1, old);
    for next in [restart.as_slice(), idr] {
        let mut state = VvcAccessUnitAssembler::default();
        assembled(&mut state, &initial).unwrap();
        // Recognise the new CVS even when its replacement arrives before
        // the IDR, or the old slot survives until a later picture.
        assembled(&mut state, next).unwrap();
        assert_eq!(
            assembled(&mut state, &picture).unwrap().into_nals(),
            picture
        );
    }
}

#[test]
fn a_physical_sps_conflict_reports_the_redefinition_before_ols_projection() {
    let (mut nals, old, new) = subpicture_stream();
    nals.insert(6, new);
    nals.insert(1, old);
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, n) in nals.into_iter().enumerate() {
        splitter.push(n, i).unwrap();
    }
    let mut source = None;
    let result = splitter.finish_tracked(|&tag| source = Some(tag), Err, |_| {});
    assert!(matches!(
        result,
        Err(VvcCodecError::InvalidPicture {
            reason: "conflicting SPS in one CVS"
        })
    ));
    assert_eq!(source, Some(7));
}

// Offsets are in the unescaped VTM SPS, as reported by trace_headers
// including the two-byte NAL header.
fn replace_tail(sps: &VvcNalUnit, at: usize, write: impl FnOnce(&mut MsbBitWriter)) -> Bytes {
    let mut b = RbspBitReader::new(sps.payload());
    let mut w = MsbBitWriter::new();
    for _ in 16..at {
        w.write_bit(b.read_bit().unwrap());
    }
    write(&mut w);
    w.write_bit(false); // sps_extension_flag
    w.write_rbsp_trailing_bits();
    w.into_ebsp_bytes()
}

fn vui(payload: &[u8]) -> Bytes {
    with_vui(&vtm()[1], 897, payload)
}

pub(super) fn with_vui(sps: &VvcNalUnit, at: usize, payload: &[u8]) -> Bytes {
    replace_tail(sps, at, |w| {
        w.write_bit(true);
        w.write_ue(payload.len() as u64 - 1).unwrap();
        w.byte_align_zero();
        w.write_bytes(payload).unwrap();
    })
}

fn checked_sps(bytes: Bytes) -> VvcSequenceHeader {
    let mut cursor = ByteReader::from_bytes(bytes.clone());
    let production = VvcSequenceHeader::decode_wire(&mut cursor).unwrap();
    let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), production);
    assert_eq!(cursor.remaining(), 0);
    assert_coverage(&report.tree, bytes.len());
    production
}

fn rejected_sps(bytes: Bytes, field: &str, status: NodeStatus) {
    let mut cursor = ByteReader::from_bytes(bytes.clone());
    let error = VvcSequenceHeader::decode_wire(&mut cursor).unwrap_err();
    let (report, rest) = VvcSequenceHeader::inspect_prefix(bytes);
    assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
    assert_eq!(cursor.remaining(), rest.len());
    let node = report
        .tree
        .find_by_path(field)
        .unwrap_or_else(|| panic!("{field} {error}"));
    assert_eq!(node.status, status, "{field} {error}");
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
}

#[test]
fn vui_applies_h274_chroma_constraints_to_the_h273_matrix_assignments() {
    use crate::VvcChromaFormat;
    use wire_codec::{cicp::CicpMatrixCoefficientsV4 as Matrix, decode_rbsp, inspect_rbsp};

    // Progressive, no aspect/overscan, BT.2020, PQ. The eight-bit matrix
    // starts at bit 23. Range and chroma location flags are both zero.
    for (payload, matrix) in [
        ([0x82, 0x12, 0x20, 0x1e, 0x40], Matrix::IptC2),
        ([0x82, 0x12, 0x20, 0x20, 0x40], Matrix::YCgCoRe),
        ([0x82, 0x12, 0x20, 0x22, 0x40], Matrix::YCgCoRo),
    ] {
        let parsed = decode_rbsp(&payload, |b| {
            VvcVuiParameters::decode(b, VvcChromaFormat::Yuv444, 5)
        })
        .unwrap();
        assert_eq!(parsed.vui_matrix_coeffs, Some(matrix));
        let report = inspect_rbsp(VvcVuiParameters::SCHEMA.root, &payload, |b| {
            VvcVuiParameters::decode(b, VvcChromaFormat::Yuv444, 5)
        });
        assert_eq!(report.parsed.unwrap(), parsed);
        let node = report
            .tree
            .find_by_path("vui_parameters.vui_matrix_coeffs")
            .unwrap();
        assert_eq!(node.span.start, BitPos::new(2, 7));
        assert_eq!(node.span.end, BitPos::new(3, 7));
        assert_eq!(node.value, SyntaxValue::UInt(u64::from(matrix.as_u8())));
        assert_eq!(
            node.value_info().unwrap().status,
            wire_codec::ValueStatus::Assigned
        );
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H273_V4)
        );
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        // The VTM sequence is 4:2:0.
        if matrix == Matrix::IptC2 {
            assert_eq!(
                checked_sps(vui(&payload)).vui.unwrap().vui_matrix_coeffs,
                Some(matrix)
            );
        } else {
            rejected_sps(
                vui(&payload),
                "rbsp.vui_payload.vui_parameters.vui_matrix_coeffs",
                NodeStatus::Invalid,
            );
        }
    }
}

#[test]
fn vui_preserves_cicp_chroma_locations_and_the_escaped_sar_coordinates() {
    let bytes = vui(&[0xbf, 0xfc, 0, 0, 0, 3, 0x84, 0x88, 4, 0xe7]);
    let v = checked_sps(bytes.clone()).vui.unwrap();
    assert_eq!(v.vui_aspect_ratio_idc, Some(AspectRatioIdc::ExtendedSAR));
    assert_eq!((v.vui_sar_width, v.vui_sar_height), (Some(0), Some(0)));
    assert_eq!(v.vui_chroma_sample_loc_type_frame, Some(6));
    assert_eq!(v.vui_chroma_sample_loc_type_bottom_field, None);
    assert_eq!(
        v.signal(),
        Some(VideoSignal {
            colour: Some(ColourDescription {
                primaries: 9,
                transfer: 16,
                matrix: 9
            }),
            full_range: true,
        })
    );
    let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
    let start = bytes.len() as u32 - 12;
    let aspect = report
        .tree
        .find_by_path("rbsp.vui_payload.vui_parameters.vui_aspect_ratio_idc")
        .unwrap();
    assert_eq!(aspect.value_info().unwrap().label, "Extended_SAR");
    let location = report
        .tree
        .find_by_path("rbsp.vui_payload.vui_parameters.vui_chroma_sample_loc_type_frame")
        .unwrap();
    assert_eq!(location.value, SyntaxValue::UInt(6));
    assert_eq!(
        location.value_info().unwrap().status,
        wire_codec::ValueStatus::Unspecified
    );
    let height = report
        .tree
        .find_by_path("rbsp.vui_payload.vui_parameters.vui_sar_height")
        .unwrap();
    assert_eq!(height.span.start, BitPos::new(start + 3, 6));
    assert_eq!(height.span.end, BitPos::new(start + 6, 6));
    assert_eq!(height.span.effective_bits, 16);
    assert!(matches!(
        report.tree.node_at_bit(BitPos::new(start + 4, 0)),
        BitHit::EmulationPreventionByte { .. }
    ));
    let cp = report
        .tree
        .find_by_path("rbsp.vui_payload.vui_parameters.vui_colour_primaries")
        .unwrap();
    assert_eq!(cp.span.start, BitPos::new(start + 7, 1));
    assert_eq!(cp.value, SyntaxValue::UInt(9));
    assert_eq!(report.tree.node_at_bit(cp.span.start), BitHit::Node(cp.id));
    assert!(
        cp.semantics()
            .refs()
            .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("7.2"))
    );

    let fields = checked_sps(vui(&[
        0x6f, 0xfc, 0, 0x10, 0, 0x0f, 0x84, 0x88, 4, 0xf3, 0x40,
    ]))
    .vui
    .unwrap();
    assert_eq!(
        (fields.vui_sar_width, fields.vui_sar_height),
        (Some(4), Some(3))
    );
    assert_eq!(fields.vui_chroma_sample_loc_type_frame, None);
    assert_eq!(fields.vui_chroma_sample_loc_type_top_field, Some(0));
    assert_eq!(fields.vui_chroma_sample_loc_type_bottom_field, Some(5));
    // H.274 §7.3 treats reserved SAR as unspecified. Inspection retains the code.
    let reserved = vui(&[0xbc, 0x44, 0x40]);
    let signal = checked_sps(reserved.clone()).vui.unwrap();
    assert_eq!(
        signal.vui_aspect_ratio_idc,
        Some(AspectRatioIdc::Reserved(17))
    );
    assert_eq!(signal.sample_size(), None);
    let report = VvcSequenceHeader::inspect_bytes(reserved);
    let aspect = report
        .tree
        .find_by_path("rbsp.vui_payload.vui_parameters.vui_aspect_ratio_idc")
        .unwrap();
    assert_eq!(aspect.value, SyntaxValue::UInt(17));
    assert_eq!(
        aspect.value_info().unwrap().status,
        wire_codec::ValueStatus::Reserved
    );

    let extension = checked_sps(vui(&[0x80, 0, 0, 0x02])).vui.unwrap();
    assert_eq!(extension.signal(), None);
    assert_eq!(extension.reserved_extension_bits, 22);
    assert_eq!(
        checked_sps(vui(&[0])).vui.unwrap().reserved_extension_bits,
        0
    );
}

#[test]
fn vui_never_borrows_an_exp_golomb_suffix_from_the_sps_extension() {
    // A complete eight-bit VUI except for a required ue(v) following the
    // final flag. The SPS extension and stop bits would otherwise spell 010.
    let bytes = vui(&[0x81]);
    let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
    assert!(matches!(
        report.parsed,
        Err(VvcCodecError::Wire(WireCodecError::UnexpectedEof { .. }))
    ));
    let node = report
        .tree
        .find_by_path("rbsp.vui_payload.vui_parameters.vui_chroma_sample_loc_type_frame")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert!(node.value_info().is_none());
    assert_eq!(node.span.end, BitPos::new(bytes.len() as u32 - 1, 0));
    assert_eq!(node.span.start, node.span.end);
    assert!(
        report
            .tree
            .find_by_path("rbsp.sps_extension_flag")
            .is_none()
    );
    for (bytes, field) in [
        (
            vui(&[0x6f, 0xfc, 0, 0x18, 0, 0x13, 0x84, 0x88, 4, 0xf3, 0x40]),
            "vui_sar_height",
        ),
        (
            vui(&[0xbf, 0xfc, 0, 0, 0, 3, 0x84, 0x88, 0, 0x67]),
            "vui_matrix_coeffs",
        ),
        (
            vui(&[0xbf, 0xfc, 0, 0, 0, 3, 0x84, 0x88, 4, 0xe2, 0x20]),
            "vui_chroma_sample_loc_type_frame",
        ),
    ] {
        rejected_sps(
            bytes,
            &format!("rbsp.vui_payload.vui_parameters.{field}"),
            NodeStatus::Invalid,
        );
    }
    rejected_sps(
        vui(&[0x80, 0]),
        "rbsp.vui_payload.vui_payload_bit_equal_to_one",
        NodeStatus::Invalid,
    );
    let whole = vui(&[0xbf, 0xfc, 0, 0, 0, 3, 0x84, 0x88, 4, 0xe7]);
    for n in whole.len() - 12..whole.len() {
        let bytes = whole.slice(..n);
        let mut cursor = ByteReader::from_bytes(bytes.clone());
        let error = VvcSequenceHeader::decode_wire(&mut cursor).unwrap_err();
        let (report, rest) = VvcSequenceHeader::inspect_prefix(bytes);
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        assert_eq!(rest.len(), cursor.remaining());
    }
}

#[test]
fn ladf_threshold_and_offsets_use_the_active_bit_depth() {
    let sps = &vtm()[1];
    let ladf = |offset, delta| {
        replace_tail(sps, 890, |w| {
            w.write_bit(true);
            w.write_bits(2, 3).unwrap();
            w.write_se(-63).unwrap();
            for i in 0..4 {
                w.write_se(if i == 3 { offset } else { i }).unwrap();
                w.write_ue(if i == 3 { delta } else { 0 }).unwrap();
            }
            w.write_bits(7, 0b010_0000).unwrap();
        })
    };
    let value = checked_sps(ladf(63, 1021));
    assert_eq!(value.sps_ladf_lowest_interval_qp_offset, Some(-63));
    assert_eq!(value.ladf_intervals.len(), 4);
    assert_eq!(
        value.ladf_intervals[3].sps_ladf_delta_threshold_minus1,
        1021
    );
    rejected_sps(
        ladf(64, 0),
        "rbsp.ladf_interval[3].sps_ladf_qp_offset",
        NodeStatus::Invalid,
    );
    rejected_sps(
        ladf(63, 1022),
        "rbsp.ladf_interval[3].sps_ladf_delta_threshold_minus1",
        NodeStatus::Invalid,
    );
}

#[test]
fn virtual_boundary_placement_uses_coded_sizes_and_pairwise_ctu_spacing() {
    let mut units = two_slices();
    let boundaries = |x: &[u64], y: &[u64]| {
        replace_tail(&units[0], 894, |w| {
            w.write_bits(2, 3).unwrap();
            for positions in [x, y] {
                w.write_ue(positions.len() as u64).unwrap();
                for &pos in positions {
                    w.write_ue(pos).unwrap();
                }
            }
            w.write_bits(3, 0).unwrap();
        })
    };
    let good = boundaries(&[14, 6], &[10]);
    let parsed = checked_sps(good.clone());
    assert_eq!(parsed.sps_virtual_boundary_pos_x_minus1, [14, 6]);
    assert_eq!(parsed.sps_virtual_boundary_pos_y_minus1, [10]);
    rejected_sps(
        boundaries(&[14, 7], &[]),
        "rbsp.vertical_boundary[1].sps_virtual_boundary_pos_x_minus1",
        NodeStatus::Invalid,
    );
    rejected_sps(
        boundaries(&[], &[]),
        "rbsp.sps_num_hor_virtual_boundaries",
        NodeStatus::Invalid,
    );
    rejected_sps(
        boundaries(&[], &[11]),
        "rbsp.horizontal_boundary[0].sps_virtual_boundary_pos_y_minus1",
        NodeStatus::Invalid,
    );
    units[0] = VvcNalUnit::try_new(units[0].header(), good).unwrap();
    let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    assert!(
        au.picture_header()
            .ph_virtual_boundary_pos_x_minus1
            .is_empty()
    );
    let delegated = replace_tail(&units[0], 894, |w| w.write_bits(5, 0b10000).unwrap());
    units[0] = VvcNalUnit::try_new(units[0].header(), delegated).unwrap();
    // PH prefix, POC, LMCS disabled, one horizontal boundary at sample 88.
    let mut w = MsbBitWriter::new();
    w.write_bits(14, 0x2200).unwrap();
    w.write_bit(true);
    w.write_ue(0).unwrap();
    w.write_ue(1).unwrap();
    w.write_ue(10).unwrap();
    w.write_bits(2, 1).unwrap();
    w.write_rbsp_trailing_bits();
    units[2] = VvcNalUnit::try_new(units[2].header(), w.into_ebsp_bytes()).unwrap();
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    assert_eq!(au.picture_header().ph_virtual_boundary_pos_y_minus1, [10]);
}
