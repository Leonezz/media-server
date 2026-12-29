//! §§7.4.4, 7.4.6. Repack the monochrome AVM 1.0.0 fixture without
//! changing its tiles. Hashes cover visible output per logical stream
//! (avmdec --num-streams=2 --rawvideo), including the end-of-stream drain.

use super::*;
use codec_av2::{
    assembly::{Av2DecodeStep as Step, Av2Output, Av2OutputOrder},
    frame::{Av2FrameSources, Av2ReferenceSources},
    obu::Av2ObuType as Kind,
};
#[path = "../support/open_multistream.rs"]
mod samples;
use samples::{MSDO, RAMP, SWAPPED, TD, closed, upper};

const NEW_LEVEL: &[u8] = &[8, 0x50, 0x1f, 0x2c, 0x40, 0, 2, 0x42, 0x70];

type Oracle = (&'static [usize], &'static str);
const OPEN: Oracle = (
    &[1, 3, 4, 2],
    "fd01774b798dbc4cdd19b4d11521e3a70a292621caa965021701440c5f4214aa",
);
const KEY: Oracle = (
    &[1],
    "1b4de683bcfd7ec9836d1ed48a1da4231c7a119dc213f652d49e624d10aaf6b7",
);
const TWO_KEYS: Oracle = (
    &[1, 3],
    "dee16c2cd8a3b9e924ddb2367e0e716b034f4505686ed1333b1d8b9ff848101d",
);

// Producer numbers count retained instructions within each stream.
// A missing or incorrectly discarded instruction changes this schedule,
// even when two key pictures happen to have identical pixel values.
fn verify(
    data: &[u8],
    discard_leading: bool,
    new_sequence_at: Option<usize>,
    expected: [Oracle; 2],
) -> Vec<Av2TemporalUnit> {
    let units = assemble(data, &[(0, data.len())]);
    verify_units(&units, discard_leading, new_sequence_at, expected);
    units
}

fn verify_units(
    units: &[Av2TemporalUnit],
    discard_leading: bool,
    new_sequence_at: Option<usize>,
    expected: [Oracle; 2],
) {
    verify_output(units, discard_leading, new_sequence_at, &[], expected);
}

fn verify_output(
    units: &[Av2TemporalUnit],
    discard_leading: bool,
    new_sequence_at: Option<usize>,
    extra_restarts: &[usize],
    expected: [Oracle; 2],
) {
    let mut history = None;
    let mut order = Av2OutputOrder::default();
    let mut sources: [Av2ReferenceSources<_>; 2] = Default::default();
    let mut decoder = Decoder::new(OutputMode::Display);
    let mut pictures: [Vec<_>; 2] = Default::default();
    let mut next = [0; 2];
    let mut shown = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let boundary = new_sequence_at == Some(index);
        assert_eq!(unit.ends_previous_multistream(), boundary, "TU {index}");
        let frames = unit.frames();
        let mut ids = Vec::new();
        for frame in frames {
            let leading = matches!(
                frame.header().obu_type,
                Kind::LeadingTileGroup | Kind::LeadingTip | Kind::LeadingSef
            );
            assert_eq!(
                frame.is_discarded(),
                discard_leading && leading,
                "TU {index}"
            );
            let stream = usize::from(frame.stream_id());
            ids.push((stream, next[stream]));
            next[stream] += usize::from(!frame.is_discarded());
        }
        let skip = frames.iter().all(|f| f.is_discarded());
        let step = if skip {
            Step::DiscardLeading
        } else if index == 0 || boundary || extra_restarts.contains(&index) {
            Step::Restart
        } else {
            Step::Continue
        };
        assert_eq!(unit.decode_step(), step, "TU {index}");
        if frames
            .iter()
            .any(|f| f.header().obu_type == Kind::OpenLoopKey)
        {
            assert!(!unit.is_closed_random_access());
        }
        check_unit(unit).unwrap();
        history = Some(ReconstructionHistory::advance(history.as_ref(), unit).unwrap());
        if boundary {
            sources = Default::default();
        }
        let batches = order.observe_unit(unit, |i| ids[i]);
        assert_eq!(
            batches.as_ref().map(Vec::len),
            (!skip).then_some(frames.len())
        );
        for (i, f) in frames.iter().enumerate() {
            let pic = decoder.decode_frame(unit, i).unwrap();
            let batch = batches.as_ref().map(|b| &b[i]);
            if f.is_discarded() {
                assert!(pic.is_none());
                let stream = usize::from(f.stream_id());
                let first = i == 0 || frames[i - 1].stream_id() != f.stream_id();
                assert!(sources[stream].observe(f, first, ids[i]).is_none());
                assert!(batch.is_none_or(|r| r.before.is_empty() && r.after.is_empty()));
                continue;
            }
            let batch = batch.unwrap();
            shown.extend_from_slice(&batch.before);
            let (stream, local) = ids[i];
            assert_eq!(pictures[stream].len(), local);
            let first = i == 0 || frames[i - 1].stream_id() != f.stream_id();
            match sources[stream].observe(f, first, ids[i]).unwrap() {
                Av2FrameSources::ShowExisting(source) => {
                    assert!(pic.is_none());
                    shown.push(source);
                }
                Av2FrameSources::References(slots) => {
                    assert!(slots.iter().all(Option::is_some));
                    assert!(pic.is_some());
                    if f.output() == Av2Output::Immediate {
                        shown.push(ids[i]);
                    }
                }
            }
            pictures[stream].push(pic);
            shown.extend_from_slice(&batch.after);
        }
    }
    shown.extend(order.finish());
    for (stream, (schedule, digest)) in expected.into_iter().enumerate() {
        let ids: Vec<_> = shown
            .iter()
            .filter_map(|&(s, i)| (s == stream).then_some(i))
            .collect();
        assert_eq!(ids, schedule, "stream {stream}");
        let mut hash = Sha256::new();
        for id in ids {
            hash.update(grain::visible_bytes(pictures[stream][id].as_ref().unwrap()));
        }
        assert_eq!(format!("{:x}", hash.finalize()), digest, "stream {stream}");
    }
}

#[test]
fn leading_and_regular_frames_share_a_tu_without_sharing_a_discard_decision() {
    let data = samples::mixed();
    let units = verify(&data, true, None, [OPEN, KEY]);
    let mixed = units[1].frames();
    assert_eq!(
        mixed.iter().map(|f| f.is_discarded()).collect::<Vec<_>>(),
        [true, true, true, false, false]
    );
    assert!(
        units[2..8]
            .iter()
            .all(|u| u.decode_step() == Step::DiscardLeading)
    );
}

#[test]
fn simultaneous_open_entries_drain_the_absent_stream_once() {
    let data = [
        TD,
        MSDO,
        &RAMP[78..206],
        &upper(&RAMP[78..206]),
        &RAMP[206..],
    ]
    .concat();
    let pending = (
        &[1][..],
        "351db9d0cef2717451bba0d17f075b803d2659a36bafbf8c427a8e172b4c6de6",
    );
    verify(&data, true, None, [OPEN, pending]);
}

#[test]
fn a_renumbered_open_stream_keeps_its_references_and_implicit_output() {
    let data = samples::swapped();
    let units = verify(&data, true, None, [OPEN, TWO_KEYS]);
    let frame = &units[9].frames()[0];
    assert_eq!((frame.header().xlayer_id(), frame.stream_id()), (1, 0));
    assert_eq!(frame.config().sequence_offset(), TD.len() + MSDO.len());
}

#[test]
fn a_new_stream_can_start_open_on_a_previously_used_x_id() {
    // AVM --random-access-point-index=1 selects the new stream's OLK.
    // With its leading units excised, sequential AVM also decodes the
    // original stream's two keys, on opposite sides of the reassignment.
    let data = [
        TD,
        MSDO,
        &closed(1),
        TD,
        SWAPPED,
        &RAMP[78..],
        TD,
        SWAPPED,
        &upper(&closed(1)),
    ]
    .concat();
    let units = verify(&data, true, None, [TWO_KEYS, OPEN]);
    let first = &units[1].frames()[0];
    assert_eq!((first.header().xlayer_id(), first.stream_id()), (0, 1));
}

#[test]
fn a_new_multistream_sequence_invalidates_old_history_for_the_peer_open_key() {
    // §7.3.2. A level change at the peer's CLK starts a new CMVS.
    // Concatenate each sequence's independent AVM output. An unchanged
    // declaration instead lets stream 0 decode all seven leading pictures.
    let warm = (
        &[1, 6, 5, 8, 4, 11, 10, 13, 3, 15, 16, 14][..],
        "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb",
    );
    let cold = (
        &[1, 3, 5, 6, 4][..],
        "6985c95ae1c94ec85d0773dee1f5e50f8569b3822461bf5e0e33b92dab8e528c",
    );
    for (declaration, new, first) in [(MSDO, false, warm), (NEW_LEVEL, true, cold)] {
        let data = [
            TD,
            MSDO,
            &closed(0),
            &upper(&closed(0)),
            TD,
            declaration,
            &RAMP[78..206],
            &upper(&closed(8)),
            &RAMP[206..],
        ]
        .concat();
        verify(&data, new, new.then_some(1), [first, TWO_KEYS]);
    }
}

#[test]
fn a_late_open_peer_preserves_the_absent_streams_inter_references() {
    // This time X=0 (SVT, 4:2:0) continues with actual inter frames.
    // The per-stream AVM oracle for X=0 is also used in the CLK join test.
    // For X=1, enter at RAP 1 and drain before the X=0 inter frames.
    let data = samples::join_inter();
    let svt = (
        &[0, 2, 1][..],
        "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0",
    );
    let units = verify(&data, true, None, [svt, OPEN]);
    let first = &units[1].frames()[0];
    assert_eq!((first.header().xlayer_id(), first.stream_id()), (1, 1));
}

// AVM 1.0.0 --num-streams=2 --rawvideo, repeating the matching SH in
// each RAP. Both streams use slot 0, but one holds 44 and the other 71.
#[test]
fn a_swapped_external_sequence_keeps_the_original_streams_reference_pixels() {
    let ras = include_bytes!("../data/avm-ras-retained.obu");
    let olk = include_bytes!("../data/avm-olk-warm.obu");
    let obus = |raw: &[u8]| Av2ObuStream::decode_exact(raw).unwrap().obus;
    let bank = obus(&[&ras[2..26], &upper(&olk[2..26])].concat());
    for inline in [false, true] {
        let mut parser = Av2TemporalAssembler::default();
        parser.install_external_parameters(10000, &bank).unwrap();
        let at = if inline { 2 } else { 26 };
        let units: Vec<_> = [
            [MSDO, &ras[at..115], &upper(&olk[at..46])].concat(),
            [SWAPPED, &olk[72..94]].concat(),
            olk[96..111].to_vec(),
            olk[113..].to_vec(),
            [SWAPPED, &upper(&ras[141..165])].concat(),
            upper(&ras[167..]),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| {
            parser
                .assemble_external_unit(100 + 1000 * i, obus(&bytes))
                .unwrap()
        })
        .collect();
        for (x, offset, next) in [(0, 10000, 4), (1, 10024, 1)] {
            let before = &units[0].frames()[x];
            let after = &units[next].frames()[0];
            assert_eq!(before.stream_id(), after.stream_id());
            assert_ne!(before.header().xlayer_id(), after.header().xlayer_id());
            assert_eq!(before.config().sequence_is_external(), !inline);
            assert_eq!(
                before.config().sequence_offset(),
                if inline { [109, 222][x] } else { offset }
            );
            assert_eq!(after.config().sequence(), &bank[1 - x]);
            assert_eq!(after.config().sequence_offset(), [10024, 10000][x]);
            assert!(after.config().sequence_is_external());
            assert!(!after.config().same_decoder_config(before.config()));
        }
        for i in [2, 3, 5] {
            assert_eq!(
                units[i].frames()[0].info().reference_slots(),
                Some(&[0][..])
            );
        }
        verify_units(
            &units,
            false,
            None,
            [
                (
                    &[0, 1, 2],
                    "7b746577da4716c29cd99faeb8dd9a16b8aa0a92c3c7773eaa8a259e3f70b173",
                ),
                (
                    &[0, 2, 1, 3],
                    "24479ffe91063a0701733a2f5feef484001c77d6b4df81604f06f7456bff1d55",
                ),
            ],
        );
    }
}

#[test]
fn a_swapped_external_sequence_is_replaced_only_by_a_new_closed_sequence() {
    use codec_av2::{assembly::Av2AssemblyError as Problem, errors::Av2CodecError};
    let olk = include_bytes!("../data/avm-olk-warm.obu");
    let obus = |raw: &[u8]| Av2ObuStream::decode_exact(raw).unwrap().obus;
    let sh = &olk[2..26];
    let mut changed = sh.to_vec();
    changed[19] ^= 0x40; // enable_global_motion, unused by the key
    let bank = obus(&[sh, &upper(sh)].concat());
    let mut parser = Av2TemporalAssembler::default();
    parser.install_external_parameters(10000, &bank).unwrap();
    let first = parser
        .assemble_external_unit(100, obus(&[MSDO, &upper(&olk[26..46])].concat()))
        .unwrap();
    let sample = |frame: &[u8]| obus(&[SWAPPED, &changed, frame].concat());
    assert!(matches!(
        parser
            .clone()
            .assemble_external_unit(500, sample(&olk[72..94])),
        Err(Av2CodecError::Assembly {
            offset: 509,
            problem: Problem::SequenceChange
        })
    ));
    let new = parser
        .assemble_external_unit(500, sample(&olk[26..46]))
        .unwrap();
    let selected = new.config().unwrap();
    assert!(!selected.sequence_is_external());
    assert_eq!(selected.sequence_offset(), 509);
    assert_eq!(
        selected.external_parameters().collect::<Vec<_>>(),
        [(10024, &bank[1])]
    );
    assert_eq!(
        pixel_hash(&decode(&[first, new])),
        "3fb96f0d439646b98c0bc5af29a995d1b3f660384ddd5d5e411c6d0e48711891"
    );
    assert!(matches!(
        parser.assemble_external_unit(1000, obus(&[SWAPPED, &olk[72..94]].concat())),
        Err(Av2CodecError::Assembly {
            offset: 1009,
            problem: Problem::MissingSequence(0)
        })
    ));
}

#[test]
fn a_swapped_external_sequence_must_match_the_active_stream() {
    use codec_av2::{assembly::Av2AssemblyError as Problem, errors::Av2CodecError};

    // The new X0 used an otherwise compatible SH with the same ID but
    // different motion tools. Neither that SH nor the old X1 can supply
    // the OLK. An in-band repetition on X0 can. This is the extracted
    // stream's §7.3.1 case. AVM 1.0.0 indexes active_seq by physical X
    // in the combined input, so use the stream's own sequence here.
    let olk = include_bytes!("../data/avm-olk-warm.obu");
    let obus = |raw: &[u8]| Av2ObuStream::decode_exact(raw).unwrap().obus;
    let mut peer = olk[2..26].to_vec();
    peer[19] ^= 0x40;
    let bank = obus(&[&peer[..], &upper(&olk[2..26])].concat());
    let mut parser = Av2TemporalAssembler::default();
    parser.install_external_parameters(10000, &bank).unwrap();
    let key = &olk[26..46];
    let first = parser
        .assemble_external_unit(100, obus(&[MSDO, key, &upper(key)].concat()))
        .unwrap();
    assert!(matches!(
        parser
            .clone()
            .assemble_external_unit(500, obus(&[SWAPPED, &olk[72..94]].concat())),
        Err(Av2CodecError::Assembly {
            offset: 509,
            problem: Problem::MissingSequence(0)
        })
    ));
    let unit = parser
        .assemble_external_unit(500, obus(&[SWAPPED, &olk[48..94]].concat()))
        .unwrap();
    let selected = unit.config().unwrap();
    assert!(!selected.sequence_is_external());
    assert_eq!(selected.sequence_offset(), 509);
    assert_eq!(
        selected.sequence(),
        &Av2Obu::decode_exact(&olk[2..26]).unwrap()
    );
    let leading = parser
        .assemble_external_unit(600, obus(&olk[96..111]))
        .unwrap();
    let delta = parser
        .assemble_external_unit(700, obus(&olk[113..]))
        .unwrap();
    verify_units(
        &[first, unit, leading, delta],
        false,
        None,
        [
            (
                &[0],
                "e280e55129e9bebd5e90cb1a418c4d9e0540a5430df445c50847b7593c3ab8a7",
            ),
            (
                &[0, 2, 1, 3],
                "24479ffe91063a0701733a2f5feef484001c77d6b4df81604f06f7456bff1d55",
            ),
        ],
    );
}

// Set the aggregate MSDO profile to Configurable (Table A.1) at both
// access points. AVM checks the interoperability point after filtering
// and sees just one X when only one stream is selected.
fn global_stream(data: &[u8], next_msdo: usize, mask: u8) -> Vec<u8> {
    let mut input = data.to_vec();
    for offset in [2, next_msdo] {
        assert_eq!(input[offset..offset + 3], [8, 0x50, 4]);
        input[offset + 2] = 31;
    }
    input.splice(
        11..11,
        [
            12,
            0xc8,
            31,
            9,
            0,
            0,
            5,
            0,
            0,
            0,
            mask >> 1,
            mask << 7,
            0x40,
        ],
    );
    input
}

fn global_units(
    data: &[u8],
    mask: u8,
) -> Result<Vec<Av2TemporalUnit>, codec_av2::errors::Av2CodecError> {
    use codec_av2::{
        assembly::{Av2GlobalOperatingPoint, Av2OperatingPointAssembler},
        frame::{Av2FrameContext, Av2FrameInfo},
    };
    use wire_codec::WireInspectWith;
    let mut full = Av2TemporalAssembler::default();
    let choice = Av2GlobalOperatingPoint::try_new(1, 0).unwrap();
    let mut selector = Av2OperatingPointAssembler::new(choice);
    let mut selected = Vec::new();
    let mut project = |full: &Av2TemporalAssembler,
                       unit: Av2TemporalUnit|
     -> Result<(), codec_av2::errors::Av2CodecError> {
        let p = selector.select(full, &unit)?;
        assert_eq!(p.source.set.offset, 11);
        assert_eq!(p.layer_map.xlayer_map, u32::from(mask));
        let retained: Vec<_> = unit
            .frames()
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                let h = f.header();
                (mask & (1 << h.xlayer_id()) != 0
                    && p.layer_map.layer(h.xlayer_id()).is_none_or(|m| {
                        m.info
                            .tlayer_map(h.mlayer_id())
                            .is_some_and(|t| t & (1 << h.tlayer_id()) != 0)
                    }))
                .then_some(i)
            })
            .collect();
        assert_eq!(p.frame_indices, retained);
        assert_eq!(p.original_snapshots.len(), unit.frames().len());
        for (i, (frame, snap)) in unit.frames().iter().zip(&p.original_snapshots).enumerate() {
            let state = snap.restore();
            let report = Av2FrameInfo::inspect_bytes_with(
                unit.obus()[frame.obu_range().start].obu.payload().clone(),
                Av2FrameContext {
                    header: frame.header(),
                    sequence: frame.config().sequence(),
                    multi_frame: frame.config().multi_frame(),
                    references: Some(&state),
                    first_picture_in_tu: i == 0
                        || unit.frames()[i - 1].stream_id() != frame.stream_id(),
                },
            );
            assert_eq!(report.parsed.as_ref().unwrap(), frame.info());
            assert!(report.tree.diagnostics.is_empty());
        }
        assert_eq!(p.obu_indices[0], 0);
        if let Some(view) = p.unit {
            assert_eq!(view.obus().len(), p.obu_indices.len());
            for (retained, i) in view.obus().iter().zip(p.obu_indices) {
                assert_eq!(retained.offset, unit.obus()[i].offset);
                assert_eq!(retained.obu, unit.obus()[i].obu);
            }
            for (frame, i) in view.frames().iter().zip(p.frame_indices) {
                assert_ne!(mask & (1 << frame.header().xlayer_id()), 0);
                assert_eq!(frame.stream_id(), unit.frames()[i].stream_id());
            }
            selected.push(view);
        } else {
            assert!(p.frame_indices.is_empty());
            assert!(
                p.obu_indices
                    .iter()
                    .all(|&i| unit.obus()[i].obu.header().xlayer_id() == 31)
            );
        }
        Ok(())
    };
    let mut offset = 0;
    for obu in Av2ObuStream::decode_exact(data).unwrap().obus {
        let len = obu.encoded_len();
        if let Some(unit) = full.push(offset, obu).unwrap() {
            project(&full, unit)?;
        }
        offset += len;
    }
    let unit = full.finish().unwrap().unwrap();
    project(&full, unit)?;
    full.finish_bitstream().unwrap();
    selector.finish_bitstream()?;
    Ok(selected)
}

#[test]
fn global_point_filters_independent_schedules_without_losing_an_absent_stream() {
    // AVM 1.0.0 --num-streams=2 --select-ops=1,0 --all-layers --rawvideo.
    const EMPTY: Oracle = (
        &[],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    );
    const FIRST: Oracle = (
        &[0, 1, 2, 4, 3],
        "038487df30918cc2723a53ecdcad1b4462b8fb5c3238e90c752661b5965020e7",
    );
    const SECOND: Oracle = (
        &[0, 1, 2],
        "955ba8195c7a1b358f7f2cdad48346d20fb6bdc72882487b64943ffeb3356a20",
    );
    for (mask, expected, count) in [
        (1, [FIRST, EMPTY], 5),
        (2, [EMPTY, SECOND], 3),
        (3, [FIRST, SECOND], 6),
    ] {
        let units = global_units(&global_stream(INPUT, 546, mask), mask).unwrap();
        assert_eq!(units.len(), count);
        verify_output(
            &units,
            false,
            None,
            if mask == 1 { &[2] } else { &[] },
            expected,
        );
    }
}

#[test]
fn global_point_tracks_physical_x_and_logical_sources_after_a_swap() {
    let input = include_bytes!("../data/avm-x-swap.obu");
    for (mask, expected) in [
        (
            3,
            [
                (
                    &[0, 1, 2, 3][..],
                    "6b6dbe1beacae05e6952bff3ec0a56f1c5446e2ea6427170529fc8416c1054ad",
                ),
                (
                    &[0, 1, 2][..],
                    "1dc777eeb6bb3b7d1176b694e99494c0f6a42c5cbf912b0674e514a2caeb0fb7",
                ),
            ],
        ),
        (
            2,
            [
                (
                    &[0, 1][..],
                    "be2ea2cfad73fceaf9cc16841d9cc5ccf27d39c90f72f6af5fd07200ab3763df",
                ),
                (
                    &[0, 1][..],
                    "2ea71f6d6081c875150cd59c000c2647509c1dafdb94f75177e62565f378b20c",
                ),
            ],
        ),
    ] {
        let units = global_units(&global_stream(input, 121, mask), mask).unwrap();
        verify_units(&units, false, None, expected);
    }
    // In mask 1, post-swap X0 is stream 1. AVM rejects its first P,
    // even though the selected pre-swap X0 filled the same slot.
    let err = global_units(&global_stream(input, 121, 1), 1).unwrap_err();
    assert_eq!(err.assembly_offset(), Some(189), "{err:?}");
}

#[test]
fn global_point_applies_distinct_embedded_maps_to_independent_tip_references() {
    // Two copies of avm-mlayer-tip.obu, omitting its local OPS. Extend
    // the second copy's OBU headers with X1. MSDO allocates two streams
    // and global 1:0 selects X0/M0, X1/M0+M1, all at T0. AVM 1.0.0
    // --num-streams=2 --select-ops=1,0 --all-layers --rawvideo.
    let input = include_bytes!("../data/avm-global-ops.obu");
    let units = global_units(input, 3).unwrap();
    assert_eq!(units.len(), 3);
    verify_units(
        &units,
        false,
        None,
        [
            (
                &[0, 1, 2],
                "b0840e080d857f89a74c6edbc51b5d8052d38283db9a71bf68640ebe29e6d212",
            ),
            (
                &[0, 1, 2, 3, 4, 5],
                "ed235f40160ee4c64618bbe92c5d9e23251b167895471bf71b011fe5abe8b6a5",
            ),
        ],
    );
}

#[test]
fn global_point_filters_leading_temporal_layers_independently() {
    // The same OLK and leading frames in both Xs. Keep only T0 in
    // stream 0 and T0..T3 in stream 1. MSDO repeats on each access TU.
    let data = include_bytes!("../data/avm-leading-t3.obu");
    let ops = &[
        15, 0xc8, 31, 9, 0, 1, 8, 0, 0, 0, 1, 0x80, 0x88, 0x0f, 0x80, 0x40,
    ];
    let mut stream = Vec::new();
    for w in [0, 77, 208, 255, 260, 269, 274, 307, 312, 327, 350, 366, 383].windows(2) {
        let part = &data[w[0] + 2..w[1]];
        stream.extend_from_slice(TD);
        if w[0] <= 77 {
            stream.extend_from_slice(MSDO);
        }
        if w[0] == 0 {
            stream.extend_from_slice(ops);
        }
        stream.extend_from_slice(part);
        stream.extend(upper(part));
    }
    let units = global_units(&stream, 3).unwrap();
    verify_units(
        &units,
        false,
        None,
        [
            (
                &[1, 3],
                "b11d50f8c95ddee4466cf06f012480fb1f2702b9673c584a79f5fc9a4552a0a5",
            ),
            (
                &[1, 6, 5, 8, 4, 11, 10, 13, 3, 15, 16, 14],
                "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb",
            ),
        ],
    );
}
