//! H.274 §§7.3, 8.12.2 and 8.14.2. Resolve colour eligibility against
//! the referenced SPS and the ATC of the target layer in decoding order.
//! Consume the volume itself only when its picture is actually released.
use super::*;
use crate::output::{
    VvcDisplayOutput,
    VvcDisplayState::{Cancelled, Signalled, Unknown},
    VvcLayeredOutputOrder, VvcOutputOrder,
};
use VvcColourVolumeStatus::{Applicable, Ignored};
use codec_h26x::VvcContentColourVolume;

const VTM_COLOUR: &[u8] = include_bytes!("../../../../tests/vtm-atc-ccv.vvc");
const BT2020: &[u8] = &[0x82, 18, 28, 18, 0x40];
const VOLUME: &[u8] = &[149, 5, 0x44, 0, 0, 0, 11];
const ONCE: &[u8] = &[149, 5, 0x04, 0, 0, 0, 22];
const CANCEL: &[u8] = &[149, 1, 0xc0];
type Event = VvcDisplayOutput<usize, VvcContentColourVolume>;

fn vui(sps: &mut VvcNalUnit, at: usize, data: &[u8]) {
    *sps = VvcNalUnit::try_new(sps.header(), sequence::with_vui(sps, at, data)).unwrap();
}

fn release(units: Vec<VvcNalUnit>) -> Vec<Event> {
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut aus = Vec::new();
    for unit in units.into_iter().chain([nal(VvcNaluType::EobNut, &[])]) {
        aus.extend(assembler.push(unit, ()).unwrap());
    }
    aus.extend(assembler.finish().unwrap());
    let mut order = VvcOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for event in order.observe(au, i).unwrap().content_colour_volume {
            let s = event.source;
            assert_eq!(
                aus[s.id].content_colour_volume_update(),
                Some((s.nal, s.rbsp_offset))
            );
            assert_eq!(au.content_colour_volume_status(), Applicable);
            events.push(event);
        }
    }
    events
}

#[test]
fn vtm_volume_persists_until_a_release_or_a_new_clvs() {
    let mut stream = first(VTM_COLOUR, 11);
    // VTM 24.0 SEIwrite.cpp writes the six flags directly before the
    // coordinates. H.274 V4 §8.14.1 reads two reserved bits first, so
    // following its syntax on the original bytes shifts the values.
    let Signalled(original) = release(stream.clone())[0].state else {
        panic!()
    };
    assert_eq!(original.ccv_max_luminance_value, Some(4_000_000));
    assert_eq!(original.ccv_avg_luminance_value, Some(400_002));
    // Write the same intended values using the normative syntax.
    let mut body = vec![149, 37, 0x7c];
    for v in [
        15_000_u32, 30_000, 7_500, 3_000, 32_000, 16_500, 0, 1_000_000, 100_000,
    ] {
        body.extend(v.to_be_bytes());
    }
    stream[3] = prefix(0, body);
    let mut next = stream[..7].to_vec();
    next.remove(3);
    let mut units = stream.clone();
    units.extend(next);
    let events = release(units);
    assert_eq!(events.len(), 3);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(
            (
                event.id,
                event.source.id,
                event.source.nal,
                event.source.rbsp_offset
            ),
            (i, 0, 3, 2)
        );
        let Signalled(value) = event.state else {
            panic!()
        };
        assert_eq!(value.ccv_max_luminance_value, Some(1_000_000));
        assert_eq!(value.ccv_avg_luminance_value, Some(100_000));
        assert_eq!(value.primaries.unwrap()[2].ccv_primaries_x, 32_000);
    }
    for (message, expected) in [
        (CANCEL, Cancelled),
        (
            ONCE,
            Signalled(VvcContentColourVolume {
                ccv_persistence_flag: false,
                ccv_reserved_zero_2bits: 0,
                primaries: None,
                ccv_min_luminance_value: None,
                ccv_max_luminance_value: None,
                ccv_avg_luminance_value: Some(22),
            }),
        ),
    ] {
        let mut units = stream.clone();
        units.insert(7, prefix(0, message.to_vec()));
        let events = release(units);
        assert_eq!(events.len(), 2);
        assert_eq!(
            (events[1].id, events[1].source.id, events[1].state),
            (1, 1, expected)
        );
    }
}

#[test]
fn a_later_atc_cannot_rescue_an_ineligible_vui_or_hide_the_original_source() {
    for (primaries, transfer, matrix, preferred, expected) in [
        (9, 14, 9, 16, Applicable),
        (9, 14, 9, 4, Applicable),
        (2, 14, 9, 16, Ignored),
        (100, 14, 9, 16, Ignored),
        (9, 2, 9, 16, Ignored),
        (9, 4, 9, 16, Ignored),
        (9, 5, 9, 16, Ignored),
        (9, 100, 9, 16, Ignored),
        (9, 14, 2, 16, Ignored),
        (9, 14, 100, 16, VvcColourVolumeStatus::Unknown),
        (9, 14, 9, 2, Ignored),
        (9, 14, 9, 249, Ignored),
    ] {
        let mut units = first(VTM_COLOUR, 7);
        vui(
            &mut units[0],
            897,
            &[0x82, 2 * primaries, 2 * transfer, 2 * matrix, 0x40],
        );
        units.swap(2, 3);
        units[3] = prefix(0, vec![147, 1, preferred]);
        let raw = physical(units.clone()).unwrap();
        let base = VvcLayerId::BASE;
        assert_eq!(raw.content_colour_volume_update(base), Some((2, 2)));
        assert_eq!(raw.content_colour_volume_status(base), Some(expected));
        assert_eq!(
            raw.content_colour_volume_status(VvcLayerId::try_from(1).unwrap()),
            None
        );
        let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
        assert_eq!(au.content_colour_volume_status(), expected);
        assert_eq!(au.content_colour_volume_update(), Some((2, 2)));
        assert_eq!(release(units).len(), usize::from(expected == Applicable));
    }
    for (data, status) in [
        (None, VvcColourVolumeStatus::Unknown),
        (Some(&[0][..]), Ignored),
        (Some(BT2020), Applicable),
    ] {
        let mut units = vtm()[..7].to_vec();
        if let Some(data) = data {
            vui(&mut units[1], 897, data);
        }
        units.insert(5, prefix(0, CANCEL.to_vec()));
        let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
        assert_eq!(au.content_colour_volume_status(), status);
        assert_eq!(au.content_colour_volume_update(), Some((5, 2)));
        assert_eq!(release(units).len(), usize::from(status == Applicable));
    }
}

#[test]
fn ccv_follows_presentation_not_the_arrival_order_of_vvenc_b_pictures() {
    let mut units = first(include_bytes!("../../../../tests/vvenc-b.vvc"), 14);
    vui(&mut units[0], 1884, BT2020);
    let mut late = [42, 1, 0x59].repeat(4096);
    late.extend(sei_declarations::nested(VOLUME));
    for (i, msg) in [(6, CANCEL), (3, late.as_slice()), (1, ONCE), (0, VOLUME)] {
        let mut h = VvcNaluHeader::new(VvcNaluType::PrefixSeiNut);
        h.nuh_temporal_id_plus1 = units[i + 2].header().nuh_temporal_id_plus1;
        units.insert(
            i + 2,
            VvcNalUnit::try_new(h, prefix(0, msg.to_vec()).payload().clone()).unwrap(),
        );
    }
    let events = release(units);
    assert!(events.iter().map(|e| (e.id, e.source.id)).eq([
        (3, 3),
        (2, 3),
        (4, 3),
        (1, 1),
        (6, 6),
        (0, 0),
        (10, 0),
        (9, 0),
        (11, 0),
        (8, 0)
    ]));
    assert_eq!(events[0].source.rbsp_offset, 4096 * 3 + 5);
    assert_eq!(events[4].state, Cancelled);
}

#[test]
fn partial_unknown_and_a_whole_replacement_keep_distinct_offsets() {
    for whole in [false, true] {
        let mut units = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 10);
        vui(&mut units[0], 899, BT2020);
        let mut body = vec![133, 9, 0x5a, 0xe0];
        body.extend(VOLUME);
        if whole {
            body.extend(VOLUME);
        }
        units.insert(2, prefix(0, body));
        let events = release(units);
        assert_eq!(events.len(), 2);
        for event in events {
            assert_eq!(event.source.rbsp_offset, if whole { 13 } else { 6 });
            assert_eq!(event.state == Unknown, !whole);
        }
    }
}

#[test]
fn grouped_ccv_uses_each_sps_and_only_the_actual_output_layers() {
    for (data, base_offset, upper_offset, hidden) in [
        (GROUPED, 896, 896, false),
        (
            &include_bytes!("../../../../tests/vtm-ilrp.vvc")[..],
            1235,
            282,
            true,
        ),
    ] {
        let mut units = first(data, 13);
        vui(
            &mut units[3],
            base_offset,
            if hidden { BT2020 } else { &[0] },
        );
        vui(&mut units[8], upper_offset, BT2020);
        units.insert(6, prefix(0, sei_declarations::nested(VOLUME)));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
        let mut splitter = VvcAccessUnitSplitter::default();
        let raw = units
            .into_iter()
            .enumerate()
            .find_map(|(i, n)| splitter.push(n, i).unwrap())
            .unwrap();
        let upper = VvcLayerId::try_from(1).unwrap();
        let VvcOlsSelection::Layered(plan) = survey.select_ols(&raw, None, None).unwrap() else {
            panic!()
        };
        assert_eq!(raw.content_colour_volume_status(upper), Some(Applicable));
        assert_eq!(
            raw.content_colour_volume_status(VvcLayerId::BASE),
            Some(if hidden { Applicable } else { Ignored })
        );
        assert_eq!(raw.content_colour_volume_update(upper), Some((6, 5)));
        let mut reader = plan.assembler().unwrap();
        let mut emitted = plan
            .extract_au(raw)
            .unwrap()
            .into_iter()
            .filter_map(|(unit, source)| reader.push(unit, source).unwrap());
        let au = emitted.next().unwrap();
        assert!(emitted.next().is_none());
        assert!(reader.finish().unwrap().is_none());
        for pu in au.pictures() {
            assert_eq!(pu.content_colour_volume_update(), Some((6, 5)));
            assert_eq!(
                au.content_colour_volume_update(pu.layer_id()),
                pu.content_colour_volume_update()
            );
            assert_eq!(
                au.content_colour_volume_status(pu.layer_id()),
                Some(pu.content_colour_volume_status())
            );
        }
        let batches = VvcLayeredOutputOrder::default()
            .observe_au(&au, &[0, 1])
            .unwrap();
        let events: Vec<_> = batches
            .into_iter()
            .flat_map(|b| b.batch.content_colour_volume)
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].id, events[0].source.id, events[0].source.nal),
            (1, 1, 6)
        );
    }
}

#[test]
fn cold_p_picture_has_no_proof_that_the_initial_irap_lacked_atc() {
    let stream = first(VTM_COLOUR, 9);
    let mut reader =
        VvcAccessUnitAssembler::try_with_parameter_sets([&stream[0], &stream[1], &stream[4]])
            .unwrap();
    for n in [
        prefix(0, vec![147, 1, 2]),
        stream[3].clone(),
        stream[7].clone(),
        stream[8].clone(),
    ] {
        assert!(reader.push(n, ()).unwrap().is_none());
    }
    let au = reader.finish_access_unit().unwrap().unwrap();
    assert_eq!(au.alternative_transfer_update(), Some((0, 2)));
    assert_eq!(au.content_colour_volume_status(), Ignored);
    assert_eq!(au.content_colour_volume_update(), Some((1, 2)));
}

#[test]
fn c6_checks_the_projected_first_irap_without_borrowing_dropped_colour_metadata() {
    let alternative = [147, 1, 2];
    for keep in [false, true] {
        let mut units = first(SEPARATE, 20);
        vui(&mut units[9], 898, BT2020);
        units.insert(18, prefix(3, alternative.to_vec()));
        // Always keep the CCV in layer 3, optionally repeating the ATC
        // there. The original nested ATC is lost with the layer-0 NAL.
        let mut message = VOLUME.to_vec();
        if keep {
            message.extend(alternative);
        }
        units.insert(13, prefix(3, message));
        units.insert(7, prefix(0, sei_declarations::nested(&alternative)));
        let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
        let mut split = VvcAccessUnitSplitter::default();
        let mut groups = Vec::new();
        for (i, nal) in units.into_iter().enumerate() {
            groups.extend(split.push(nal, i).unwrap());
        }
        groups.extend(split.finish().unwrap());
        assert_eq!(groups.len(), 2);
        let upper = VvcLayerId::try_from(3).unwrap();
        let plan = survey
            .select(
                &groups[0],
                Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
                None,
            )
            .unwrap();
        let mut reader = plan.assembler().unwrap();
        for (i, group) in groups.into_iter().enumerate() {
            assert_eq!(group.content_colour_volume_status(upper), Some(Ignored));
            for (n, tag) in plan.extract_au(group.into_units()).unwrap() {
                assert!(reader.push(n, tag).unwrap().is_none());
            }
            let au = reader.finish_access_unit();
            if i == 1 && !keep {
                assert!(matches!(
                    au,
                    Err(crate::VvcCodecError::InvalidPicture {
                        reason: "alternative transfer characteristics missing on initial IRAP",
                    })
                ));
                continue;
            }
            let au = au.unwrap().unwrap();
            assert_eq!(
                au.content_colour_volume_status(),
                if keep { Ignored } else { Applicable }
            );
            if i == 0 {
                let (nal, offset) = au.content_colour_volume_update().unwrap();
                assert_eq!((*au.units()[nal].1.original(), offset), (14, 2));
                assert_eq!(au.alternative_transfer_update(), keep.then_some((nal, 9)));
            }
        }
    }
}

#[test]
fn atc_partial_scope_never_implies_a_persistent_whole_volume() {
    for (msg, carries) in [(VOLUME, true), (CANCEL, false), (ONCE, false)] {
        let mut units = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 10);
        vui(&mut units[0], 899, BT2020);
        units.insert(6, prefix(0, vec![147, 1, 16]));
        let mut partial = vec![133, 5, 0x5a, 0xe0, 147, 1, 16];
        partial.extend(msg);
        units.insert(2, prefix(0, partial));
        let idr = physical(units[..7].to_vec()).unwrap();
        assert_eq!(
            idr.content_colour_volume_status(VvcLayerId::BASE),
            Some(VvcColourVolumeStatus::Unknown)
        );
        assert_eq!(
            idr.content_colour_volume_update(VvcLayerId::BASE),
            Some((2, 9))
        );
        let events = release(units);
        assert_eq!(events.len(), usize::from(carries));
        if let Some(event) = events.first() {
            assert_eq!(event.state, Unknown);
            assert_eq!(
                (
                    event.id,
                    event.source.id,
                    event.source.nal,
                    event.source.rbsp_offset
                ),
                (1, 0, 2, 9)
            );
        }
    }
}
