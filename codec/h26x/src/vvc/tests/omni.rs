use super::*;
use crate::{
    VvcCubemapFaceIndex, VvcCubemapMapping, VvcCubemapPacking, VvcCubemapRotation,
    VvcOmniViewportId, VvcRegionTransform,
};

// Original VTM 24.0 prefix SEI EBSPs, including emulation prevention.
const CUBE: &[u8] = &[0x99, 0x05, 0x51, 0x40, 0x41, 0x84, 0x42, 0x80];
const HEMI: &[u8] = &[
    0x99, 0x10, 0x64, 0x87, 0xf3, 0xe7, 0x3f, 0x1f, 0x81, 0xfc, 0xfa, 0x4f, 0xc7, 0xf4, 0x7f, 0x3e,
    0x98, 0xc0, 0x80,
];
const PACKED: &[u8] = &[
    0x9b, 0x40, 0x40, 0x02, 0, 0, 0x03, 0, 0x80, 0, 0, 0x03, 0, 0x60, 0, 0x80, 0, 0x60, 0, 0, 0x03,
    0, 0, 0x40, 0, 0, 0x03, 0, 0x60, 0, 0, 0x03, 0, 0, 0x03, 0, 0, 0x03, 0, 0, 0x03, 0, 0x40, 0,
    0x60, 0, 0, 0x03, 0, 0, 0x06, 0, 0, 0x03, 0, 0x40, 0, 0, 0x03, 0, 0x60, 0, 0, 0x03, 0, 0, 0x03,
    0, 0, 0x03, 0, 0x40, 0, 0x40, 0, 0x60, 0, 0, 0x03, 0, 0x40, 0x80,
];
const VIEW: &[u8] = &[
    0x9c, 0x2a, 0, 0x51, 0, 0, 0x03, 0, 0, 0x03, 0, 0, 0x03, 0, 0, 0x03, 0, 0, 0x03, 0, 0, 0x03, 0,
    0x5a, 0, 0, 0x03, 0, 0x2d, 0, 0, 0x03, 0, 0x01, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0x03,
    0, 0xb4, 0, 0, 0x03, 0, 0x5a, 0, 0, 0x80,
];
#[test]
fn vtm_face_mappings_and_physical_coordinates() {
    use VvcCubemapFaceIndex::*;
    let (sei, tree) = valid(Prefix, CUBE);
    let VvcSeiPayload::GeneralizedCubemapProjection(Some(cube)) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(cube.gcmp_packing_type, VvcCubemapPacking::ThreeByTwo);
    assert_eq!(cube.gcmp_mapping_function_type, VvcCubemapMapping::Standard);
    assert!(
        cube.faces
            .iter()
            .map(|f| f.gcmp_face_index)
            .eq([Left, Front, Right, Bottom, Back, Top])
    );
    assert!(
        cube.faces
            .iter()
            .all(|f| f.gcmp_face_rotation == VvcCubemapRotation::None && f.mapping.is_none())
    );
    assert!(cube.guard_band.is_none());
    let face = node(&tree, "faces[1].gcmp_face_index");
    assert_eq!(face.span.start, BitPos::new(3, 4));
    assert_eq!(tree.node_at_bit(face.span.start), BitHit::Node(face.id));
    let (sei, tree) = valid(Prefix, HEMI);
    let VvcSeiPayload::GeneralizedCubemapProjection(Some(hemi)) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(
        hemi.gcmp_packing_type,
        VvcCubemapPacking::HorizontalHemisphere
    );
    assert_eq!(hemi.gcmp_mapping_function_type, VvcCubemapMapping::Explicit);
    assert_eq!(hemi.faces.len(), 5);
    let m = hemi.faces[1].mapping.unwrap();
    assert_eq!((m.gcmp_function_coeff_u, m.gcmp_function_coeff_v), (63, 31));
    assert!(!m.gcmp_function_u_affected_by_v_flag && m.gcmp_function_v_affected_by_u_flag);
    assert_eq!(
        hemi.faces[1].gcmp_face_rotation,
        VvcCubemapRotation::HalfTurn
    );
    let coeff = node(&tree, "faces[1].mapping.gcmp_function_coeff_u");
    assert_eq!(coeff.span.start, BitPos::new(6, 1));
    assert_eq!(tree.node_at_bit(coeff.span.start), BitHit::Node(coeff.id));
    let g = hemi.guard_band.unwrap();
    assert_eq!(g.gcmp_guard_band_type, VvcGuardBandType::Interpolation);
    assert!(g.gcmp_guard_band_boundary_exterior_flag);
    assert_eq!(g.gcmp_guard_band_samples_minus1, 1);
}

#[test]
fn vtm_packed_regions_and_viewports_cross_real_epbs() {
    let (sei, tree) = valid(Prefix, PACKED);
    let VvcSeiPayload::RegionWisePacking(Some(packed)) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(packed.regions.len(), 2);
    assert_eq!(
        packed.regions[1].rwp_transform_type,
        VvcRegionTransform::Rotate180MirrorHorizontal
    );
    assert_eq!(packed.regions[1].rwp_packed_region_left, 64);
    let width = node(&tree, "rwp_proj_picture_width");
    assert_eq!(width.span.byte_range(), 4..9);
    assert_eq!(width.span.effective_bits, 32);
    assert_eq!(
        tree.node_at_bit(BitPos::new(6, 3)),
        BitHit::EmulationPreventionByte {
            byte: 6,
            enclosing_node: Some(width.id)
        }
    );
    let last = node(&tree, "regions[1].rwp_packed_region_left");
    assert_eq!(
        tree.node_at_bit(BitPos::new(PACKED.len() as u32 - 2, 4)),
        BitHit::Node(last.id)
    );
    let (sei, tree) = valid(Prefix, VIEW);
    let VvcSeiPayload::OmniViewport(view) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(view.omni_viewport_id, VvcOmniViewportId::MostViewed);
    assert_eq!(view.omni_viewport_persistence_flag, Some(true));
    assert_eq!(view.viewports.len(), 2);
    assert_eq!(view.viewports[1].omni_viewport_tilt_centre, -65536);
    assert_eq!(view.viewports[1].omni_viewport_hor_range, 180 << 16);
    let first = node(&tree, "viewports[0].omni_viewport_azimuth_centre");
    assert_eq!(first.span.byte_range(), 4..9);
    assert_eq!(
        tree.node_at_bit(BitPos::new(6, 0)),
        BitHit::EmulationPreventionByte {
            byte: 6,
            enclosing_node: Some(first.id)
        }
    );
}

fn hemisphere(layout: u8, indices: [u8; 5], rotations: [u8; 5]) -> Vec<u8> {
    use wire_codec::{BitWrite, MsbBitWriter};
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap();
    b.write_bits(3, layout.into()).unwrap();
    b.write_bits(2, 1).unwrap();
    for (face, rotation) in indices.into_iter().zip(rotations) {
        b.write_bits(3, face.into()).unwrap();
        b.write_bits(2, rotation.into()).unwrap();
    }
    b.write_bit(false);
    b.write_bit(true);
    b.into_vec()
}

fn invalid(kind: u8, body: &[u8], path: &str) {
    let report = inspect(Prefix, &frame_then_transfer(kind, body));
    let m = report.parsed.unwrap();
    assert!(
        matches!(
            codec(&m, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
        ),
        "{:?}",
        codec(&m, 0)
    );
    assert!(matches!(
        codec(&m, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    if !path.is_empty() {
        assert_eq!(
            node(&report.tree, path).status,
            NodeStatus::Invalid,
            "{path}"
        );
    }
}

#[test]
fn hemisphere_constraints_use_the_actual_centre_axis_and_orientation() {
    for (ids, turns) in [
        ([2, 3, 0, 4, 5], [0, 2, 3, 2, 0]),
        ([0, 1, 3, 4, 5], [1, 2, 1, 1, 3]),
        ([2, 0, 5, 1, 3], [3, 0, 3, 1, 3]),
    ] {
        for (layout, angles) in [(4, turns), (5, turns.map(|r| r ^ 1))] {
            let (m, _) = valid(
                Prefix,
                &frame_then_transfer(153, &hemisphere(layout, ids, angles)),
            );
            let VvcSeiPayload::GeneralizedCubemapProjection(Some(c)) = codec(&m, 0) else {
                panic!()
            };
            assert_eq!(c.gcmp_mapping_function_type, VvcCubemapMapping::EquiAngular);
            let mut bad = angles;
            bad[0] ^= 1;
            invalid(
                153,
                &hemisphere(layout, ids, bad),
                "faces[2].gcmp_face_index",
            );
            let mut bad = angles;
            bad[3] ^= 1;
            invalid(
                153,
                &hemisphere(layout, ids, bad),
                "faces[3].gcmp_face_rotation",
            );
            let mut bad = ids;
            bad[4] = ids[2] ^ 1;
            invalid(
                153,
                &hemisphere(layout, bad, angles),
                "faces[4].gcmp_face_index",
            );
        }
    }
    invalid(153, &[0x30], "gcmp_packing_type");
    invalid(153, &[0x06], "gcmp_mapping_function_type");
    invalid(153, &[0x01, 0x80], "faces[0].gcmp_face_index");
}

fn viewport(id: u16, count: u8, angles: [i32; 5]) -> Vec<u8> {
    let mut raw = ((id << 6) | 0x10 | u16::from(count - 1))
        .to_be_bytes()
        .to_vec();
    for _ in 0..count {
        for a in angles {
            raw.extend(a.to_be_bytes());
        }
    }
    raw
}

#[test]
fn purposes_and_angular_endpoints_preserve_units_and_cancellation() {
    let a = 180 << 16;
    let b = 90 << 16;
    let angles = [-a, b, a - 1, 2 * a, a];
    for id in [0u16, 1, 2, 511, 512, 1023] {
        let data = viewport(id, 16, angles);
        let (m, _) = valid(Prefix, &frame_then_transfer(156, &data));
        let VvcSeiPayload::OmniViewport(v) = codec(&m, 0) else {
            panic!()
        };
        assert_eq!(u16::from(v.omni_viewport_id), id);
        assert_eq!(v.viewports.len(), 16);
        assert_eq!(v.viewports[15].omni_viewport_azimuth_centre, -a);
        let (m, _) = valid(
            Prefix,
            &frame_then_transfer(156, &((id << 6) | 0x30).to_be_bytes()),
        );
        let VvcSeiPayload::OmniViewport(v) = codec(&m, 0) else {
            panic!()
        };
        assert_eq!(u16::from(v.omni_viewport_id), id);
        assert!(v.omni_viewport_persistence_flag.is_none() && v.viewports.is_empty());
    }
    for (i, value, field) in [
        (0, a, "omni_viewport_azimuth_centre"),
        (1, -b - 1, "omni_viewport_elevation_centre"),
        (2, -a - 1, "omni_viewport_tilt_centre"),
        (3, 0, "omni_viewport_hor_range"),
        (4, a + 1, "omni_viewport_ver_range"),
    ] {
        let mut bad = angles;
        bad[i] = value;
        invalid(156, &viewport(0, 1, bad), &format!("viewports[0].{field}"));
    }
}

// A wraparound projected region is shared by all entries. Packed regions
// touch at strip boundaries, including the guard bands when present.
fn strips(count: u8, guard: bool) -> Vec<u8> {
    let mut data = vec![0x5f, count];
    data.extend([0, 0, 0, 32, 0, 0, 0, 16, 4, 0, 0, 16]);
    for i in 0..count {
        data.push(0xf0 | ((i % 8) << 1) | u8::from(guard));
        for v in [16u32, 16, 0, 31] {
            data.extend(v.to_be_bytes());
        }
        for v in [
            if guard { 2 } else { 4 },
            16,
            0,
            4 * u16::from(i) + u16::from(guard),
        ] {
            data.extend(v.to_be_bytes());
        }
        if guard {
            data.extend([1, 1, 0, 0, 0xff, 0xff]);
        }
    }
    data
}

#[test]
fn packed_overlap_is_bounded_and_includes_guards_but_not_projected_regions() {
    for guarded in [false, true] {
        let mut data = strips(2, guarded);
        let (m, tree) = valid(Prefix, &frame_then_transfer(155, &data));
        let VvcSeiPayload::RegionWisePacking(Some(p)) = codec(&m, 0) else {
            panic!()
        };
        assert_eq!(p.rwp_reserved_zero_5bits, 31);
        assert_eq!(p.regions[0].rwp_reserved_zero_4bits, 15);
        if guarded {
            let g = p.regions[0].guard_band.unwrap();
            assert_eq!(g.rwp_guard_band_reserved_zero_3bits, 7);
            assert_eq!(g.rwp_guard_band_type[3], VvcGuardBandType::Reserved(7));
            assert_eq!(
                g.rwp_guard_band_type[3].effective(),
                VvcGuardBandType::Unspecified
            );
            assert_eq!(
                node(&tree, "regions[0].guard_band.edge[3].rwp_guard_band_type")
                    .span
                    .effective_bits,
                3
            );
        }
        let left = 14 + if guarded { 31 } else { 25 } + 24;
        data[left] -= 1;
        invalid(155, &data, "");
    }
    let mut data = strips(1, true);
    data[39..43].fill(0);
    invalid(
        155,
        &data,
        "regions[0].guard_band.rwp_bottom_guard_band_height",
    );
    data[39] = 1;
    data[43] = 0;
    invalid(
        155,
        &data,
        "regions[0].guard_band.edge[0].rwp_guard_band_type",
    );
    data[43] = 0xff;
    data[38] = 0xff;
    data[37] = 0xff;
    invalid(155, &data, "regions[0].rwp_packed_region_left");
    invalid(155, &[0, 0], "rwp_num_packed_regions");
}

#[test]
fn truncation_stops_at_each_payload_boundary_and_suffix_remains_reserved() {
    for (kind, body) in [
        (153, &HEMI[2..HEMI.len() - 1]),
        (155, strips(1, true).as_slice()),
        (156, viewport(1, 1, [0, 0, 0, 1, 1]).as_slice()),
    ] {
        let (m, _) = valid(Suffix, &frame_then_transfer(kind, body));
        assert_eq!(m.messages[0].data, SeiData::Opaque);
        for n in 1..body.len() {
            let r = inspect(Prefix, &frame_then_transfer(kind, &body[..n]));
            let m = r.parsed.unwrap();
            assert_eq!(
                codec(&m, 0),
                VvcSeiPayload::Invalid(VvcSeiIssue::Truncated),
                "{kind} {n}"
            );
            assert!(matches!(
                codec(&m, 1),
                VvcSeiPayload::AlternativeTransfer(_)
            ));
        }
    }
    let (m, _) = valid(Prefix, &[153, 1, 0xc0, 155, 1, 0xc0, 0x80]);
    assert_eq!(
        codec(&m, 0),
        VvcSeiPayload::GeneralizedCubemapProjection(None)
    );
    assert_eq!(codec(&m, 1), VvcSeiPayload::RegionWisePacking(None));
}

#[test]
fn maximum_regions_stop_retaining_details_at_a_whole_message() {
    let body = strips(255, true);
    let mut record = vec![155];
    record.resize(1 + body.len() / 255, 255);
    record.push((body.len() % 255) as u8);
    record.extend(body);
    let charge = 2 * size_of::<usize>()
        + size_of::<VvcRegionWisePacking>()
        + 255 * size_of::<crate::VvcPackedRegion>();
    let n = MAX_SEI_DETAIL_HEAP_BYTES / charge;
    let mut data = record.repeat(n + 1);
    data.push(0x80);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(data)).unwrap();
    assert_eq!((m.messages.len(), m.omitted_messages), (n, 1));
    assert_eq!(m.layer_payloads(0).count(), n + 1);
    assert_eq!(detail_bytes(&m.messages[0].data), charge);
    assert!(
        m.retained_heap_bytes()
            >= buffer_bytes(&m.messages) + n * charge + buffer_bytes(&m.omitted_pu_payloads)
    );
}

#[test]
fn repeated_and_nested_tables_beyond_the_detail_budget_only_claim_new_targets() {
    use crate::VvcOmnidirectionalKind::GeneralizedCubemapProjection;
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let first = raw.len() as u32 + 2;
    raw.extend(&CUBE[..CUBE.len() - 1]);
    for _ in 0..3 {
        raw.extend([133, 8, 0x30]); // one child for every layer
        raw.extend(&CUBE[..CUBE.len() - 1]);
    }
    raw.extend([150, 1, 0xc0, 0x80]);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    assert_eq!(m.omitted_messages, 5);
    let entries = m.layer_payloads(0).collect::<Vec<_>>();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].1, first);
    for (i, &(header, offset, mask, _)) in entries[..4].iter().enumerate() {
        let (kind, p) = m.omnidirectional_at(header, offset).unwrap();
        assert_eq!(kind, GeneralizedCubemapProjection);
        assert_eq!(mask, if i == 0 { 1 } else { u64::MAX });
        assert_eq!(p.is_some(), i < 2);
        if let Some(VvcSeiPayload::GeneralizedCubemapProjection(Some(info))) = p {
            assert_eq!(info.faces.len(), 6);
        }
        assert!(m.omnidirectional_at(entries[4].0, offset).is_none());
    }
    assert!(matches!(
        m.omnidirectional_at(entries[4].0, entries[4].1),
        Some((_, Some(VvcSeiPayload::EquirectangularProjection(None))))
    ));
    assert_eq!(
        m.retained_heap_bytes(),
        buffer_bytes(&m.messages)
            + buffer_bytes(&m.omitted_pu_payloads)
            + m.omitted_omni.as_ref().unwrap().heap_bytes()
            + m.omitted_targets.as_ref().unwrap().heap_bytes()
    );
}

fn layout(data: &[u8]) -> Arc<VvcRegionWisePacking> {
    let m = plain(Prefix, &frame_then_transfer(155, data)).unwrap();
    let VvcSeiPayload::RegionWisePacking(Some(info)) = codec(&m, 0) else {
        panic!()
    };
    info
}

#[test]
fn matching_checks_replica_origins_and_replicated_guard_intersections() {
    use crate::VvcPackingType::*;
    let mut data = strips(2, true);
    data[0] |= 0x20;
    // Two packed strips plus their matching copies exactly touch. Both
    // projected regions wrap within their own constituent picture.
    data[10..12].copy_from_slice(&16u16.to_be_bytes());
    data[30] = 15;
    data[61] = 15;
    let p = layout(&data);
    assert!(p.supports_layout(Some(SideBySide)));
    assert!(!p.supports_layout(Some(TopBottom)));
    assert!(!p.supports_layout(Some(TemporalInterleaving)));
    assert!(!p.supports_layout(None));
    // The second region's right guard now intersects only the translated
    // first region. Neither pair in the encoded list overlaps.
    data[71] = 2;
    invalid(155, &data, "");
    data[71] = 1;
    data[61] = 16; // projected left of replica would be picture width
    invalid(155, &data, "");
    data[61] = 15;
    data[11] = 15; // half truncated, the last packed column is outside
    data[63] = 3;
    invalid(155, &data, "");
    let mut max = strips(255, true);
    max[0] |= 0x20;
    max[5] = 64;
    max[10..12].copy_from_slice(&2040u16.to_be_bytes());
    assert!(layout(&max).supports_layout(Some(SideBySide)));
}

#[test]
fn the_active_spatial_arrangement_selects_the_axis_and_integer_halves() {
    use crate::VvcPackingType::*;
    let mut data = strips(1, true);
    data[0] |= 0x20;
    data[7..10].copy_from_slice(&[0, 0, 32]);
    data[11] = 4;
    data[13] = 32;
    data[34] = 14;
    data[36] = 1;
    data[41] = 1;
    data[42] = 1;
    assert!(layout(&data).supports_layout(Some(TopBottom)));
    assert!(!layout(&data).supports_layout(Some(SideBySide)));
    data[42] = 2;
    invalid(155, &data, "");
    data[42] = 1;
    data[26] = 1; // projected region crosses the vertical split
    invalid(155, &data, "");
    // Without matching, a coded region can start in the second half
    // but cannot straddle the boundary or use the odd leftover line.
    data[0] &= !0x20;
    assert!(layout(&data).supports_layout(None));
    assert!(!layout(&data).supports_layout(Some(TopBottom)));
    data[26] = 16;
    assert!(layout(&data).supports_layout(Some(TopBottom)));
    data[13] = 33;
    data[36] = 19;
    assert!(!layout(&data).supports_layout(Some(TopBottom)));
    data[36] = 18;
    assert!(layout(&data).supports_layout(Some(TopBottom)));
}
