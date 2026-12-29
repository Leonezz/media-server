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
fn verify(data: &[u8], discard_leading: bool, expected: [Oracle; 2]) -> Vec<Av2TemporalUnit> {
    let units = assemble(data, &[(0, data.len())]);
    let mut history = None;
    let mut order = Av2OutputOrder::default();
    let mut sources: [Av2ReferenceSources<_>; 2] = Default::default();
    let mut decoder = Decoder::new(OutputMode::Display);
    let mut pictures: [Vec<_>; 2] = Default::default();
    let mut next = [0; 2];
    let mut shown = Vec::new();
    for (index, unit) in units.iter().enumerate() {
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
        } else if index == 0 || unit.ends_previous_multistream() {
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
        if unit.ends_previous_multistream() {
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
    units
}

#[test]
fn leading_and_regular_frames_share_a_tu_without_sharing_a_discard_decision() {
    let data = samples::mixed();
    let units = verify(&data, true, [OPEN, KEY]);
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
    verify(&data, true, [OPEN, pending]);
}

#[test]
fn a_renumbered_open_stream_keeps_its_references_and_implicit_output() {
    let data = samples::swapped();
    let units = verify(&data, true, [OPEN, TWO_KEYS]);
    assert!(units.iter().all(|u| !u.ends_previous_multistream()));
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
    let units = verify(&data, true, [TWO_KEYS, OPEN]);
    assert!(!units[1].ends_previous_multistream());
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
        let units = verify(&data, new, [first, TWO_KEYS]);
        assert_eq!(units[1].ends_previous_multistream(), new);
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
    let units = verify(&data, true, [svt, OPEN]);
    assert!(units.iter().all(|u| !u.ends_previous_multistream()));
    let first = &units[1].frames()[0];
    assert_eq!((first.header().xlayer_id(), first.stream_id()), (1, 1));
}
