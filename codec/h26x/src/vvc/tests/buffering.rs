//! H.266 V4 D.3.1–D.3.2. These tests need neither a VPS nor an
//! out-of-band HRD. A valid BP supplies every width used by its own syntax.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

// VTM 24.0, two CTUs and two DUs, 400000 bits/s, 400000-bit CPB.
// The encoder leaves both alternative pairs zero. For the positive vector
// set both to the default pair (45000, 45000), independently traced by VTM.
pub(super) const DU_BP: &[u8] = &[
    0xde, 0x84, 0x4c, 0xf0, 0, 0x0d, 0x7e, 0x45, 0x7e, 0x45, 0x7e, 0x45, 0x7e, 0x45, 0x7e, 0x45,
    0x7e, 0x45, 0x7e, 0x45, 0x7e, 0x42,
];

fn message(body: &[u8]) -> Vec<u8> {
    let mut raw = vec![0];
    raw.extend(std::iter::repeat_n(255, body.len() / 255));
    raw.push((body.len() % 255) as u8);
    raw.extend_from_slice(body);
    raw
}

pub(super) fn positive(body: &[u8]) -> (Box<VvcBufferingPeriod>, SyntaxTree) {
    let mut rbsp = message(body);
    rbsp.push(0x80);
    let (sei, tree) = valid(Prefix, &rbsp_vec_to_ebsp_bytes(rbsp));
    let VvcSeiPayload::BufferingPeriod(bp) = codec(&sei, 0) else {
        panic!()
    };
    (bp, tree)
}

#[test]
fn du_widths_and_all_four_initial_pairs_have_independent_wire_fields() {
    let (bp, tree) = positive(DU_BP);
    assert_eq!(bp.bp_cpb_initial_removal_delay_length_minus1, 15);
    assert_eq!(bp.bp_cpb_removal_delay_length_minus1, 8);
    assert_eq!(bp.bp_dpb_output_delay_length_minus1, 8);
    assert_eq!(
        bp.du_hrd,
        Some(VvcDuHrd {
            bp_du_cpb_removal_delay_increment_length_minus1: 6,
            bp_dpb_output_delay_du_length_minus1: 15,
            bp_du_cpb_params_in_pic_timing_sei_flag: false,
            bp_du_dpb_params_in_pic_timing_sei_flag: false,
        })
    );
    assert!(!bp.bp_concatenation_flag);
    assert!(bp.bp_max_initial_removal_delay_for_concatenation.is_none());
    assert_eq!(bp.bp_cpb_removal_delay_delta_minus1, 0);
    assert_eq!((bp.first_sublayer(), bp.bp_max_sublayers_minus1), (0, 0));
    assert!(bp.bp_cpb_removal_delay_delta_val.is_empty());
    assert!(bp.bp_dpb_output_tid_offset.is_empty());
    assert!(bp.bp_use_alt_cpb_params_flag.is_none());
    assert_eq!(
        bp.sublayers,
        [vec![VvcInitialCpb {
            bp_nal_initial_cpb_removal_delay: Some(45000),
            bp_nal_initial_cpb_removal_offset: Some(45000),
            bp_nal_initial_alt_cpb_removal_delay: Some(45000),
            bp_nal_initial_alt_cpb_removal_offset: Some(45000),
            bp_vcl_initial_cpb_removal_delay: Some(45000),
            bp_vcl_initial_cpb_removal_offset: Some(45000),
            bp_vcl_initial_alt_cpb_removal_delay: Some(45000),
            bp_vcl_initial_alt_cpb_removal_offset: Some(45000),
        }]]
    );
    let root = node(&tree, "message[0].payload.buffering_period");
    assert_eq!(root.span.effective_bits, 174);
    for (field, start) in [
        ("nal[0].bp_nal_initial_cpb_removal_delay", 45),
        ("nal[0].bp_nal_initial_alt_cpb_removal_delay", 77),
        ("vcl[0].bp_vcl_initial_cpb_removal_delay", 109),
        ("vcl[0].bp_vcl_initial_alt_cpb_removal_delay", 141),
    ] {
        let n = node(&tree, &format!("sublayer[0].{field}"));
        assert_eq!(n.span.start.to_wire_bits(), 16 + start);
        assert_eq!(n.span.effective_bits, 16);
        assert_eq!(n.value, SyntaxValue::UInt(45000));
        assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));

        let mut invalid = DU_BP.to_vec();
        for bit in start..start + 16 {
            invalid[bit as usize / 8] &= !(0x80 >> (bit % 8));
        }
        invalid_field(&invalid, field);
    }
    let mut rbsp = message(DU_BP);
    rbsp.push(0x80);
    let (suffix, tree) = valid(Suffix, &rbsp);
    assert_eq!(suffix.messages[0].data, SeiData::Opaque);
    assert!(tree.find_by_path("buffering_period").is_none());
}

#[test]
fn highest_sublayer_only_preserves_absence_and_signalled_zero_offsets() {
    // VCL only, 4/3/2-bit delays, two schedules at TID 2, offsets 0 and
    // 5, alternative CPB parameters present but not selected.
    let (bp, tree) = positive(&[0x46, 0x20, 0xbf, 0xe8, 0x96, 0x7f, 0xf9, 0xa8]);
    assert_eq!(bp.du_hrd, None);
    assert!(bp.bp_concatenation_flag);
    assert_eq!(bp.bp_max_initial_removal_delay_for_concatenation, Some(15));
    assert_eq!(bp.bp_cpb_removal_delay_delta_minus1, 7);
    assert_eq!(bp.bp_dpb_output_tid_offset, [0, 5]);
    assert_eq!(bp.bp_use_alt_cpb_params_flag, Some(false));
    assert_eq!((bp.first_sublayer(), bp.bp_max_sublayers_minus1), (2, 2));
    assert_eq!(bp.sublayers.len(), 1);
    assert_eq!(bp.sublayers[0].len(), 2);
    assert_eq!(
        bp.sublayers[0][0],
        VvcInitialCpb {
            bp_vcl_initial_cpb_removal_delay: Some(11),
            bp_vcl_initial_cpb_removal_offset: Some(3),
            ..Default::default()
        }
    );
    assert_eq!(
        bp.sublayers[0][1].bp_vcl_initial_cpb_removal_delay,
        Some(15)
    );
    assert_eq!(
        node(&tree, "sublayer[2].vcl[1].bp_vcl_initial_cpb_removal_delay")
            .span
            .effective_bits,
        4
    );
    assert!(tree.find_by_path("sublayer[0]").is_none());
    assert!(
        tree.find_by_path("bp_du_cpb_removal_delay_increment_length_minus1")
            .is_none()
    );
    assert_eq!(
        node(&tree, "offset[1].bp_dpb_output_tid_offset").value,
        SyntaxValue::UInt(5)
    );
    let (bp, _) = positive(&[0x80, 0, 0, 0xc8]);
    assert_eq!(
        bp.sublayers[0][0],
        VvcInitialCpb {
            bp_nal_initial_cpb_removal_delay: Some(1),
            bp_nal_initial_cpb_removal_offset: Some(0),
            ..Default::default()
        }
    );
}

fn invalid_field(body: &[u8], name: &str) {
    let mut raw = message(body);
    raw.extend([1, 1, 0x70, 0x80]); // PT remains in its own bounded payload.
    let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
    let sei = report.parsed.unwrap();
    assert!(
        matches!(
            codec(&sei, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
        ),
        "{name}"
    );
    assert_eq!(sei.messages[1].rbsp_offset, 4 + body.len() as u32);
    assert_eq!(sei.messages[1].data, SeiData::Opaque);
    let n = node(&report.tree, name);
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].node_id, n.id);
}

#[test]
fn forbidden_presence_and_unbounded_counts_stop_on_the_syntax_element() {
    invalid_field(&[0], "bp_vcl_hrd_params_present_flag");
    invalid_field(&[0x80, 0, 7], "bp_max_sublayers_minus1");
    invalid_field(
        &[0x80, 0, 1, 0x84, 0x60],
        "bp_num_cpb_removal_delay_deltas_minus1",
    );
    invalid_field(&[0x80, 0, 0, 4, 0x30], "bp_cpb_cnt_minus1");
    let mut alt = DU_BP.to_vec();
    alt[21] |= 4;
    invalid_field(&alt, "bp_alt_cpb_params_present_flag");
    invalid_field(&[0x80, 0, 0, 0xc0], "payload_bit_equal_to_one");
}

#[test]
fn clipped_bp_never_reads_the_following_pt() {
    for size in 0..DU_BP.len() {
        let mut raw = message(&DU_BP[..size]);
        raw.extend([1, 1, 0x70, 0x80]);
        let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
        let sei = report.parsed.unwrap();
        assert_eq!(
            codec(&sei, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
        );
        assert_eq!(
            sei.timing_groups().next().unwrap().buffering_period_issue,
            Some((2, VvcSeiIssue::Truncated))
        );
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert!(
            report.tree.diagnostics[0].span.end
                <= node(&report.tree, "message[1].payload_type").span.start
        );
        assert_eq!(sei.messages[1].rbsp_offset, size as u32 + 4);
        assert_eq!(sei.messages[1].data, SeiData::Opaque);
    }
}

fn maximum() -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    // Both HRDs, all five widths 32 bits, both sets of DU fields in PT.
    b.write_bits(30, (1 << 30) - 1).unwrap();
    b.write_bits(2, 3).unwrap();
    b.write_bits(32, u64::from(u32::MAX)).unwrap();
    b.write_bits(32, u64::from(u32::MAX)).unwrap();
    b.write_bits(3, 6).unwrap();
    b.write_bit(true);
    b.write_ue(15).unwrap();
    for i in 0..16 {
        b.write_bits(32, i).unwrap();
    }
    b.write_ue(31).unwrap();
    b.write_bit(true);
    for i in 0..7 {
        for domain in 0..2 {
            for j in 0..32 {
                let value = 1 + (i << 16) + (domain << 8) + j;
                for v in [value, 0, value + 32, 0] {
                    b.write_bits(32, v).unwrap();
                }
            }
        }
    }
    b.write_bit(true);
    for i in 0..6 {
        b.write_ue(i).unwrap();
    }
    b.write_bit(false);
    if !b.bits_written().is_multiple_of(8) {
        b.write_bit(true);
    }
    b.into_vec()
}

#[test]
fn maximum_tables_preserve_domain_order_and_count_towards_detail_budget() {
    let body = maximum();
    let (bp, tree) = positive(&body);
    let du = bp.du_hrd.unwrap();
    assert!(du.bp_du_cpb_params_in_pic_timing_sei_flag);
    assert!(du.bp_du_dpb_params_in_pic_timing_sei_flag);
    assert_eq!(du.bp_dpb_output_delay_du_length_minus1, 31);
    assert_eq!(bp.bp_cpb_removal_delay_delta_minus1, u32::MAX);
    assert_eq!(
        bp.bp_max_initial_removal_delay_for_concatenation,
        Some(u32::MAX)
    );
    assert_eq!(
        bp.bp_cpb_removal_delay_delta_val,
        (0..16).collect::<Vec<_>>()
    );
    assert_eq!(bp.bp_dpb_output_tid_offset, [0, 1, 2, 3, 4, 5]);
    assert_eq!(bp.sublayers.len(), 7);
    for (i, row) in bp.sublayers.iter().enumerate() {
        assert_eq!(row.len(), 32);
        for (j, s) in row.iter().enumerate() {
            let base = 1 + ((i as u32) << 16) + j as u32;
            assert_eq!(s.bp_nal_initial_cpb_removal_delay, Some(base));
            assert_eq!(s.bp_nal_initial_alt_cpb_removal_delay, Some(base + 32));
            assert_eq!(s.bp_vcl_initial_cpb_removal_delay, Some(base + 256));
            assert_eq!(s.bp_vcl_initial_alt_cpb_removal_delay, Some(base + 288));
        }
    }
    let field = node(
        &tree,
        "sublayer[6].vcl[31].bp_vcl_initial_alt_cpb_removal_offset",
    );
    assert_eq!(field.span.effective_bits, 32);
    assert!(!tree.ebsp_escapes.is_empty());
    let cost = size_of::<VvcBufferingPeriod>()
        + buffer_bytes(&bp.bp_cpb_removal_delay_delta_val)
        + buffer_bytes(&bp.bp_dpb_output_tid_offset)
        + buffer_bytes(&bp.sublayers)
        + bp.sublayers.iter().map(buffer_bytes).sum::<usize>();
    let retained = MAX_SEI_DETAIL_HEAP_BYTES / cost;
    let mut rbsp = message(&body).repeat(retained + 1);
    rbsp.push(0x80);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
    assert_eq!(sei.omitted_messages, 1);
    assert_eq!(sei.messages.len(), retained);
    assert_eq!(sei.pu_payloads().count(), retained + 1);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages) + retained * cost + buffer_bytes(&sei.omitted_pu_payloads)
    );
}

#[test]
fn truncated_bp_origins_survive_the_direct_and_nested_detail_limits() {
    for nested in [false, true] {
        let mut body = [203, 1, 0x80].repeat(MAX_SEI_MESSAGES);
        let start = body.len();
        if nested {
            body.extend([133, 4, 0xb8]);
        }
        body.extend([0, 1, 0x80, 0x80]);
        let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(body)).unwrap();
        assert_eq!(sei.omitted_messages, 1);
        let group = sei
            .timing_groups()
            .find(|g| g.timing.has_buffering_period())
            .unwrap();
        assert_eq!(
            group.buffering_period_issue,
            Some((
                start as u32 + if nested { 5 } else { 2 },
                VvcSeiIssue::Truncated
            ))
        );
    }
}

#[test]
fn buffering_period_association_survives_direct_and_nested_detail_limits() {
    let direct = [0, 4, 0x80, 0, 0, 0xc8];
    // A preceding SLI may fill the detail list without preventing a
    // later BP in the same group from applying to an AU.
    let mut body = [203, 1, 0x80].repeat(MAX_SEI_MESSAGES);
    body.extend(direct);
    body.extend(direct);
    body.push(0x80);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(body)).unwrap();
    assert_eq!(sei.omitted_messages, 2);
    let group = sei.timing_groups().next().unwrap();
    let bp = group.buffering_period.unwrap();
    assert_eq!(bp.sublayers[0][0].bp_nal_initial_cpb_removal_delay, Some(1));
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages) + buffer_bytes(&sei.omitted_pu_payloads) + bp.heap_bytes()
    );

    let record = |i: usize| {
        [
            133,
            7,
            0xb8,
            0,
            4,
            0x80,
            0,
            0,
            if i.is_multiple_of(2) { 0xc8 } else { 0xe8 },
        ]
    };
    let cost = bp.heap_bytes() + 2 * size_of::<usize>();
    let kept = MAX_SEI_DETAIL_HEAP_BYTES / cost;
    // Alternate the signalled offsets to exercise the exact bound even
    // when adjacent equal declarations share their interpretation.
    let mut body = [133, 4, 0xb8, 130, 1, 0x80].repeat(MAX_SEI_MESSAGES);
    body.extend((0..kept).flat_map(record));
    body.push(0x80);
    let declared = plain(Prefix, &rbsp_vec_to_ebsp_bytes(body.clone())).unwrap();
    let mut groups = declared.timing_groups();
    assert!(
        groups
            .by_ref()
            .take(MAX_SEI_MESSAGES)
            .all(|group| group.buffering_period.is_none())
    );
    assert!(
        groups
            .map(|group| {
                group.buffering_period.unwrap().sublayers[0][0].bp_nal_initial_cpb_removal_offset
            })
            .eq((0..kept).map(|i| Some((i % 2) as u32)))
    );
    let targets = declared.omitted_targets.as_ref().unwrap();
    assert!(targets.heap_bytes() >= kept * cost);

    body.pop();
    body.extend(record(kept));
    body.push(0x80);
    let excess = rbsp_vec_to_ebsp_bytes(body);
    assert!(matches!(
        inspect(Prefix,&excess).parsed,
        Err(SeiError::Framing(wire_codec::WireCodecError::LengthOverflow {value,max}))
            if value == (kept+1)*cost && max==MAX_SEI_DETAIL_HEAP_BYTES
    ));
}
