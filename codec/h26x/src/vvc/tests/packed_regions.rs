//! VTM 24.0 PRI output, 128×96 4:2:0. Only the SEI EBSPs are needed.
use super::*;
const FIXED: &[u8] = &[
    226, 20, 80, 13, 128, 63, 128, 47, 165, 138, 0, 1, 253, 240, 0, 15, 0, 3, 235, 240, 0, 64, 128,
];
const FREE: &[u8] = &[
    226, 20, 82, 13, 128, 63, 128, 47, 165, 101, 0, 1, 253, 240, 0, 2, 48, 0, 63, 127, 0, 4, 128,
];
const FULL: &[u8] = &[226, 12, 96, 50, 0, 254, 0, 191, 0, 3, 253, 240, 0, 32, 128];
const LAYER: &[u8] = &[226, 9, 112, 54, 0, 254, 0, 191, 224, 0, 64, 128];

use wire_codec::{BitWrite, MsbBitWriter};

fn info(m: &VvcSeiMessages) -> Arc<VvcPackedRegionsInfo> {
    let VvcSeiPayload::PackedRegionsInfo(Some(v)) = codec(m, 0) else {
        panic!()
    };
    v
}

#[test]
fn packed_regions_vtm_fixtures() {
    let (m, t) = valid(Prefix, FIXED);
    let v = info(&m);
    assert!(v.pri_persistence_flag && !v.pri_use_max_dimensions_flag);
    assert_eq!(v.associated_layers(4), 1 << 4);
    assert_eq!(v.target.unwrap().pri_target_pic_width_minus1, 127);
    assert_eq!(v.regions[0].pri_region_id, Some(9));
    let right = v.regions[1];
    assert_eq!(right.pri_region_id, Some(2));
    assert_eq!(right.pri_resampling_ratio_idx, Some(1));
    assert_eq!(right.source.unwrap().pri_region_top_left_in_units_x, 96);
    assert_eq!(right.source.unwrap().pri_region_width_in_units_minus1, 31);
    assert_eq!(
        right.target.unwrap().pri_target_region_top_left_in_units_x,
        64
    );
    assert_eq!(v.ratios[0].pri_resampling_height_num_minus1, None);
    assert_eq!(v.resampling_ratio(0), Some([(1, 1); 2]));
    assert_eq!(v.resampling_ratio(1), Some([(2, 1); 2]));
    assert_eq!(v.resampling_ratio(2), None);
    for (path, start, width) in [
        ("pri_num_regions_minus1", 2, 3),
        ("target.pri_target_pic_width_minus1", 17, 16),
        ("ratios[1].pri_resampling_width_num_minus1", 52, 3),
        ("ratios[1].pri_fixed_aspect_ratio_flag", 56, 1),
        ("regions[0].pri_region_id", 57, 7),
        ("regions[0].source.pri_region_height_in_units_minus1", 85, 7),
        ("regions[1].pri_region_id", 107, 3),
        ("regions[1].source.pri_region_top_left_in_units_x", 110, 7),
        ("regions[1].pri_resampling_ratio_idx", 138, 1),
        (
            "regions[1].target.pri_target_region_top_left_in_units_x",
            139,
            7,
        ),
    ] {
        let n = node(&t, path);
        assert_eq!(n.span.start, BitPos::new(2 + start / 8, (start % 8) as u8));
        assert_eq!(n.span.effective_bits, width);
        assert_eq!(t.node_at_bit(n.span.start), BitHit::Node(n.id));
    }
    let free = info(&valid(Prefix, FREE).0);
    assert!(free.pri_use_max_dimensions_flag);
    assert_eq!(free.resampling_ratio(1), Some([(2, 1), (1, 1)]));
    let full = info(&valid(Prefix, FULL).0);
    assert!(full.regions[0].pri_region_id.is_none());
    assert!(full.regions[0].pri_resampling_ratio_idx.is_none());
    let layer = info(&valid(Prefix, LAYER).0);
    assert_eq!(layer.associated_layers(5), 1);
    assert!(layer.regions[0].source.is_none());
    assert_eq!(valid(Suffix, LAYER).0.messages[0].data, SeiData::Opaque);
    let cancel = valid(Prefix, &[226, 1, 0xc0, 0x80]).0;
    assert_eq!(
        cancel.packed_regions_at(cancel.messages[0].header, 2),
        Some(VvcDisplayUpdate::Cancelled)
    );
    for bits in [
        1, 2, 3, 4, 5, 9, 13, 14, 15, 31, 47, 48, 55, 62, 69, 76, 83, 90,
    ] {
        check_prefix(226, &FULL[2..14], bits, true);
    }
}

fn body(regions: &[(u64, u64, u64)], ratios: &[(u64, u64)], target: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 0).unwrap();
    b.write_ue(regions.len() as u64 - 1).unwrap();
    b.write_bits(10, 0x200).unwrap();
    b.write_bit(true);
    b.write_bit(target);
    if target {
        b.write_bits(32, 0).unwrap();
    }
    b.write_ue(ratios.len() as u64).unwrap();
    for &(num, den) in ratios {
        b.write_ue(num).unwrap();
        b.write_ue(den).unwrap();
        b.write_bit(true);
    }
    for &(id, layer, index) in regions {
        b.write_ue(id).unwrap();
        b.write_ue(layer).unwrap();
        b.write_bit(true);
        if !ratios.is_empty() {
            b.write_bits(ratios.len().ilog2() + 1, index).unwrap();
        }
        if target {
            b.write_bits(2, 0).unwrap();
        }
    }
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    b.into_vec()
}

#[test]
fn packed_regions_wire_escapes_future_layer_and_count_bounds() {
    for id in [0, 55, 56, 63] {
        let raw = body(&[(1023, id, 0)], &[], true);
        let (m, t) = valid(Prefix, &frame_then_transfer(226, &raw));
        let v = info(&m);
        assert_eq!(v.ignored(), id > 55);
        assert_eq!(v.associated_layers(0), 1 << id);
        assert!(!v.pri_persistence_flag);
        assert_eq!(
            m.packed_regions_at(m.messages[0].header, 2).is_some(),
            id <= 55
        );
        let field = node(&t, "regions[0].pri_region_id");
        assert_eq!(field.span.effective_bits, 21);
        assert!(!t.ebsp_escapes.is_empty());
        assert_eq!(
            field.span.start,
            BitPos::new(
                2 + 48 / 8
                    + t.ebsp_escapes
                        .iter()
                        .filter(|&&x| x < field.span.start.byte)
                        .count() as u32,
                0
            )
        );
        assert_eq!(t.node_at_bit(field.span.start), BitHit::Node(field.id));
    }
    // No target parameters means these ratios are descriptive. The
    // target-specific 16:1 bound does not apply.
    let regions = (0..256).map(|i| (i, 0, i)).collect::<Vec<_>>();
    let raw = body(&regions, &[(65535, 0); 255], false);
    let m = plain(Prefix, &frame_then_transfer(226, &raw)).unwrap();
    let v = info(&m);
    assert_eq!(v.regions.len(), 256);
    assert_eq!(v.ratios.len(), 255);
    assert_eq!(v.resampling_ratio(255), Some([(65536, 1); 2]));
    assert_eq!(v.regions[255].pri_resampling_ratio_idx, Some(255));
    let raw = body(&regions[..3], &[(15, 0), (0, 15)], true);
    assert!(
        info(&valid(Prefix, &frame_then_transfer(226, &raw)).0)
            .target
            .is_some()
    );
}

#[test]
fn packed_regions_errors_stop_on_the_coded_field_and_keep_the_next_message() {
    let pair = [(0, 0, 0), (1, 0, 0)];
    for (data, path) in [
        (
            body(&[(0, 0, 0); 257], &[], false),
            "pri_num_regions_minus1",
        ),
        (
            body(&pair, &[(0, 0); 2], false),
            "pri_num_resampling_ratios_minus1",
        ),
        (
            body(&pair, &[(65536, 0)], false),
            "ratios[1].pri_resampling_width_num_minus1",
        ),
        (
            body(&pair, &[(16, 0)], true),
            "ratios[1].pri_resampling_width_denom_minus1",
        ),
        (
            body(&pair, &[(0, 16)], true),
            "ratios[1].pri_resampling_width_denom_minus1",
        ),
        (
            body(&[(1024, 0, 0)], &[], false),
            "regions[0].pri_region_id",
        ),
        (
            body(&[(0, 0, 0); 2], &[], false),
            "regions[1].pri_region_id",
        ),
        (
            body(&[(0, 64, 0)], &[], false),
            "regions[0].pri_region_layer_id",
        ),
        (
            body(&[(2, 0, 3), (1, 0, 0), (0, 0, 0)], &[(0, 0); 2], false),
            "regions[0].pri_resampling_ratio_idx",
        ),
    ] {
        malformed_field(226, &data, path, false);
    }
    let mut narrow = FIXED[2..22].to_owned();
    // The width field starts at bit 17. Set width_minus1 to 0.
    narrow[3] = 0;
    narrow[4] &= 0x7f;
    malformed_field(
        226,
        &narrow,
        "regions[1].target.pri_target_region_top_left_in_units_x",
        false,
    );
    malformed_field(
        226,
        &FIXED[2..8],
        "target.pri_target_pic_height_minus1",
        true,
    );
}

#[test]
fn packed_regions_omission_keeps_typed_nested_updates_and_bounds_nonidentical_heaps() {
    let mut rbsp = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let mut msg = FIXED[..FIXED.len() - 1].to_vec();
    rbsp.extend_from_slice(&msg);
    rbsp.extend([133, msg.len() as u8 + 1, 0x30]);
    rbsp.extend_from_slice(&msg);
    rbsp.extend([226, 1, 0xc0, 0x80]);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
    let updates = m
        .layer_payloads(0)
        .filter_map(|(h, o, l, _)| Some((l, m.packed_regions_at(h, o)?)))
        .collect::<Vec<_>>();
    let [
        (1, VvcDisplayUpdate::Signalled(a)),
        (u64::MAX, VvcDisplayUpdate::Signalled(b)),
        (1, VvcDisplayUpdate::Cancelled),
    ] = updates[..]
    else {
        panic!()
    };
    assert!(Arc::ptr_eq(a, b));
    assert_eq!(a.regions[1].pri_region_id, Some(2));
    assert!(
        m.retained_heap_bytes()
            >= MAX_SEI_MESSAGES * size_of::<SeiMessage<VvcSeiPayload>>() + a.detail_bytes()
    );

    let many = (0..256).map(|i| (i, 0, 0)).collect::<Vec<_>>();
    let raw = body(&many, &[], false);
    msg = vec![226];
    msg.resize(1 + raw.len() / 255, 255);
    msg.push((raw.len() % 255) as u8);
    msg.extend_from_slice(&raw);
    let mut rbsp = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let mut overflow = rbsp.clone();
    for _ in 0..160 {
        rbsp.extend_from_slice(&msg);
        overflow.extend_from_slice(&msg);
        overflow.extend([226, 1, 0xc0]);
    }
    rbsp.push(128);
    overflow.push(128);
    let m = plain(Prefix, &rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
    assert_eq!(m.omitted_messages, 160);
    assert!(plain(Prefix, &rbsp_vec_to_ebsp_bytes(overflow)).is_err());
}
