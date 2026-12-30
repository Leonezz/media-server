//! H.274 §8.36.1.2. Actual DPB release and origin tracking.

use super::*;
use VvcFaceVideoRole::{Base, Driving, Fusion};
use wire_codec::{BitWrite, MsbBitWriter, ebsp::rbsp_vec_to_ebsp_bytes};

const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");

fn message(id: u32, count: u16, role: VvcFaceVideoRole, network: bool, key: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(id.into()).unwrap();
    b.write_ue(count.into()).unwrap();
    if count == 0 {
        b.write_bit(role == Base);
        if role == Base {
            b.write_bit(network);
            if network {
                b.write_ue(0).unwrap();
            }
            b.write_bit(key);
            if key {
                b.write_bits(5, 16).unwrap(); // unspecified purpose, defaults
            }
        } else {
            b.write_bit(role == Fusion);
        }
    }
    b.write_bits(9, 0b010110110).unwrap(); // one 2D point at zero
    if network {
        b.byte_align_zero();
        b.write_bits(8, 0xaa).unwrap(); // inert data
    } else {
        b.write_bit(true);
        b.byte_align_zero();
    }
    let bytes = b.into_vec();
    [vec![223, bytes.len() as u8], bytes].concat()
}
fn base(id: u32) -> Vec<u8> {
    message(id, 0, Base, true, false)
}
fn drive(id: u32) -> Vec<u8> {
    message(id, 0, Driving, false, false)
}
fn key(id: u32) -> Vec<u8> {
    message(id, 0, Base, true, true)
}

fn with_updates(data: &[u8], messages: &[Vec<u8>], eob: bool) -> Vec<VvcNalUnit> {
    let mut updates = messages.iter();
    let mut stream = Vec::new();
    for unit in nals(data) {
        let h = unit.header();
        stream.push(unit);
        if h.nal_unit_type.is_vcl()
            && let Some(m) = updates.next()
            && !m.is_empty()
        {
            let mut suffix = VvcNaluHeader::new(VvcNaluType::SuffixSeiNut);
            suffix.nuh_layer_id = h.nuh_layer_id;
            suffix.nuh_temporal_id_plus1 = h.nuh_temporal_id_plus1;
            let body = rbsp_vec_to_ebsp_bytes([m.as_slice(), &[0x80]].concat());
            stream.push(VvcNalUnit::try_new(suffix, body).unwrap());
        }
    }
    if eob {
        stream.push(nal(VvcNaluType::EobNut, &[]));
    }
    stream
}

fn ordered(messages: &[Vec<u8>]) -> Vec<VvcAccessUnit> {
    assemble(with_updates(TIMING, messages, true))
}

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcFaceVideoOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (id, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, id).unwrap().face_video);
    }
    for event in &out {
        for source in [
            Some(event.source),
            event.base,
            event.fusion,
            event.translator,
        ]
        .into_iter()
        .flatten()
        {
            assert!(
                aus[source.id]
                    .face_video_updates()
                    .any(|u| (u.nal, u.rbsp_offset) == (source.nal, source.rbsp_offset))
            );
        }
    }
    out
}

#[test]
fn face_video_reserved_mode_breaks_only_its_own_output_history_at_release() {
    // Suffix GFV #7, count 0, base, nn_mode_idc=2, one zero keypoint.
    let blocked = || vec![223, 3, 0x11, 0xd9, 0x6d];
    let out = events(&ordered(&[
        [base(7), base(8)].concat(),
        [drive(7), drive(8)].concat(),
        blocked(),
    ]));
    assert_eq!(out.len(), 4);
    assert_eq!((out[2].base, out[2].translator), (None, None));
    assert_eq!(out[3].base, Some(out[1].source));
    assert_eq!(out[3].translator, Some(out[1].source));
    // Pictures are released in AU order 0, 2, 1: the intervening AU 1
    // affects decoding layout but has not yet replaced the output base.
    let out = events(&ordered(&[base(7), blocked(), drive(7)]));
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].base, Some(out[0].source));
    // A newly released, supported declaration restores both sources.
    let out = events(&ordered(&[blocked(), drive(7), base(7)]));
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].source.id, 2);
    assert_eq!(
        (out[1].base, out[1].translator),
        (Some(out[0].source), Some(out[0].source))
    );
    let out = events(&ordered(&[blocked(), drive(7)]));
    assert_eq!(out.len(), 1);
    assert_eq!((out[0].base, out[0].translator), (None, None));
}

#[test]
fn face_video_output_uses_real_release_order_and_last_translator_without_duplicate_instances() {
    let a = base(7);
    let initial = [a.clone(), a.clone(), message(7, 1, Driving, false, false)].concat();
    let aus = ordered(&[initial, drive(7), message(7, 0, Fusion, false, false)]);
    let out = events(&aus);
    assert!(out.iter().map(|e| (e.source.id, e.gfv_cnt, e.role)).eq([
        (0, 0, Base),
        (0, 1, Base),
        (2, 0, Fusion),
        (1, 0, Driving)
    ]));
    assert_eq!(out[0].source.rbsp_offset, 2);
    assert_eq!(out[0].translator, Some(out[0].source));
    let repeated = VvcSeiSource {
        rbsp_offset: 2 + a.len() as u32,
        ..out[0].source
    };
    assert!(
        out[1..]
            .iter()
            .all(|e| e.translator == Some(repeated) && e.base == Some(out[0].source))
    );
    assert!(out[..2].iter().all(|e| e.fusion.is_none()));
    assert!(out[2..].iter().all(|e| e.fusion == Some(out[2].source)));
    // Decoding saw picture 1 first. Output sees the new base on 2.
    let aus = ordered(&[base(7), drive(7), base(7)]);
    assert_eq!(
        aus[1]
            .face_video_updates()
            .next()
            .unwrap()
            .base
            .unwrap()
            .aus_ago,
        1
    );
    let out = events(&aus);
    assert_eq!(out[2].base, Some(out[1].source));
    assert_eq!(out[2].translator, Some(out[1].source));
}

fn conflict(aus: &[VvcAccessUnit], bad: usize) -> usize {
    let mut triggered = None;
    let mut order = VvcOutputOrder::default();
    let mut failure = None;
    for (id, au) in aus.iter().enumerate() {
        if order
            .observe_tracked(au, id, |picture, signal| failure = Some((picture, signal)))
            .is_err()
        {
            triggered = Some(id);
            break;
        }
    }
    let event = aus[bad].face_video_updates().last().unwrap();
    assert_eq!(
        failure,
        Some((
            bad,
            VvcOrderSignal::FaceVideo {
                nal: event.nal,
                rbsp_offset: event.rbsp_offset
            }
        ))
    );
    // New clean input must work even after an earlier release failed.
    let mut out = Vec::new();
    for (id, au) in ordered(&[base(7), drive(7)]).iter().enumerate() {
        out.extend(order.observe(au, id).unwrap().face_video);
    }
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].translator, Some(out[0].source));
    triggered.unwrap()
}

#[test]
fn face_video_release_reports_missing_output_base_or_translator_at_the_original_instance() {
    conflict(&ordered(&[vec![], base(7), drive(7)]), 2);
    let no_translator = message(7, 0, Base, false, false);
    // POC 2 came from AU 1, but the EOB on AU 2 triggers the check.
    assert_eq!(
        conflict(
            &ordered(&[vec![], [base(9), no_translator.clone()].concat()]),
            1,
        ),
        2
    );
    // A later-decoded base can still precede this message at output.
    let out = events(&ordered(&[vec![], no_translator, base(7)]));
    assert_eq!(out[1].translator, Some(out[0].source));
    assert_eq!(out[1].base, Some(out[1].source));
}

#[test]
fn face_video_chroma_key_checks_common_ids_of_successive_count_zero_pus() {
    conflict(
        &ordered(&[key(7), drive(7), [base(9), drive(7)].concat()]),
        2,
    );
    conflict(&ordered(&[key(7), drive(7)]), 1);
    // The signalled base cannot be a fusion picture, even though its
    // reserved network cannot supply a translator.
    let blocked = || vec![223, 3, 0x11, 0xd9, 0x6d];
    conflict(&ordered(&[key(7), blocked()]), 1);
    // Ignored messages alone must not consume another ID's check.
    conflict(&ordered(&[key(8), drive(8), blocked()]), 1);
    let out = events(&ordered(&[key(7), drive(7), base(9)]));
    assert!(out.iter().map(|e| e.gfv_id).eq([7, 9, 7]));
    let out = events(&ordered(&[
        [key(7), base(9)].concat(),
        drive(7),
        [drive(9), message(7, 0, Fusion, false, false)].concat(),
    ]));
    assert_eq!(out.last().unwrap().fusion, Some(out[3].source));
    // A bare end does not imply a following PU.
    assert_eq!(events(&ordered(&[key(7)])).len(), 1);
}

#[test]
fn face_video_unknown_cut_and_damaged_history_never_activate_an_unseen_or_ignored_source() {
    let aus = ordered(&[base(7), drive(7), vec![223, 0]]);
    let out = events(&aus);
    assert_eq!(out.len(), 2);
    assert_eq!((out[1].base, out[1].translator), (None, None));
    let out = events(&ordered(&[base(7), drive(7), base(256)]));
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].base, Some(out[0].source));
    let full = assemble(with_updates(
        TIMING,
        &[key(7), drive(7), message(7, 0, Fusion, false, false)],
        false,
    ));
    // Drop POC 1 (TID 5) while retaining POC 2 (TID 4).
    let cut = temporal_cut(full, 4);
    let out = events(&cut);
    assert_eq!(out.len(), 2);
    assert_eq!(
        (out[1].base, out[1].fusion, out[1].translator),
        (None, None, None)
    );
}

#[test]
fn face_video_release_observes_layer_pu_identity_and_does_not_read_hidden_translators() {
    let missing = message(7, 0, Base, false, false);
    let input = include_bytes!("../../../tests/vtm-ilrp.vvc");
    let messages = [
        missing.clone(),
        base(7),
        drive(7),
        drive(7),
        drive(7),
        drive(7),
    ];
    let aus = layered::projected(with_updates(input, &messages, true));
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for picture in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            out.extend(picture.batch.face_video);
        }
    }
    assert!(out.iter().map(|e| e.source.id).eq([1, 3, 5]));
    for (au, e) in aus.iter().zip(&out) {
        let update = au
            .pictures()
            .nth(1)
            .unwrap()
            .face_video_updates()
            .next()
            .unwrap();
        assert_eq!(
            (e.source.nal, e.source.rbsp_offset),
            (update.nal, update.rbsp_offset)
        );
        assert_eq!(au.units()[e.source.nal].0.header().nuh_layer_id.get(), 1);
        assert_eq!(e.base, Some(out[0].source));
        assert_eq!(e.translator, e.base);
    }
    // The hidden layer carries the same ID and can never supply a missing
    // translator for a different layer at the same POC.
    let aus = layered::projected(with_updates(input, &[base(7), missing], true));
    let mut order = VvcLayeredOutputOrder::default();
    let mut failed = None;
    for (i, au) in aus.iter().enumerate() {
        if order
            .observe_au_tracked(au, &[2 * i, 2 * i + 1], |id, sig| failed = Some((id, sig)))
            .is_err()
        {
            break;
        }
    }
    let target = aus[0]
        .pictures()
        .nth(1)
        .unwrap()
        .face_video_updates()
        .next()
        .unwrap();
    assert_eq!(
        failed,
        Some((
            1,
            VvcOrderSignal::FaceVideo {
                nal: target.nal,
                rbsp_offset: target.rbsp_offset
            }
        ))
    );
}

#[test]
fn face_video_discard_hidden_pictures_and_new_clvs_keep_independent_histories() {
    let missing = message(7, 0, Base, false, false);
    let aus = ordered(&[vec![], missing.clone(), vec![]]);
    let mut dpb = Dpb::default();
    let mut batch = VvcOutputBatch::new(&picture(3), 1);
    for (id, au) in aus.iter().enumerate() {
        let pic = picture([0, 2, 1][id]);
        dpb.store(
            &pic,
            id,
            &mut batch,
            Default::default(),
            au.output_signals(),
        )
        .unwrap();
    }
    assert!(batch.face_video.is_empty());
    assert!(matches!(
        dpb.clone().start_sequence(false, &mut batch),
        Err(OutputError::Signal {
            id: 1,
            signal: VvcOrderSignal::FaceVideo { .. },
            ..
        })
    ));
    dpb.start_sequence(true, &mut batch).unwrap();
    assert_eq!(batch.discarded, [1]);
    let aus = ordered(&[base(7), base(7), drive(7)]);
    for (id, au) in aus.iter().enumerate() {
        let mut pic = picture(id as i32);
        pic.limits.reorder = 0;
        pic.output = id != 1;
        dpb.store(
            &pic,
            id,
            &mut batch,
            Default::default(),
            au.output_signals(),
        )
        .unwrap();
    }
    assert!(batch.face_video.iter().map(|e| e.source.id).eq([0, 2]));
    assert_eq!(
        batch.face_video[1].translator,
        Some(batch.face_video[0].source)
    );
    let mut units = with_updates(TIMING, &[base(7), drive(7), drive(7)], false);
    units.push(nal(VvcNaluType::EosNut, &[]));
    units.extend(with_updates(TIMING, &[missing], true));
    conflict(&assemble(units), 3);
}

#[test]
fn face_video_omitted_detail_keeps_the_actual_instance_and_bounded_source() {
    // The user-data UUIDs fill the ordinary detail slots before this GFV.
    let mut data = [&[5, 16][..], &[0; 16]].concat().repeat(4096);
    let offset = data.len() as u32 + 2;
    data.extend(base(7));
    let out = events(&ordered(&[data, drive(7)]));
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].source.rbsp_offset, offset);
    assert_eq!(out[1].translator, Some(out[0].source));
}

#[test]
fn face_video_equal_poc_output_layers_and_eof_have_separate_evidence() {
    let input = include_bytes!("../../../tests/vtm-grouped.vvc");
    let messages = [base(7), base(7), drive(7), base(7), drive(7), drive(7)];
    for eob in [false, true] {
        let aus = layered::projected(with_updates(input, &messages, eob));
        let mut order = VvcLayeredOutputOrder::default();
        let mut out = Vec::new();
        for (i, au) in aus.iter().enumerate() {
            for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
                out.extend(pu.batch.face_video);
            }
        }
        if eob {
            assert!(out.iter().map(|e| e.source.id).eq(0..6));
            for (event, origin) in out.iter().zip([0, 1, 0, 3, 0, 3]) {
                assert_eq!(event.base, Some(out[origin].source));
                assert_eq!(event.translator, event.base);
            }
        } else {
            assert!(out.is_empty());
        }
    }
}
