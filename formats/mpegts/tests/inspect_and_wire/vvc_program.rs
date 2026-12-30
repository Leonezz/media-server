//! Complete PMT validation and VVC temporal transmission planning.

use mpegts_formats::{VvcProgramCheck, VvcTemporalPlan};
use wire_codec::{WireDecodeWith, WireInspectWith};

use super::*;

fn pid(value: u16) -> Pid {
    Pid::new(value).unwrap()
}

fn range(min: u8, max: u8) -> VvcTemporalRange {
    VvcTemporalRange::try_new(min, max).unwrap()
}

fn bounds(min: u8, max: u8) -> Vec<u8> {
    let mut video = SUBSET.to_vec();
    video[16] = 0xf8 | min;
    video[17] = 0xf8 | max;
    video
}

fn subset(layer: u8, parent: u8) -> [u8; 6] {
    [4, 4, 0xb3, 0xc0 | layer, 0x40 | parent, 0xc2]
}

fn base(layer: u8) -> [u8; 6] {
    [4, 4, 0xff, 0xc0 | layer, 0xff, 0xc0]
}

fn checked(raw: Bytes) -> PmtSection {
    let section = PmtSection::decode_with_exact(raw.clone(), VvcProgramCheck).unwrap();
    let report = PmtSection::inspect_bytes_with(raw.clone(), VvcProgramCheck);
    assert_eq!(report.parsed.unwrap(), section);
    assert_eq!(PmtSection::decode_exact(raw.clone()).unwrap(), section);
    assert_eq!(section.encode_to_bytes().unwrap(), raw);
    assert_contiguous_coverage(&report.tree);
    section
}

fn reject(raw: Bytes, path: &str) -> SyntaxTree {
    // Raw access deliberately keeps the complete program and all descriptors.
    let section = PmtSection::decode_exact(raw.clone()).unwrap();
    let expected = section.vvc_programs().unwrap_err();
    assert!(matches!(
        expected,
        MpegTsFormatError::InvalidVvcProgram { .. }
    ));
    let input = Bytes::from([&raw[..], b"next section"].concat());
    let mut reader = ByteReader::new(input.clone());
    let plain = PmtSection::decode_with(&mut reader, VvcProgramCheck).unwrap_err();
    let (report, suffix) = PmtSection::inspect_prefix_with(input, VvcProgramCheck);
    assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
    assert_eq!(plain.to_string(), expected.to_string());
    assert_eq!(suffix, reader.into_inner());
    assert_eq!(&suffix[..], b"next section");
    assert_invalid(&report.tree, path);
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
    report.tree
}

#[test]
fn forward_references_and_nonmonotonic_indices_resolve_in_temporal_order() {
    // ES 0 (T4..6) depends on ES 4 (T1..3), which depends on ES 2 (T0).
    // ES 3 belongs to an independent video without scalability.
    let hi = [&subset(3, 59)[..], &bounds(4, 6), HRD_EXPLICIT].concat();
    let lo = [BASE_HIERARCHY, &bounds(0, 0)].concat();
    let mid = [&subset(59, 5)[..], &bounds(1, 3), HRD_ONLY].concat();
    let raw = pmt_bytes(&[
        (0x34, &hi),
        (0x0f, &[]),
        (0x33, &lo),
        (0x33, VIDEO),
        (0x34, &mid),
    ]);
    let pmt = checked(raw.clone());
    let programs = pmt.vvc_programs().unwrap();
    assert_eq!(programs.len(), 2);
    assert!(std::ptr::eq(programs[0].base(), &pmt.streams[2]));
    assert!(std::ptr::eq(programs[1].base(), &pmt.streams[3]));
    assert_eq!(programs[1].elements().len(), 1);
    let mut seen = [0u8; 7];
    for (es, (index, min, max)) in
        programs[0]
            .elements()
            .iter()
            .zip([(2, 0, 0), (4, 1, 3), (0, 4, 6)])
    {
        assert!(std::ptr::eq(es.stream, &pmt.streams[index]));
        assert_eq!(es.temporal_range, Some(range(min, max)));
        assert_eq!(es.temporal_bounds(), range(min, max));
        for tid in 0..=6 {
            if es.accepts_temporal_id(tid) {
                seen[usize::from(tid)] += 1;
            }
        }
        assert!(!es.accepts_temporal_id(7));
        assert!(!es.accepts_temporal_id(u8::MAX));
    }
    assert_eq!(seen, [1; 7]);
    for cut in 0..raw.len() {
        let mut reader = ByteReader::new(raw.slice(..cut));
        let plain = PmtSection::decode_with(&mut reader, VvcProgramCheck).unwrap_err();
        let (traced, suffix) = PmtSection::inspect_prefix_with(raw.slice(..cut), VvcProgramCheck);
        assert!(plain.is_truncated(), "{cut}");
        assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
        assert_eq!(suffix, reader.into_inner());
        assert_eq!(traced.tree.root().unwrap().status, NodeStatus::Truncated);
        assert_eq!(
            PmtSection::decode_with_exact(segmented(&raw, cut), VvcProgramCheck).unwrap(),
            pmt
        );
    }
}

#[test]
fn hierarchy_is_optional_only_for_unambiguous_associations() {
    let pmt = checked(pmt_bytes(&[(0x34, &[]), (0x33, &[])]));
    let groups = pmt.vvc_programs().unwrap();
    assert_eq!(groups[0].elements()[0].temporal_bounds(), range(0, 5));
    assert_eq!(groups[0].elements()[1].temporal_bounds(), range(1, 6));
    assert!(
        groups[0]
            .elements()
            .iter()
            .all(|es| es.temporal_range.is_none())
    );
    let pmt = checked(pmt_bytes(&[(0x33, &[]), (0x34, SUBSET)]));
    assert_eq!(
        pmt.vvc_programs().unwrap()[0].elements()[0].temporal_bounds(),
        range(0, 1)
    );
    let pmt = checked(pmt_bytes(&[(0x33, VIDEO), (0x33, VIDEO)]));
    assert_eq!(pmt.vvc_programs().unwrap().len(), 2);
    let pmt = checked(pmt_bytes(&[(0x24, &[])]));
    assert!(pmt.vvc_programs().unwrap().is_empty());

    for (raw, at) in [
        (pmt_bytes(&[(0x34, &[])]), 0),
        (pmt_bytes(&[(0x33, &[]), (0x34, &[]), (0x33, &[])]), 1),
        (pmt_bytes(&[(0x33, &[]), (0x34, &[]), (0x34, &[])]), 1),
    ] {
        reject(raw, &format!("body.stream[{at}].stream_type"));
    }
}

#[test]
fn section_integrity_precedes_topology_and_hand_built_indices_are_preflighted() {
    let mut raw = pmt_bytes(&[(0x34, SUBSET_HIERARCHY)]).to_vec();
    *raw.last_mut().unwrap() ^= 1;
    let report = PmtSection::inspect_bytes_with(Bytes::from(raw), VvcProgramCheck);
    assert!(matches!(
        report.parsed,
        Err(MpegTsFormatError::CrcMismatch { .. })
    ));
    assert_invalid(&report.tree, "crc32");

    let mut pmt = checked(pmt_bytes(&[
        (0x33, BASE_HIERARCHY),
        (0x34, SUBSET_HIERARCHY),
    ]));
    let TsDescriptor::Hierarchy(h) = &mut pmt.streams[1].descriptors[0] else {
        panic!()
    };
    h.hierarchy_embedded_layer_index = 64;
    assert!(matches!(
        pmt.vvc_programs(),
        Err(MpegTsFormatError::InvalidDescriptorField {
            field: "hierarchy_embedded_layer_index",
            value: 64,
            ..
        })
    ));
}

#[test]
fn hierarchy_errors_pin_the_actual_reference_even_when_its_scope_is_closed() {
    let path = "body.stream[0].descriptors.descriptor[1].hierarchy.hierarchy_embedded_layer_index";
    for (target, rest) in [
        (5, (0x33, &[][..])),           // missing layer 5
        (5, (0x0f, BASE_HIERARCHY)),    // points to another codec
        (9, (0x33, BASE_HIERARCHY)),    // self
        (6, (0x34, &subset(6, 9)[..])), // cycle
    ] {
        let descriptor = [SUBSET, &subset(9, target)].concat();
        let raw = pmt_bytes(&[(0x34, &descriptor), rest]);
        let tree = reject(raw, path);
        check_field(
            &tree,
            path,
            (12 + 5 + 18 + 4) * 8 + 2,
            6,
            SyntaxValue::UInt(target.into()),
        );
    }

    let raw = pmt_bytes(&[(0x33, &[BASE_HIERARCHY, &base(6)].concat())]);
    reject(
        raw,
        "body.stream[0].descriptors.descriptor[1].descriptor_tag",
    );
}

#[test]
fn topology_rejects_gaps_overlaps_and_ranges_that_leave_no_room_for_descendants() {
    let flag = "body.stream[0].descriptors.descriptor[0].vvc_video.temporal_layer_subset_flag";
    let raw = pmt_bytes(&[(0x33, VIDEO), (0x34, SUBSET)]);
    let tree = reject(raw, flag);
    check_field(&tree, flag, (12 + 5 + 6) * 8, 1, SyntaxValue::Bool(false));
    for upper in [0, 2] {
        let raw = pmt_bytes(&[(0x34, SUBSET), (0x33, &bounds(0, upper))]);
        let path =
            "body.stream[0].descriptors.descriptor[0].vvc_video.temporal_range.temporal_id_min";
        let tree = reject(raw, path);
        check_field(&tree, path, (12 + 5 + 16) * 8 + 5, 3, SyntaxValue::UInt(2));
    }
    let raw = pmt_bytes(&[(0x33, &bounds(0, 6)), (0x34, &[])]);
    reject(
        raw,
        "body.stream[0].descriptors.descriptor[0].vvc_video.temporal_range.temporal_id_max",
    );

    // Insufficient space for an intervening undeclared subset.
    let raw = pmt_bytes(&[
        (0x33, &[BASE_HIERARCHY, &bounds(0, 1)].concat()),
        (0x34, SUBSET_HIERARCHY),
        (0x34, &[&subset(10, 9)[..], SUBSET].concat()),
    ]);
    reject(
        raw,
        "body.stream[2].descriptors.descriptor[1].vvc_video.temporal_range.temporal_id_min",
    );
}

#[test]
fn partially_declared_siblings_reserve_whole_sublayers_without_guessing_a_pid_order() {
    let raw = pmt_bytes(&[
        (0x33, &[BASE_HIERARCHY, &bounds(0, 0)].concat()),
        (0x34, SUBSET_HIERARCHY),
        (0x34, &[&subset(3, 5)[..], &bounds(2, 3)].concat()),
        (0x34, &subset(8, 5)),
    ]);
    let pmt = checked(raw);
    let groups = pmt.vvc_programs().unwrap();
    for es in groups[0]
        .elements()
        .iter()
        .filter(|es| es.temporal_range.is_none())
    {
        assert_eq!(es.temporal_bounds(), range(1, 6));
        for tid in 0..=6 {
            assert_eq!(es.accepts_temporal_id(tid), matches!(tid, 1 | 4..=6));
        }
    }
}

#[test]
fn descriptor_conflicts_and_duplicate_pids_are_rejected_at_the_later_field() {
    let mut other = VIDEO.to_vec();
    other[5] = 0x34;
    let raw = pmt_bytes(&[(0x33, &[VIDEO, &other].concat())]);
    reject(
        raw,
        "body.stream[0].descriptors.descriptor[1].descriptor_tag",
    );
    let raw = pmt_bytes(&[(0x33, &[HRD_ONLY, HRD_90KHZ].concat())]);
    reject(
        raw,
        "body.stream[0].descriptors.descriptor[1].extension.extension_descriptor_tag",
    );
    let mut pmt = checked(pmt_bytes(&[(0x33, VIDEO), (0x0f, &[])]));
    pmt.streams[1].elementary_pid = pmt.streams[0].elementary_pid;
    let tree = reject(
        pmt.encode_to_bytes().unwrap(),
        "body.stream[1].pid_bits.elementary_pid",
    );
    check_field(
        &tree,
        "body.stream[1].pid_bits.elementary_pid",
        (12 + 5 + 8 + 1) * 8 + 3,
        13,
        SyntaxValue::UInt(0x100),
    );
    pmt.streams.swap(0, 1);
    reject(
        pmt.encode_to_bytes().unwrap(),
        "body.stream[1].pid_bits.elementary_pid",
    );
    pmt.streams[1].elementary_pid = Pid::NULL;
    reject(
        pmt.encode_to_bytes().unwrap(),
        "body.stream[1].pid_bits.elementary_pid",
    );
    pmt.streams[1].elementary_pid = pid(0x101);
    pmt.last_section_number = 1;
    reject(pmt.encode_to_bytes().unwrap(), "body.last_section_number");
}

#[test]
fn implicit_and_coded_clock_ratios_can_describe_the_same_timing() {
    // N/K = 2/600. Keep both encodings and an intervening descriptor
    // without a clock even when checking for conflicting declarations.
    let mut explicit = [
        0x3f, 15, 0x15, 0x7f, 0x7f, 0, 0, 0, 2, 0, 0, 2, 0x58, 0, 0, 0x0b, 0xb8,
    ];
    let no_timing = [0x3f, 2, 0x15, 0x7e];
    let descriptors = [HRD_90KHZ, &no_timing, &explicit].concat();
    let pmt = checked(pmt_bytes(&[(0x33, &descriptors)]));
    assert_eq!(pmt.streams[0].descriptors.len(), 3);
    explicit[12] += 1;
    let descriptors = [HRD_90KHZ, &no_timing, &explicit].concat();
    reject(
        pmt_bytes(&[(0x33, &descriptors)]),
        "body.stream[0].descriptors.descriptor[2].extension.extension_descriptor_tag",
    );
}

#[test]
fn every_contiguous_partition_round_trips_and_seven_layers_is_a_hard_limit() {
    // Each set bit marks the last TemporalId of one interval. Exhaust all
    // 127 non-empty choices, including every possible number of subsets.
    for ends in 1u8..=0x7f {
        let mut first = 0;
        let mut ranges = Vec::new();
        for last in 0..=6 {
            if ends & (1 << last) != 0 {
                ranges.push((pid(0x1ffe - u16::from(first)), range(first, last)));
                first = last + 1;
            }
        }
        let plan = VvcTemporalPlan::try_new(ranges[0].0, ranges.iter().copied().rev()).unwrap();
        let streams = ranges
            .iter()
            .rev()
            .map(|&(pid, _)| plan.pmt_stream(pid, video()).unwrap())
            .collect();
        let pmt = PmtSection::new(1, 0, plan.base_pid(), vec![], streams).unwrap();
        let parsed = checked(pmt.encode_to_bytes().unwrap());
        let videos = parsed.vvc_programs().unwrap();
        let mut seen = videos[0].temporal_observations();
        for tid in (0..first).rev() {
            let pid = plan.pid_for_temporal_id(tid).unwrap();
            seen.observe(pid, tid).unwrap();
        }
        assert!(plan.pid_for_temporal_id(first).is_none());
    }
    let mut hierarchy = vec![base(63)];
    hierarchy.extend((0..7).map(|index| subset(index, 63)));
    let entries = hierarchy
        .iter()
        .enumerate()
        .map(|(i, bytes)| (if i == 0 { 0x33 } else { 0x34 }, &bytes[..]))
        .collect::<Vec<_>>();
    checked(pmt_bytes(&entries[..7]));
    reject(pmt_bytes(&entries), "body.stream[7].stream_type");
}

fn video() -> VvcVideoDescriptor {
    let TsDescriptor::VvcVideo(video) = TsDescriptor::decode_exact(VIDEO).unwrap() else {
        panic!()
    };
    video
}

#[test]
fn sender_maps_every_temporal_id_once_and_emits_checked_dependencies() {
    let input = [
        (pid(0x111), range(5, 6)),
        (pid(0x122), range(0, 1)),
        (pid(0x101), range(2, 4)),
    ];
    let plan = VvcTemporalPlan::try_new(pid(0x122), input).unwrap();
    assert_eq!(plan.base_pid(), pid(0x122));
    assert_eq!(plan.ranges(), &[input[1], input[2], input[0]]);
    for (id, raw) in [0x122, 0x122, 0x101, 0x101, 0x101, 0x111, 0x111]
        .into_iter()
        .enumerate()
    {
        assert_eq!(plan.pid_for_temporal_id(id as u8), Some(pid(raw)));
    }
    assert_eq!(plan.pid_for_temporal_id(7), None);
    let streams = input.map(|(id, _)| plan.pmt_stream(id, video()).unwrap());
    let pmt = PmtSection::new(1, 0, plan.base_pid(), vec![], streams.into()).unwrap();
    let parsed = checked(pmt.encode_to_bytes().unwrap());
    let programs = parsed.vvc_programs().unwrap();
    for (index, (es, &(id, range))) in programs[0].elements().iter().zip(plan.ranges()).enumerate()
    {
        assert_eq!(es.stream.elementary_pid, id);
        assert_eq!(es.temporal_range, Some(range));
        let hierarchy = es.stream.hierarchies().next().unwrap();
        assert_eq!(hierarchy.hierarchy_layer_index, index as u8);
        assert_eq!(
            hierarchy.dependency_layer_index(),
            (index as u8).checked_sub(1)
        );
    }
    let mut bad = video();
    bad.temporal_range = Some(range(0, 2));
    assert!(plan.pmt_stream(plan.base_pid(), bad).is_err());
    assert!(plan.pmt_stream(pid(0x1f0), video()).is_err());
    let one = VvcTemporalPlan::try_new(input[1].0, [input[1]]).unwrap();
    assert_eq!(one.pid_for_temporal_id(2), None);
    assert_eq!(
        one.pmt_stream(one.base_pid(), video())
            .unwrap()
            .hierarchies()
            .count(),
        0
    );
}

#[test]
fn sender_rejects_wrong_base_reserved_or_reused_pid_and_noncontiguous_partitions() {
    let base = pid(0x100);
    let next = pid(0x101);
    for ranges in [
        vec![],
        vec![(base, range(1, 2))],
        vec![(next, range(0, 2))],
        vec![(next, range(0, 1)), (base, range(2, 3))],
        vec![(base, range(0, 1)), (base, range(2, 3))],
        vec![(base, range(0, 1)), (Pid::NULL, range(2, 3))],
        vec![(base, range(0, 1)), (Pid::PAT, range(2, 3))],
        vec![(base, range(0, 1)), (next, range(3, 4))],
        vec![(base, range(0, 1)), (next, range(1, 2))],
    ] {
        assert!(VvcTemporalPlan::try_new(base, ranges).is_err());
    }
    let all = (0..=6).map(|i| (pid(0x100 + u16::from(i)), range(i, i)));
    let mut ranges = all.collect::<Vec<_>>();
    let plan = VvcTemporalPlan::try_new(base, ranges.clone()).unwrap();
    assert_eq!(plan.pid_for_temporal_id(6), Some(pid(0x106)));
    ranges.push((pid(0x107), range(6, 6)));
    assert!(VvcTemporalPlan::try_new(base, ranges).is_err());
}

#[test]
fn observations_are_owned_atomic_and_reset_to_the_program_declaration() {
    let initial = {
        let pmt = checked(pmt_bytes(&[(0x34, &[]), (0x33, &[])]));
        pmt.vvc_programs().unwrap()[0].temporal_observations()
    };
    let base = pid(0x101);
    let enhancement = pid(0x100);
    let mut seen = initial.clone();
    seen.observe(base, 3).unwrap();
    let before = seen.clone();
    for (id, tid) in [
        (enhancement, 3), // duplicate layer
        (enhancement, 2), // different layer but below observed base layer
        (base, 6),        // would leave no room for the subset
        (base, u8::MAX),
        (pid(0x102), 1),
        (Pid::NULL, 4),
    ] {
        assert!(seen.observe(id, tid).is_err());
        assert_eq!(seen, before);
    }
    seen.observe(base, 3).unwrap();
    assert_eq!(seen, before);
    seen.observe(enhancement, 4).unwrap();
    seen.observe(base, 0).unwrap();
    seen.observe(enhancement, 6).unwrap();
    seen.reset();
    assert_eq!(seen, initial);
    seen.observe(enhancement, 2).unwrap();
    assert!(seen.observe(base, 3).is_err());

    let pmt = checked(pmt_bytes(&[(0x33, &bounds(0, 1)), (0x34, SUBSET)]));
    let mut fixed = pmt.vvc_programs().unwrap()[0].temporal_observations();
    fixed.observe(pid(0x101), 6).unwrap();
    fixed.reset();
    assert!(fixed.observe(pid(0x100), 2).is_err());
    assert!(fixed.observe(pid(0x101), 1).is_err());
}

#[test]
fn joint_sibling_observations_match_independent_enumeration_of_boundary_pairs() {
    // The two subsets both name the base. The PMT alone leaves their order
    // open. Enumerate every legally placed boundary as an independent oracle.
    let pmt = checked(pmt_bytes(&[
        (0x34, SUBSET_HIERARCHY),
        (0x33, BASE_HIERARCHY),
        (0x34, &subset(8, 5)),
    ]));
    let initial = pmt.vvc_programs().unwrap()[0].temporal_observations();
    let mut narrowed = initial.clone();
    assert!(narrowed.exclude_from_representation(pid(0x103), 2).is_err());
    assert!(narrowed.exclude_from_representation(pid(0x100), 7).is_err());
    assert_eq!(narrowed, initial);
    narrowed.exclude_from_representation(pid(0x100), 2).unwrap();
    let fixed = narrowed.clone();
    assert!(narrowed.observe(pid(0x102), 1).is_err());
    assert_eq!(narrowed, fixed);
    narrowed.observe(pid(0x100), 1).unwrap();
    narrowed.observe(pid(0x102), 2).unwrap();
    narrowed.reset();
    assert_eq!(narrowed, initial);

    let mut assignments = Vec::new();
    for base_end in 0..=4 {
        for middle_end in base_end + 1..=5 {
            for last_end in middle_end + 1..=6 {
                let base = 0..=base_end;
                let middle = base_end + 1..=middle_end;
                let last = middle_end + 1..=last_end;
                assignments.push([middle.clone(), base.clone(), last.clone()]);
                assignments.push([last, base, middle]);
            }
        }
    }
    for first in 0..=6 {
        for second in 0..=6 {
            for third in 0..=6 {
                let allowed = assignments.iter().any(|a| {
                    a[0].contains(&first) && a[1].contains(&second) && a[2].contains(&third)
                });
                let mut seen = initial.clone();
                let accepted = [first, second, third]
                    .into_iter()
                    .enumerate()
                    .all(|(i, tid)| seen.observe(pid(0x100 + i as u16), tid).is_ok());
                assert_eq!(
                    accepted, allowed,
                    "PID order TIDs {first}, {second}, {third}"
                );
                if !accepted {
                    continue;
                }
                for limit in 0..=6 {
                    // A descriptor on one sibling can exclude a picture on
                    // the other only if the latter sibling is above it.
                    let mut narrowed = seen.clone();
                    let can_exclude = assignments.iter().any(|a| {
                        a[0].contains(&first)
                            && a[1].contains(&second)
                            && a[2].contains(&third)
                            && *a[0].end() < limit
                    });
                    assert_eq!(
                        narrowed
                            .exclude_from_representation(pid(0x100), limit)
                            .is_ok(),
                        can_exclude
                    );
                    if !can_exclude {
                        assert_eq!(narrowed, seen);
                    }
                    narrowed.reset();
                    assert_eq!(narrowed, initial);
                }
            }
        }
    }
}
