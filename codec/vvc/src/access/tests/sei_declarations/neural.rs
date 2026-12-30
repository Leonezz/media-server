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
    inline_metadata(7, base, prompt, width, cost, None)
}

fn inline_metadata(
    id: u64,
    base: bool,
    prompt: Option<&[u8]>,
    width: u64,
    cost: Option<[u64; 5]>,
    usage: Option<u8>,
) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(16, 1).unwrap();
    b.write_ue(id).unwrap();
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
    if let Some(n) = usage {
        b.write_ue(4).unwrap();
        b.write_bits(4, n.into()).unwrap();
    } else {
        b.write_ue(0).unwrap();
    }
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

fn subpictures() -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
        .unwrap()
        .units()
        .iter()
        .map(|u| u.nal.clone())
        .collect()
}

fn part(flags: u8, data: &[u8]) -> Vec<u8> {
    [&[133, (2 + data.len()) as u8, 0x5a, flags][..], data].concat()
}

#[test]
fn neural_partial_base_identity_belongs_to_the_layer_clvs() {
    let units = subpictures();
    let mut other = BASE.to_vec();
    other[10] ^= 1; // Different URI tag, unchanged purpose and filter ID.
    let p = part(0xe0, BASE);
    let q = part(0x60, &other);
    for pair in [
        [&p[..], &q].concat(),
        [BASE, &q].concat(),
        [&p[..], &other].concat(),
    ] {
        let mut head = units[..6].to_vec();
        head.insert(2, prefix(0, pair));
        assert_eq!(physical(head).err(), Some(2));
    }
}

#[test]
fn neural_partial_base_is_checked_across_pictures() {
    let units = subpictures();
    let mut other = BASE.to_vec();
    other[10] ^= 1;
    for (head, later) in [
        (part(0xe0, BASE), other.clone()),
        (BASE.to_vec(), part(0x60, &other)),
        (part(0xe0, BASE), part(0x60, &other)),
    ] {
        let mut first = units[..6].to_vec();
        first.insert(2, prefix(0, head));
        let mut reader = VvcAccessUnitAssembler::default();
        single(&mut reader, &first).unwrap();
        let mut second = units[6..].to_vec();
        second.insert(0, prefix(0, later));
        assert_eq!(single(&mut reader.clone(), &second), Err(0));
        second[0] = prefix(0, part(0x60, BASE));
        single(&mut reader, &second).unwrap();
    }
}

#[test]
fn neural_same_target_id_checks_all_payload_bits_even_across_partial_selectors() {
    let mut units = subpictures()[..6].to_vec();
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

fn changing_prefix() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let order = |id: &[u8]| chain(7, 14, &[(210, 0, true, &[]), (211, 1, true, id)]);
    let base = inline_metadata(7, true, None, 15, None, Some(8));
    (
        order(ID7),
        order(&[7, 0x11]),
        pon(&[(0, &base), (1, ACTIVE)]),
    )
}

#[test]
fn neural_spo_cannot_inherit_a_prefix_over_subpicture_redeclarations() {
    let (first, changed, messages) = changing_prefix();
    let units = subpictures();
    let mut head = units[..6].to_vec();
    let mut tail = units[6..].to_vec();
    head.insert(2, prefix(0, first.clone()));
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &head).unwrap();
    tail.insert(0, prefix(0, messages.clone()));
    assert_eq!(single(&mut reader.clone(), &tail), Err(0));
    let scopes = [part(0xe0, &changed), part(0x60, &changed)].concat();
    tail.insert(0, prefix(0, scopes.clone()));
    single(&mut reader, &tail).unwrap();
    // The change can also predate this picture. A fresh whole-picture
    // declaration remains positive evidence even then.
    head[2] = prefix(0, [first.clone(), scopes].concat());
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &head).unwrap();
    single(&mut reader.clone(), &tail[1..]).unwrap();
    tail[0] = prefix(0, first);
    assert_eq!(single(&mut reader, &tail), Err(1));
}

#[test]
fn neural_spo_cannot_inherit_a_prefix_over_a_removed_layer_carrier() {
    let (first, changed, messages) = changing_prefix();
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..20].iter().map(|u| u.nal.clone()).collect();
    units.insert(18, prefix(3, messages));
    units.insert(16, prefix(0, nested(&changed)));
    units.insert(13, prefix(3, first.clone()));
    units.insert(7, prefix(0, first));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut source = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(source.push(n, i).unwrap());
    }
    groups.extend(source.finish().unwrap());
    assert_eq!(groups.len(), 2);
    let plan = survey
        .select(
            &groups[0],
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for au in groups {
        for (n, t) in plan.extract_au(au.into_units()).unwrap() {
            reader.push(n, t).unwrap();
        }
        reader.finish_access_unit().unwrap().unwrap();
    }
}

// H.274 §8.30.1.2. A prefix below includes its length and alignment;
// the last significant bit of the ID distinguishes 7 from 8.
const ID7: &[u8] = &[6, 0x11];
const ID8: &[u8] = &[6, 0x13];

fn chain(id: u8, usage: u8, entries: &[(u16, u8, bool, &[u8])]) -> Vec<u8> {
    let mut body = vec![id, usage << 4, ((entries.len() - 1) * 2) as u8];
    for &(kind, stage, wrapped, prefix) in entries {
        body.extend(
            ((u16::from(wrapped) << 15) | (kind << 1) | u16::from(!prefix.is_empty()))
                .to_be_bytes(),
        );
        body.push(stage);
    }
    for &(_, _, _, prefix) in entries {
        body.extend_from_slice(prefix);
    }
    body.push(0x40);
    message(213, body)
}

fn pon(entries: &[(u8, &[u8])]) -> Vec<u8> {
    let mut body = vec![0, 7, (entries.len() - 1) as u8];
    for &(stage, data) in entries {
        body.push(stage);
        body.extend_from_slice(data);
    }
    message(214, body)
}

#[test]
fn neural_actual_characteristics_qualify_the_spo_id_only_in_matching_stages() {
    let order = |wrapped, prefix: &[u8], target: &[u8]| {
        chain(
            7,
            8,
            &[(210, 0, wrapped, prefix), (211, 1, wrapped, target)],
        )
    };
    for prefix in [&[][..], &[15, 0, 1]] {
        for wrapped in [false, true] {
            let data = if wrapped {
                pon(&[(0, BASE)])
            } else {
                BASE.to_vec()
            };
            let good = order(wrapped, prefix, ID7);
            let bad = order(wrapped, prefix, ID8);
            physical(picture(0, &[&data, &good])).unwrap();
            assert_eq!(physical(picture(0, &[&data, &bad])).err(), Some(5));
            assert_eq!(
                single(
                    &mut VvcAccessUnitAssembler::default(),
                    &picture(0, &[&bad, &data])
                ),
                Err(6)
            );
            // Both the PON-target association and whether the step
            // actually accepts a wrapped 210 must be considered.
            physical(picture(0, &[&data, &order(!wrapped, prefix, ID8)])).unwrap();
        }
    }
    physical(picture(0, &[BASE, &order(false, &[15, 0, 2], ID8)])).unwrap();
    // An unprefixed later stage could activate ID 7.
    let free = chain(
        7,
        8,
        &[
            (210, 0, false, &[]),
            (211, 1, false, ID8),
            (211, 2, true, &[]),
        ],
    );
    physical(picture(0, &[BASE, &free])).unwrap();
}

#[test]
fn neural_spo_last_process_uses_the_selected_explicit_suitability_pair() {
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let change = inline_metadata(7, false, None, 15, None, Some(8));
    let pair = [&base[..], &change].concat();
    let wrong = chain(7, 8, &[(211, 1, false, ID7)]);
    let ok = chain(7, 14, &[(211, 1, false, ID7)]);
    physical(picture(0, &[&ok, &pair, ACTIVE])).unwrap();
    physical(picture(0, &[&wrong, &pair, UPDATED])).unwrap();
    assert_eq!(physical(picture(0, &[&ok, &pair, UPDATED])).err(), Some(7));
    assert_eq!(
        physical(picture(0, &[&wrong, &pair, ACTIVE])).err(),
        Some(7)
    );
    // A missing extension does not signal an explicit pair of zeroes.
    physical(picture(0, &[&wrong, BASE, ACTIVE])).unwrap();
    // A property following the last process does not change that process.
    let property = chain(7, 8, &[(211, 1, false, &[]), (144, 2, false, &[])]);
    assert_eq!(
        physical(picture(0, &[&property, &base, ACTIVE])).err(),
        Some(7)
    );
    for unrelated in [
        chain(7, 8, &[(211, 1, false, ID8)]),
        chain(7, 8, &[(211, 1, true, ID7)]),
        chain(7, 8, &[(211, 1, false, ID7), (19, 2, false, &[])]),
    ] {
        physical(picture(0, &[&unrelated, &base, ACTIVE])).unwrap();
    }
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&wrong, &base])).unwrap();
    assert_eq!(single(&mut reader.clone(), &picture(1, &[ACTIVE])), Err(1));
    single(&mut reader, &picture(1, &[&change, UPDATED])).unwrap();
    single(&mut reader, &picture(2, &[UPDATED])).unwrap();
}

#[test]
fn neural_spo_uses_the_pre_vcl_update_even_for_a_suffix_activation() {
    for (first, next, ok) in [(14, 8, true), (8, 14, false)] {
        let first = inline_metadata(7, false, None, 15, None, Some(first));
        let next = inline_metadata(7, false, None, 15, None, Some(next));
        let order = chain(7, 14, &[(211, 1, false, ID7)]);
        let mut r = VvcAccessUnitAssembler::default();
        let pair = [&inline(true, None, 15, None)[..], &first].concat();
        single(&mut r, &picture(0, &[&order, &pair])).unwrap();
        let mut units = picture(1, &[]);
        let payload = prefix(0, [&next[..], UPDATED].concat());
        units.insert(
            2,
            VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                payload.payload().clone(),
            )
            .unwrap(),
        );
        assert_eq!(single(&mut r, &units), if ok { Ok(()) } else { Err(2) });
    }
}

#[test]
fn neural_spo_wrapped_use_is_checked_across_containers_without_escaping_the_chain() {
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let c = pon(&[(0, &base)]);
    let a = pon(&[(1, ACTIVE)]);
    let good = chain(7, 14, &[(210, 0, true, &[]), (211, 1, true, ID7)]);
    let wrong = chain(7, 8, &[(210, 0, true, &[]), (211, 1, true, ID7)]);
    for skip in [0, 4096] {
        let mut data = [42, 1, 0x55].repeat(skip);
        data.extend(nested(&c));
        let mut second = [42, 1, 0x55].repeat(skip);
        second.extend(nested(&a));
        let au = VvcAccessUnit::try_new(None, picture(0, &[&data, &second, &good])).unwrap();
        assert_eq!(au.neural_updates().count(), 0);
        assert_eq!(
            physical(picture(0, &[&data, &second, &wrong])).err(),
            Some(6)
        );
    }
    // Chain 8 or an unwrapped final entry does not consume chain 7's activation.
    let mut other = a.clone();
    other[3] = 8;
    physical(picture(0, &[&c, &other, &wrong])).unwrap();
    let direct = chain(7, 8, &[(210, 0, true, &[]), (211, 1, false, ID7)]);
    physical(picture(0, &[&c, &a, &direct])).unwrap();
    // The PON can match one stage without all of its children applying.
    let selected = chain(7, 8, &[(210, 0, true, &[]), (211, 1, true, &[7, 0x11])]);
    physical(picture(0, &[&pon(&[(0, &base), (1, ACTIVE)]), &selected])).unwrap();
}

#[test]
fn neural_spo_matching_respects_whole_picture_and_layer_coverage() {
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let wrong = chain(7, 8, &[(211, 1, false, ID7)]);
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ilrp.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..13].iter().map(|u| u.nal.clone()).collect();
    units.insert(11, prefix(1, ACTIVE.to_vec()));
    units.insert(6, prefix(0, [&nested(&base)[..], &wrong].concat()));
    physical(units.clone()).unwrap();
    units[6] = prefix(0, [nested(&base), nested(&wrong)].concat());
    assert_eq!(physical(units).err(), Some(12));

    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    let part = |m: &[u8]| [&[133, (m.len() + 2) as u8, 0x5a, 0xe0][..], m].concat();
    for ms in [
        [&base[..], &wrong, &part(ACTIVE)].concat(),
        [&base[..], &part(&wrong), ACTIVE].concat(),
    ] {
        let mut pu = units.clone();
        pu.insert(2, prefix(0, ms));
        physical(pu).unwrap();
    }
    units.insert(2, prefix(0, [&base[..], &wrong, ACTIVE].concat()));
    assert_eq!(physical(units).err(), Some(2));
}

#[test]
fn neural_spo_full_product_and_limit_share_only_prefix_evidence() {
    // 256 chains × 128 entries and 256 actual PON children. Include
    // an unwrapped stage to test the last two available direct records.
    let mut steps = vec![(210, 0, true, &[][..]); 126];
    steps.extend([(210, 0, false, &[][..]), (211, 1, true, &[][..])]);
    let orders: Vec<_> = (0..=u8::MAX).flat_map(|id| chain(id, 8, &steps)).collect();
    let mut body = vec![255];
    body.extend(0..=u8::MAX);
    body.push(255);
    for id in 0..256 {
        body.push(0);
        body.extend(inline_metadata(id, true, None, 15, None, None));
    }
    let container = message(214, body);
    let mut direct = Vec::new();
    for id in 512..514 {
        direct.extend(inline_metadata(id, true, None, 15, None, None));
    }
    physical(picture(0, &[&orders, &container, &direct])).unwrap();
    direct.extend(inline_metadata(514, true, None, 15, None, None));
    assert!(physical(picture(0, &[&orders, &container, &direct])).is_err());
}

#[test]
fn neural_pon_uses_a_unique_prior_definition_only_within_its_layer_and_chain() {
    let order = chain(7, 8, &[(210, 0, true, &[]), (211, 1, true, ID7)]);
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let a = pon(&[(1, ACTIVE)]);
    let c = pon(&[(0, &base)]);
    for skip in [0, 4096] {
        let mut payload = [42, 1, 1].repeat(skip);
        payload.extend(nested(&c));
        let mut reader = VvcAccessUnitAssembler::default();
        single(&mut reader, &picture(0, &[&payload, &order])).unwrap();
        let mut alt = a.clone();
        alt[3] = 8;
        single(&mut reader.clone(), &picture(1, &[&alt])).unwrap();
        single(&mut reader.clone(), &picture(1, &[])).unwrap();
        let mut failed = reader.clone();
        assert_eq!(single(&mut failed, &picture(1, &[&a])), Err(1));
        single(&mut failed, &picture(0, &[&order, &a])).unwrap();

        // An observed change of prefix leaves the chain shape intact, but
        // does not prove the previous variant still supplies a target.
        let variant = chain(7, 8, &[(210, 0, true, &[]), (211, 1, true, &[7, 0x10])]);
        single(&mut reader.clone(), &picture(1, &[&variant, &a])).unwrap();
        single(&mut reader, &picture(0, &[&order, &a])).unwrap();
    }
}

#[test]
fn neural_pon_preserves_the_last_pre_vcl_selection_and_releases_unavailable_usage() {
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let change = |usage| inline_metadata(7, false, None, 15, None, usage);
    let order = chain(7, 14, &[(210, 0, true, &[]), (211, 1, true, ID7)]);
    let active = pon(&[(1, UPDATED)]);
    for (first, next, valid) in [(14, 8, true), (8, 14, false)] {
        let mut reader = VvcAccessUnitAssembler::default();
        let c = pon(&[(0, &base), (0, &change(Some(first)))]);
        single(&mut reader, &picture(0, &[&order, &c])).unwrap();
        let mut units = picture(1, &[]);
        let suffix = pon(&[(0, &change(Some(next))), (1, UPDATED)]);
        let payload = prefix(0, suffix);
        units.insert(
            2,
            VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                payload.payload().clone(),
            )
            .unwrap(),
        );
        let mut with_suffix = reader.clone();
        let result = single(&mut with_suffix, &units);
        if valid {
            result.unwrap();
            assert_eq!(
                single(&mut with_suffix.clone(), &picture(2, &[&active])),
                Err(1)
            );
            single(&mut with_suffix, &picture(2, &[&pon(&[(1, ACTIVE)])])).unwrap();
        } else {
            assert_eq!(result, Err(2));
        }
        single(&mut reader, &picture(1, &[&pon(&[(0, &change(None))])])).unwrap();
        single(&mut reader, &picture(2, &[&active])).unwrap();
    }
}

#[test]
fn neural_pon_history_is_layer_scoped_and_a_removed_carrier_cannot_restore_old_usage() {
    let order = chain(7, 14, &[(210, 0, true, &[]), (211, 1, true, ID7)]);
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let change = |usage| pon(&[(0, &inline_metadata(7, false, None, 15, None, Some(usage)))]);
    let carrier = [order, pon(&[(0, &base)]), change(8)];
    let first = carrier.concat();
    let active = pon(&[(1, UPDATED)]);
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let units: Vec<_> = stream.units().iter().map(|u| u.nal.clone()).collect();
    for shared in [false, true] {
        let mut case = units[..20].to_vec();
        case.insert(18, prefix(3, active.clone()));
        case.insert(
            7,
            prefix(
                0,
                if shared {
                    carrier.iter().flat_map(|message| nested(message)).collect()
                } else {
                    first.clone()
                },
            ),
        );
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in case.into_iter().enumerate() {
            reader.push(n, i).unwrap();
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(result.is_err(), shared);
        if shared {
            assert_eq!(at, Some(19));
        }
    }
    // The second PU updates ID 7 for both layers, carried by layer zero.
    // C.6 removes that carrier when only layer three is extracted.
    let mut units = units;
    units.insert(23, prefix(3, active));
    units.insert(16, prefix(0, nested(&change(14))));
    units.insert(13, prefix(3, first));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut source = VvcAccessUnitSplitter::default();
    let mut groups = vec![];
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(source.push(n, i).unwrap());
    }
    groups.extend(source.finish().unwrap());
    assert_eq!(groups.len(), 3);
    let plan = survey
        .select(
            &groups[0],
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (i, au) in groups.into_iter().enumerate() {
        for (nal, tag) in plan.extract_au(au.into_units()).unwrap() {
            assert!(reader.push(nal, tag).unwrap().is_none());
        }
        let chosen = reader.finish_access_unit().unwrap().unwrap();
        assert_eq!(chosen.processing_updates().count(), [3, 0, 1][i]);
        assert_eq!(chosen.neural_updates().count(), 0);
    }
}

#[test]
fn neural_pon_omits_a_partial_update_without_reusing_stale_whole_picture_evidence() {
    let order = chain(7, 14, &[(210, 0, true, &[]), (211, 1, true, ID7)]);
    let base = inline_metadata(7, true, None, 15, None, Some(14));
    let previous = inline_metadata(7, false, None, 15, None, Some(8));
    let next = pon(&[(0, &inline_metadata(7, false, None, 15, None, Some(14)))]);
    let partial = [&[133, (next.len() + 2) as u8, 0x5a, 0xe0][..], &next].concat();
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units().iter().map(|u| u.nal.clone()).collect();
    units.insert(6, prefix(0, pon(&[(1, UPDATED)])));
    let mut reader = VvcAccessUnitAssembler::default();
    let mut head = units[..6].to_vec();
    head.insert(
        2,
        prefix(0, [order, pon(&[(0, &base), (0, &previous)])].concat()),
    );
    single(&mut reader, &head).unwrap();
    assert_eq!(single(&mut reader.clone(), &units[6..]), Err(0));
    units.insert(6, prefix(0, partial));
    single(&mut reader, &units[6..]).unwrap();
}

#[test]
fn neural_pon_catalogue_charges_distinct_live_slots_and_reclaims_them() {
    let mut steps = vec![(210, 0, true, &[][..]); 127];
    steps.push((211, 1, true, &[]));
    let orders: Vec<_> = (0..=u8::MAX).flat_map(|id| chain(id, 8, &steps)).collect();
    let container = |first, last, base, usage| {
        let mut body = vec![u8::MAX];
        body.extend(0..=u8::MAX);
        body.push((last - first) as u8);
        for id in first..=last {
            body.push(0);
            body.extend(inline_metadata(id, base, None, 15, None, usage));
        }
        message(214, body)
    };
    // Exhaust the 256 × (129 order entries + 257 retained facts)
    // budget across two AUs while keeping each AU's work below its cap.
    let first = container(0, 255, true, Some(8));
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&orders, &first])).unwrap();
    let one = container(8, 8, false, Some(8));
    single(&mut reader, &picture(1, &[&one])).unwrap();
    let two = container(7, 7, false, Some(8));
    assert_eq!(single(&mut reader.clone(), &picture(2, &[&two])), Err(1));
    single(&mut reader.clone(), &picture(2, &[&one])).unwrap();
    let remove = container(8, 8, false, None);
    single(&mut reader.clone(), &picture(2, &[&remove, &two])).unwrap();
    single(&mut reader, &picture(0, &[&orders, &first])).unwrap();
}
