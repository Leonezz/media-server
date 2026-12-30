//! VTM 24.0 prefix characteristics and suffix activation for ID 7.
use super::*;
use VvcNeuralUpdateKind as Kind;
const BASE:&[u8]=b"\xd2\x39\x00\x01\x11\x40tag:example.org,2026:nn\0urn:example:filter\0\xcb\x6a\xd8\x40\x21\x88\xcc\x01\x00\xe0";
const ACTIVE: &[u8] = &[211, 3, 0x10, 0xc5, 0x10];
const CANCEL: &[u8] = &[211, 1, 0x11];
const UPDATED: &[u8] = &[211, 3, 0x10, 0x85, 0x10];

fn update() -> Vec<u8> {
    let mut data = BASE.to_vec();
    data[4] &= !1;
    data
}

#[test]
fn neural_pu_pair_order_and_identity_precede_discard_and_detail_limits() {
    let change = update();
    let pair = [BASE, &change].concat();
    for skip in [0, 4096] {
        let mut data = [42, 1, 77].repeat(skip);
        data.extend(nested(BASE));
        let au = VvcAccessUnit::try_new(None, picture(0, &[&data, ACTIVE])).unwrap();
        let events: Vec<_> = au.neural_updates().collect();
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|e| e.whole_picture && e.before_first_vcl && e.target_known)
        );
        assert_eq!(
            (events[0].nal, events[0].rbsp_offset),
            (5, (skip * 3 + 5) as u32)
        );
        assert_eq!(
            events[0].kind,
            Kind::Characteristics {
                id: 7,
                base: true,
                ignored: false
            }
        );
        assert_eq!(
            events[1].kind,
            Kind::Activation {
                target_id: 7,
                base: true,
                persistent: true
            }
        );
        assert_eq!(physical(picture(0, &[&data, &change])).err(), Some(6));
        assert_eq!(physical(picture(0, &[ACTIVE, &data])).err(), Some(6));
        assert_eq!(
            physical(picture(0, &[&data, ACTIVE, CANCEL])).err(),
            Some(7)
        );
    }
    physical(picture(0, &[&pair, UPDATED])).unwrap();
    for bad in [
        [BASE, BASE].concat(),
        [&change[..], BASE].concat(),
        [&pair[..], &change].concat(),
    ] {
        assert_eq!(physical(picture(0, &[&bad])).err(), Some(5));
    }
    assert_eq!(physical(picture(0, &[BASE, UPDATED])).err(), Some(6));
    assert_eq!(physical(picture(0, &[ACTIVE])).err(), Some(5));
}

use wire_codec::{BitWrite, MsbBitWriter};

fn message(kind: u8, data: Vec<u8>) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend(std::iter::repeat_n(255, data.len() / 255));
    out.push((data.len() % 255) as u8);
    out.extend(data);
    out
}

// §8.28.1.1, a real-valued luma tensor. The last two bytes stand in for
// an ISO/IEC 15938-17 payload. They are deliberately not executable.
fn inline(base: bool, prompt: Option<&[u8]>, width: u64, cost: Option<[u64; 5]>) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(16, 1).unwrap();
    b.write_ue(7).unwrap();
    b.write_bit(base);
    b.write_ue(0).unwrap();
    b.write_bit(true);
    b.write_ue(0).unwrap();
    b.write_bit(false);
    b.write_ue(0).unwrap();
    b.write_ue(if prompt.is_some() { 2 } else { 0 }).unwrap();
    if let Some(prompt) = prompt {
        b.write_bit(true);
        b.byte_align_zero();
        b.write_bytes(prompt).unwrap();
        b.write_bytes(&[0]).unwrap();
    }
    for v in [0, 0, 0] {
        b.write_ue(v).unwrap();
    }
    b.write_bit(false);
    b.write_ue(0).unwrap();
    b.write_bit(true);
    for v in [width, 15, 0] {
        b.write_ue(v).unwrap();
    }
    b.write_bit(cost.is_some());
    if let Some([ty, log, n, k, size]) = cost {
        b.write_bits(2, ty).unwrap();
        if ty != 2 {
            b.write_bits(2, log).unwrap();
        }
        b.write_bits(6, n).unwrap();
        b.write_ue(k).unwrap();
        b.write_ue(size).unwrap();
    }
    b.write_ue(0).unwrap();
    b.byte_align_zero();
    b.write_bytes(&[0x70, 0x1a]).unwrap();
    message(210, b.into_vec())
}

fn activation(flags: &[bool], prompt: bool, seed: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(7).unwrap();
    b.write_bits(4, 0b0011).unwrap();
    b.write_ue(flags.len() as u64).unwrap();
    for &flag in flags {
        b.write_bit(flag);
    }
    b.write_bit(prompt);
    if prompt {
        b.byte_align_zero();
        b.write_bytes(b"new\0").unwrap();
    }
    b.write_bit(seed);
    if seed {
        b.write_bits(16, 1).unwrap();
    }
    b.write_bit(false);
    b.write_rbsp_trailing_bits();
    message(211, b.into_vec())
}

#[test]
fn neural_base_bytes_and_non_cumulative_cost_across_pictures() {
    let terms = [0, 1, 6, 2, 512];
    let base = inline(true, None, 15, Some(terms));
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&base, ACTIVE])).unwrap();
    let mut other = base.clone();
    *other.last_mut().unwrap() ^= 1;
    assert_eq!(single(&mut reader.clone(), &picture(1, &[&other])), Err(1));
    // The update is relative to the original. A smaller first update
    // does not restrict the second, and repeating a base does not reset it.
    for cost in [None, Some([0, 0, 1, 1, 1]), Some(terms)] {
        let mut r = reader.clone();
        let u = inline(false, None, 15, cost);
        single(&mut r, &picture(1, &[&u, UPDATED])).unwrap();
        single(&mut r.clone(), &picture(2, &[&base, UPDATED])).unwrap();
        single(
            &mut r,
            &picture(2, &[&inline(false, None, 15, Some(terms)), UPDATED]),
        )
        .unwrap();
    }
    for terms in [
        [1, 1, 6, 2, 512],
        [0, 2, 6, 2, 512],
        [0, 1, 0, 2, 512],
        [0, 1, 7, 2, 512],
        [0, 1, 6, 0, 512],
        [0, 1, 6, 3, 512],
        [0, 1, 6, 2, 0],
        [0, 1, 6, 2, 513],
    ] {
        let bad = inline(false, None, 15, Some(terms));
        assert_eq!(
            single(&mut reader.clone(), &picture(1, &[&bad])),
            Err(1),
            "{terms:?}"
        );
    }
    for terms in [None, Some([0, 1, 0, 0, 0])] {
        let pair = [
            inline(true, None, 15, terms),
            inline(false, None, 15, Some([0, 1, 1, 1, 1])),
        ]
        .concat();
        assert_eq!(physical(picture(0, &[&pair])).err(), Some(5));
    }
    let width = inline(false, None, 16, None);
    // No properties on the update, but its purpose still has to match.
    let purpose = message(210, vec![0, 16, 0x10, 0x80, 0xad]);
    for bad in [&width, &purpose] {
        assert_eq!(single(&mut reader.clone(), &picture(1, &[bad])), Err(1));
    }
    let mut r = reader.clone();
    single(&mut r, &picture(0, &[&other])).unwrap();
    assert_eq!(single(&mut r, &picture(1, &[&base])), Err(1));
    // Failed state cannot escape to the next IDR.
    single(&mut r, &picture(0, &[&base])).unwrap();
    assert_eq!(single(&mut reader, &picture(0, &[UPDATED])), Err(5));
    assert_eq!(physical(picture(0, &[&update()])).err(), Some(5));
}

#[test]
fn neural_activation_checks_outputs_extensions_and_unretained_prompt_bytes() {
    for (flags, prompt, seed) in [
        (vec![false], false, false),
        (vec![true, true], false, false),
        (vec![], true, false),
        (vec![], false, true),
    ] {
        let invalid = activation(&flags, prompt, seed);
        assert_eq!(physical(picture(0, &[BASE, &invalid])).err(), Some(6));
    }
    let empty = inline(true, Some(b""), 15, None);
    let replace = activation(&[], true, false);
    physical(picture(0, &[&empty, &replace])).unwrap();
    assert_eq!(physical(picture(0, &[&empty, ACTIVE])).err(), Some(6));
    for len in [4, 524_300] {
        let mut prompt = vec![b'p'; len];
        let mut original = [42, 1, 0x42].repeat(4096);
        original.extend(inline(true, Some(&prompt), 15, None));
        let mut r = VvcAccessUnitAssembler::default();
        single(&mut r, &picture(0, &[&original, ACTIVE])).unwrap();
        let u = inline(false, Some(&prompt), 15, None);
        single(&mut r.clone(), &picture(1, &[&u, UPDATED])).unwrap();
        prompt[len - 1] = b'q';
        let bad = inline(false, Some(&prompt), 15, None);
        assert_eq!(single(&mut r, &picture(1, &[&bad])), Err(1));
    }
}

#[test]
fn neural_suffix_binding_uses_the_actual_pu_output_flag_and_first_vcl() {
    for visible in [false, true] {
        let mut units = picture(0, &[BASE]);
        // trace_headers: pps_output_flag_present_flag at bit 57. Insert
        // ph_pic_output_flag at bit 34 and shift through byte_alignment().
        units[2] = edited(&units[2], |p| p[5] |= 0x40);
        units[6] = edited(&units[6], |p| {
            p[2..6].copy_from_slice(&[if visible { 0x6a } else { 0x4a }, 0x78, 0x0d, 0xf0])
        });
        let base = VvcAccessUnit::try_new(None, units.clone()).unwrap();
        assert_eq!(base.picture_header().ph_pic_output_flag, Some(visible));
        units.insert(
            7,
            nal(VvcNaluType::SuffixSeiNut, &[211, 3, 0x10, 0xc5, 0x10, 0x80]),
        );
        if visible {
            let au = VvcAccessUnit::try_new(None, units).unwrap();
            let last = au.neural_updates().last().unwrap();
            assert!(last.target_known && !last.before_first_vcl);
        } else {
            assert_eq!(
                single(&mut VvcAccessUnitAssembler::default(), &units),
                Err(7)
            );
        }
    }
}

#[test]
fn neural_cold_unknown_and_ignored_declarations_do_not_fabricate_history() {
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let cold = VvcAccessUnit::try_new(Some(first.config().clone()), picture(1, &[ACTIVE])).unwrap();
    let event = cold.neural_updates().next().unwrap();
    assert!(event.whole_picture && !event.target_known);
    let mut ignored = BASE.to_vec();
    ignored[2] = 1; // reserved purpose
    let au = VvcAccessUnit::try_new(None, picture(0, &[&ignored, ACTIVE])).unwrap();
    let updates: Vec<_> = au.neural_updates().collect();
    assert!(matches!(
        updates[0].kind,
        Kind::Characteristics { ignored: true, .. }
    ));
    assert!(!updates[1].target_known);
    let au =
        VvcAccessUnit::try_new(None, picture(0, &[&[210, 1, 2], ACTIVE, &[211, 1, 0]])).unwrap();
    let updates: Vec<_> = au.neural_updates().collect();
    assert_eq!(updates[0].kind, Kind::InvalidCharacteristics);
    assert_eq!(updates[2].kind, Kind::InvalidActivation);
    assert!(!updates.iter().any(|u| u.target_known));
    // The first update here is in the suffix and cannot retrospectively
    // supply a pre-VCL definition to this picture.
    let mut units = picture(0, &[BASE]);
    let change = update();
    let suffix = prefix(0, [change.as_slice(), UPDATED].concat());
    // Use a new picture so these are distinct physical PUs.
    let mut r = VvcAccessUnitAssembler::default();
    single(&mut r, &units).unwrap();
    units = picture(1, &[]);
    units.insert(
        2,
        VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
            suffix.payload().clone(),
        )
        .unwrap(),
    );
    for (i, n) in units.into_iter().enumerate() {
        r.push(n, i).unwrap();
    }
    let a = r.finish().unwrap().unwrap();
    assert!(!a.neural_updates().last().unwrap().target_known);
    let units = picture(2, &[UPDATED]);
    for (i, n) in units.into_iter().enumerate() {
        r.push(n, i).unwrap();
    }
    assert!(
        r.finish()
            .unwrap()
            .unwrap()
            .neural_updates()
            .next()
            .unwrap()
            .target_known
    );
}

#[test]
fn neural_same_target_id_checks_all_payload_bits_even_across_partial_selectors() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    let part =
        |flags: u8, data: &[u8]| [&[133, (2 + data.len()) as u8, 0x5a, flags][..], data].concat();
    let mut parts = part(0xe0, ACTIVE);
    parts.extend(part(0x60, ACTIVE));
    units.insert(2, prefix(0, [BASE, &parts].concat()));
    let group = physical(units.clone()).unwrap();
    let events: Vec<_> = group.neural_updates(VvcLayerId::BASE).collect();
    assert_eq!(events.len(), 3);
    assert!(events[0].target_known);
    assert!(
        events[1..]
            .iter()
            .all(|e| !e.whole_picture && !e.target_known)
    );
    let a = part(0xe0, ACTIVE);
    let b = part(0x60, CANCEL);
    units[2] = prefix(0, [BASE, &a, &b].concat());
    assert_eq!(physical(units).err(), Some(2));
}

#[test]
fn neural_layered_bindings_use_target_layers_and_complete_au_sources() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ilrp.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..13].iter().map(|u| u.nal.clone()).collect();
    units.insert(11, prefix(1, ACTIVE.to_vec()));
    units.insert(6, prefix(0, [&nested(BASE)[..], CANCEL].concat()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let group = physical(units.clone()).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&group, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (nal, tag) in plan.extract_au(group).unwrap() {
        reader.push(nal, tag).unwrap();
    }
    let au = reader.finish().unwrap().unwrap();
    for (i, pu) in au.pictures().enumerate() {
        let events = pu.neural_updates().collect::<Vec<_>>();
        assert_eq!(events, au.neural_updates(pu.layer_id()).collect::<Vec<_>>());
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.target_known));
        assert_eq!(*au.units()[events[0].nal].1.original(), 6);
        assert_eq!(*au.units()[events[1].nal].1.original(), [6, 12][i]);
    }
    units[6] = prefix(0, [&nested(BASE)[..], &nested(CANCEL)].concat());
    assert_eq!(physical(units).err(), Some(12));
}

#[test]
fn neural_removed_carrier_does_not_turn_a_valid_target_into_a_missing_base() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..20].iter().map(|u| u.nal.clone()).collect();
    units.insert(18, prefix(3, ACTIVE.to_vec()));
    units.insert(7, prefix(0, nested(BASE)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut source = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(source.push(n, i).unwrap());
    }
    groups.extend(source.finish().unwrap());
    assert_eq!(groups.len(), 2);
    let layer = VvcLayerId::try_from(3u8).unwrap();
    let plan = survey
        .select(
            &groups[0],
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (i, au) in groups.into_iter().enumerate() {
        let event = au.neural_updates(layer).next().unwrap();
        assert_eq!(au.units()[event.nal].1, [7, 19][i]);
        assert!(event.target_known);
        for (n, t) in plan.extract_au(au.into_units()).unwrap() {
            reader.push(n, t).unwrap();
        }
        let chosen = reader.finish_access_unit().unwrap().unwrap();
        assert_eq!(chosen.neural_updates().count(), i);
        if i == 1 {
            let local = chosen.neural_updates().next().unwrap();
            assert!(!local.target_known);
            assert_eq!(chosen.units()[local.nal].1.original(), &19);
        }
    }
}
