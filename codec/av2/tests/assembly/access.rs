//! Reference availability across temporal units and random-access points.

use super::output::{in_embedded_layer, svt_embedded_key, svt_embedded_sequence};
use super::*;

use codec_av2::frame::{
    Av2FrameSources::{References, ShowExisting},
    Av2ReferenceSources,
};

#[test]
fn reference_sources_keep_real_slot_order_and_report_gaps() {
    let units = assemble_fixture();
    let mut sources = Av2ReferenceSources::default();
    let first = &units[0].frames()[0];
    let second = &units[1].frames()[0];
    let third = &units[2].frames()[0];
    assert_eq!(sources.observe(first, true, 30), Some(References(vec![])));
    assert_eq!(
        sources.observe(second, true, 5),
        Some(References(vec![Some(30)]))
    );
    assert_eq!(
        sources.observe(third, true, 9),
        Some(References(vec![Some(30), Some(5)]))
    );

    sources.reset();
    assert_eq!(
        sources.observe(third, true, 9),
        Some(References(vec![None, None]))
    );
    sources.reset();
    assert_eq!(
        sources.observe(second, true, 5),
        Some(References(vec![None]))
    );
    assert_eq!(
        sources.observe(third, true, 9),
        Some(References(vec![None, Some(5)]))
    );

    let mut a = Av2TemporalAssembler::default();
    let implicit = assemble(&mut a, vec![td(), seq(), regular()]).unwrap();
    assert!(implicit.frames()[0].info().missing_reference_history());
    sources.reset();
    assert_eq!(sources.observe(&implicit.frames()[0], true, 1), None);
    let explicit = finish_inter(explicit_inter_header(0, 2, None));
    let joined = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), explicit],
    )
    .unwrap();
    assert!(joined.frames()[0].info().missing_reference_history());
    assert_eq!(
        sources.observe(&joined.frames()[0], true, 2),
        Some(References(vec![None]))
    );
}

pub(super) fn show_slot(slot: u8, hint: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(2, 0b11).unwrap(); // MFH and sequence zero
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bit(false);
    bits.write_bits(7, hint.into()).unwrap();
    bits.write_bit(true);
    obu(Kind::RegularSef, bits)
}

fn svt_colored_keys(base: Option<&[u8]>, upper: Option<&[u8]>) -> Av2TemporalAssembler {
    let mut a = Av2TemporalAssembler::default();
    let mut records = vec![td(), svt_embedded_sequence(false, 3)];
    for (m, ci) in [(0, base), (1, upper)] {
        if let Some(bytes) = ci {
            let ci = Av2Obu::decode_exact(bytes).unwrap();
            records.push(if m == 0 { ci } else { in_embedded_layer(ci, m) });
        }
        records.push(svt_embedded_key(m));
    }
    let unit = assemble(&mut a, records).unwrap();
    assert_eq!(unit.frames().len(), 2);
    a
}

fn svt_m1_inter(slot: u8) -> Av2Obu {
    // SVT's second picture with one explicit reference at slot 0 or 5.
    // AVM v1.0.0 --all-layers produces the same three pictures with either
    // choice when the two layers use BT.709. Keep the entropy data intact.
    let mut payload = regular().payload().to_vec();
    let index = match slot {
        0 => 0x11,
        5 => 0xb1,
        _ => unreachable!(),
    };
    payload.splice(..9, [0xf4, 8, 0x99, index, 0x9e, 0, 0xa2, 0x14, 3, 0x80]);
    let header = Av2ObuHeader::try_new(Kind::RegularTileGroup, 0, Some((1, 0))).unwrap();
    Av2Obu::try_new(header, payload.into()).unwrap()
}

#[test]
fn color_is_checked_only_for_selected_prediction_slots() {
    let sdr = &[3, 0x60, 0x60, 0x34][..];
    let pq = &[3, 0x60, 0x60, 0x44][..];
    let keys = || svt_colored_keys(Some(sdr), Some(pq));
    let same_layer = assemble(&mut keys(), vec![td(), svt_m1_inter(5)]).unwrap();
    assert_eq!(
        same_layer.frames()[0].info().reference_slots(),
        Some(&[5][..])
    );
    // SEF has a physical source, but no ref_frame_idx.
    let sef = in_embedded_layer(show_slot(0, 1), 1);
    assemble(&mut keys(), vec![td(), sef]).unwrap();
    // With implicit ranking the matching M1 slot occurs before M0.
    let implicit = in_embedded_layer(regular(), 1);
    let mut same = svt_colored_keys(Some(sdr), None);
    let unit = assemble(&mut same, vec![td(), implicit.clone()]).unwrap();
    assert_eq!(unit.frames()[0].info().reference_slots(), Some(&[5, 0][..]));
    for inter in [svt_m1_inter(0), implicit] {
        let mut a = keys();
        let error = assemble(&mut a, vec![td(), inter]).unwrap_err();
        assert!(
            matches!(error, Av2CodecError::FrameHeader { offset: 2, source }
            if matches!(*source, Av2CodecError::InvalidField { field: "ref_frame_idx", value: 0 }))
        );
        // A rejected unit cannot leave its reconstruction in the map.
        assert!(assemble(&mut a, vec![td(), svt_m1_inter(5)]).is_err());
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    }
    assemble(
        &mut svt_colored_keys(None, Some(pq)),
        vec![td(), svt_m1_inter(0)],
    )
    .unwrap();
}

#[test]
fn color_uses_resolved_components_and_preserves_unassigned_values() {
    let sdr = &[3, 0x60, 0x60, 0x34][..];
    let check = |ci: &[u8]| {
        let mut a = svt_colored_keys(Some(sdr), Some(ci));
        assemble(&mut a, vec![td(), svt_m1_inter(0)])
    };
    for ci in [
        &[6, 0x60, 0x60, 0, 0x20, 0x20, 0x34][..], // explicit BT.709
        &[3, 0x60, 0x60, 0x24],                    // studio swing, same space
        &[3, 0x60, 0x60, 0xaa],                    // unassigned preset
        &[6, 0x60, 0x60, 0, 0x40, 0x40, 0x54],     // unspecified CICP triplet
        &[6, 0x60, 0x60, 0, 0x20, 0x60, 0x74],     // reserved AV2 transfer and matrix
        &[6, 0x60, 0x60, 0x0f, 0x6f, 0x6f, 0x74],  // future CICP codes
    ] {
        check(ci).unwrap();
    }
    for ci in [
        [6, 0x60, 0x60, 1, 0x20, 0x20, 0x34], // BT.2020 primaries
        [6, 0x60, 0x60, 0, 0x22, 0, 0x34],    // PQ transfer only
        [6, 0x60, 0x60, 0, 0x20, 0x21, 0xf4], // IPT-C2 matrix only
        [6, 0x60, 0x60, 0, 0x40, 0x22, 0x34], // unspecified primaries, YCgCo-Ro
    ] {
        assert_eq!(check(&ci).unwrap_err().assembly_offset(), Some(2));
    }
}

#[test]
fn show_existing_resolves_before_overwrite_and_never_becomes_a_producer() {
    let mut a = Av2TemporalAssembler::default();
    let key = picture_at(Kind::ClosedLoopKey, 0, Av2Output::NotOutput, None, 0, 0);
    let show = group(Kind::RegularSef, 0xc6);
    let first = assemble(&mut a, vec![td(), seq(), key, show]).unwrap();
    let mut sources = Av2ReferenceSources::default();
    let mut state = Av2ReferenceState::default();
    let snapshot = sources.snapshot();
    assert_eq!(snapshot.restore(), state);
    assert_eq!(
        sources.observe(&first.frames()[0], true, String::from("key")),
        Some(References(vec![]))
    );
    state.observe(&first.frames()[0], true);
    assert_eq!(sources.snapshot().restore(), state);
    assert_eq!(
        sources.observe(&first.frames()[1], false, String::from("SEF")),
        Some(ShowExisting(String::from("key")))
    );
    state.observe(&first.frames()[1], false);
    assert_eq!(sources.snapshot().restore(), state);
    let replace = finish_inter(explicit_inter_header(0, 0, None));
    let next = assemble(&mut a, vec![td(), replace]).unwrap();
    assert_eq!(
        sources.observe(&next.frames()[0], true, String::from("inter")),
        Some(References(vec![Some(String::from("key"))]))
    );
    let again = assemble(&mut a, vec![td(), show_slot(0, 5)]).unwrap();
    assert_eq!(
        sources.observe(&again.frames()[0], true, String::from("repeat")),
        Some(ShowExisting(String::from("inter")))
    );
    sources.reset();
    assert_eq!(
        sources.observe(&again.frames()[0], true, String::new()),
        None
    );
    assert_eq!(snapshot.restore(), Av2ReferenceState::default());
}

#[test]
fn indexed_snapshots_are_immutable_across_checkpoints_and_restart() {
    let mut sources = Av2ReferenceSources::default();
    let mut state = Av2ReferenceState::default();
    let mut a = Av2TemporalAssembler::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let mut saved = Vec::new();
    let snapshot = sources.snapshot();
    let full_bytes = snapshot.heap_bytes();
    sources.observe(&key.frames()[0], true, 0);
    state.observe(&key.frames()[0], true);
    let mut full = 0;
    for i in 1..=79 {
        let picture = picture_at(
            Kind::RegularTileGroup,
            0,
            Av2Output::Immediate,
            None,
            i,
            i % 8,
        );
        let next = assemble(&mut a, vec![td(), picture]).unwrap();
        let snapshot = sources.snapshot();
        if snapshot.heap_bytes() == full_bytes {
            full += 1;
        }
        saved.push((snapshot, state.clone()));
        sources.observe(&next.frames()[0], true, i);
        state.observe(&next.frames()[0], true);
    }
    assert_eq!(full, 2);
    sources.reset();
    assert_eq!(sources.snapshot().restore(), Av2ReferenceState::default());
    for (snapshot, expected) in saved.into_iter().rev() {
        assert_eq!(snapshot.restore(), expected);
    }
}

fn open_key() -> Av2Obu {
    open_key_at(0)
}

pub(super) fn open_key_at(hint: u8) -> Av2Obu {
    open_with_refs(hint, 0, None, &[], true)
}

fn open_with_refs(hint: u8, slot: u8, id: Option<u8>, refs: &[u8], implicit: bool) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first group, MFH 0, sequence 0
    bits.write_bits(3, id.map_or(0, |v| u64::from(v) + 1))
        .unwrap();
    bits.write_bits(3, refs.len() as u64).unwrap();
    for &reference in refs {
        bits.write_bits(3, reference.into()).unwrap();
    }
    bits.write_bit(implicit);
    bits.write_bit(false); // no size override
    bits.write_bits(7, hint.into()).unwrap();
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bits(3, 0).unwrap(); // screen content, intra BC, disable CDF
    intra_tools(&mut bits);
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::OpenLoopKey, bits)
}

// SVT's first tile with independently delimited headers. The hidden CLK
// assigns LT0 to slot 0. A second hidden OLK can supply LT1 in slot 1.
fn svt_intra(prefix: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(&[prefix, &IVF[77..286]].concat()[..]).unwrap()
}

fn svt_hidden_clk() -> Av2Obu {
    svt_intra(&[0xd8, 1, 0x10, 0xe4, 0, 8, 0x44, 0, 0])
}

fn svt_open() -> Av2Obu {
    svt_intra(&[0xd9, 1, 0x14, 0xe0, 0x88, 0x21, 8, 0x44, 0, 0])
}

fn svt_hidden_open() -> Av2Obu {
    svt_intra(&[0xd9, 1, 0x14, 0xe8, 0, 0x48, 0x42, 0x20, 0, 0])
}

fn svt_open_with_two_ids() -> Av2Obu {
    svt_intra(&[0xd9, 1, 0x14, 0xe1, 3, 4, 0x41, 8, 0x80, 0])
}

fn svt_open_with_repeated_id() -> Av2Obu {
    svt_intra(&[0xd9, 1, 0x14, 0xe1, 1, 4, 0x21, 8, 0x80, 0])
}

fn svt_regular_intra() -> Av2Obu {
    svt_intra(&[0xd8, 1, 0x1c, 0xe8, 0x2d, 4, 0x22, 0, 0])
}

#[test]
fn only_discarded_leading_frames_can_lack_pre_access_history() {
    let mut warm = Av2TemporalAssembler::default();
    assemble(&mut warm, vec![td(), seq(), clk()]).unwrap();
    for (mut assembler, cold) in [(warm, false), (Av2TemporalAssembler::default(), true)] {
        let unit = assemble(
            &mut assembler,
            vec![
                td(),
                seq(),
                svt_hidden_open(),
                open_with_refs(4, 2, None, &[1], true),
            ],
        )
        .unwrap();
        assert_eq!(unit.frames()[1].info().ref_long_term_id, [1]);
        let show = Av2Obu::try_new(
            Av2ObuHeader::new(Kind::LeadingSef),
            show_slot(7, 3).payload().clone(),
        )
        .unwrap();
        let result = assemble(&mut assembler, vec![td(), show]);
        if cold {
            let leading = result.unwrap();
            assert!(leading.frames()[0].is_discarded());
        } else {
            let error = result.unwrap_err();
            assert!(
                matches!(error, Av2CodecError::FrameHeader { offset: 2, source }
                if matches!(*source, Av2CodecError::InvalidField { field: "frame_to_show_map_idx", value: 7 }))
            );
        }
    }
}

#[test]
fn a_discarded_sef_snapshot_does_not_clear_known_empty_slots_permanently() {
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(&mut a, vec![td(), seq(), svt_hidden_clk(), svt_open()]).unwrap();
    let mut sources = Av2ReferenceSources::<usize>::default();
    for (i, f) in unit.frames().iter().enumerate() {
        sources.observe(f, i == 0, i);
    }
    let show = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::LeadingSef),
        show_slot(7, 1).payload().clone(),
    )
    .unwrap();
    let leading = assemble(&mut a, vec![td(), show.clone()]).unwrap();
    let frame = &leading.frames()[0];
    assert!(frame.is_discarded());
    let inspect = |state: &Av2ReferenceState| {
        Av2FrameInfo::inspect_bytes_with(
            show.payload().clone(),
            Av2FrameContext {
                header: show.header(),
                sequence: frame.config().sequence(),
                multi_frame: None,
                references: Some(state),
                first_picture_in_tu: true,
            },
        )
        .parsed
    };
    let committed = sources.snapshot().restore();
    assert!(inspect(&committed).is_err());
    assert!(inspect(&sources.snapshot_for(frame).restore()).is_ok());
    assert_eq!(sources.observe(frame, true, 2), None);
    assert_eq!(sources.snapshot().restore(), committed);
    assemble(&mut a, vec![td(), svt_regular_intra()]).unwrap();
    assert!(assemble(&mut a, vec![td(), show_slot(7, 6)]).is_err());
}

#[test]
fn a_hidden_closed_key_must_be_available_to_the_open_access_layer() {
    let mut a = Av2TemporalAssembler::default();
    for warm in [false, true] {
        let mut state = a.clone();
        let unit = assemble(
            &mut state,
            vec![
                td(),
                output::embedded_sequence(true),
                svt_hidden_clk(),
                in_embedded_layer(open_with_refs(4, 2, None, &[0], true), 1),
            ],
        )
        .unwrap();
        assert!(!unit.is_closed_random_access(), "warm={warm}");
        assert_eq!(
            unit.decode_step(),
            codec_av2::assembly::Av2DecodeStep::Continue
        );
        if !warm {
            let ok = assemble(
                &mut a,
                vec![
                    td(),
                    output::embedded_sequence(true),
                    svt_hidden_clk(),
                    open_with_refs(4, 2, None, &[0], true),
                ],
            )
            .unwrap();
            assert!(ok.is_closed_random_access());
        }
    }
}

#[test]
fn an_open_access_point_can_import_a_hidden_long_term_key() {
    // AVM v1.0.0 displays the OLK and the regular picture exactly once.
    // Both reconstructions match the unmodified SVT key picture.
    let mut a = Av2TemporalAssembler::default();
    let first = assemble(&mut a, vec![td(), seq(), svt_hidden_clk(), svt_open()]).unwrap();
    assert!(first.is_closed_random_access());
    assert_eq!(first.frames()[0].output(), Av2Output::NotOutput);
    assert_eq!(first.frames()[1].output(), Av2Output::Implicit);
    assert_eq!(first.frames()[1].info().ref_long_term_id, [0]);
    let next = assemble(&mut a, vec![td(), svt_regular_intra()]).unwrap();
    assert_eq!(
        output::displayed_offsets(&[first.clone(), next.clone()]),
        [242, 2]
    );
    // The producer of the retained reference is the imported key, not
    // the random access frame and not the SEF.
    let show = assemble(&mut a, vec![td(), show_slot(0, 6)]).unwrap();
    let mut sources = Av2ReferenceSources::default();
    for (i, frame) in first.frames().iter().enumerate() {
        assert_eq!(sources.observe(frame, i == 0, i), Some(References(vec![])));
    }
    sources.observe(&next.frames()[0], true, 2);
    assert_eq!(
        sources.observe(&show.frames()[0], true, 3),
        Some(ShowExisting(0))
    );
}

#[test]
fn a_swapped_external_sequence_ignores_unactivated_headers_on_the_waiting_stream() {
    let ras = include_bytes!("../data/avm-ras-start.obu");
    let swapped = Av2Obu::decode_exact(&[8, 0x50, 4, 0x24, 0x42, 0, 0, 0x42, 0x70][..]).unwrap();
    let sequence = Av2Obu::decode_exact(&ras[2..26]).unwrap();
    let key = Av2Obu::decode_exact(&ras[26..115]).unwrap();
    let access = Av2Obu::decode_exact(&ras[141..164]).unwrap();
    let delta = Av2Obu::decode_exact(&ras[166..]).unwrap();
    let mut changed = ras[2..26].to_vec();
    changed[19] ^= 0x40;
    for dormant in [
        sequence.clone(),
        remap_sequence_id(sequence.clone(), 1),
        Av2Obu::decode_exact(&changed[..]).unwrap(),
    ] {
        let mut a = Av2TemporalAssembler::for_random_access();
        let bank = [sequence.clone(), in_extended_layer(dormant, 1)];
        a.install_external_parameters(9000, &bank).unwrap();
        a.assemble_external_unit(100, vec![output::operation(false), key.clone()])
            .unwrap();
        let waiting = a
            .assemble_external_unit(500, vec![in_extended_layer(delta.clone(), 1)])
            .unwrap();
        assert_eq!(waiting.waiting_xlayers(), 2);
        assert!(waiting.frames().is_empty());
        let start = a
            .assemble_external_unit(1000, vec![swapped.clone(), access.clone()])
            .unwrap();
        let next = a.assemble_external_unit(1100, vec![delta.clone()]).unwrap();
        let mut sources = Av2ReferenceSources::default();
        assert_eq!(
            sources.observe(&start.frames()[0], true, 11),
            Some(References(vec![]))
        );
        assert_eq!(
            sources.observe(&next.frames()[0], true, 12),
            Some(References(vec![Some(11)]))
        );
        for unit in [&start, &next] {
            let f = &unit.frames()[0];
            assert_eq!((f.stream_id(), f.header().xlayer_id()), (1, 0));
            assert_eq!(f.config().sequence(), &bank[0]);
            assert_eq!(f.config().sequence_offset(), 9000);
        }
    }
}

#[cfg(feature = "decode")]
#[test]
fn an_open_key_renumbering_one_stream_preserves_the_other_streams_inter_references() {
    use codec_av2::decode::Decoder;
    use sha2::{Digest, Sha256};

    // Both X streams start with SVT's key. The OLK changes the MSDO
    // from [0, 1] to [1, 0] but does not start a new CMVS (§7.3.2).
    let swap = Av2Obu::decode_exact(&[8, 0x50, 4, 0x24, 0x42, 0, 0, 0x42, 0x70][..]).unwrap();
    let upper = |o| in_extended_layer(o, 1);
    let mut a = Av2TemporalAssembler::default();
    let mut decoder = Decoder::default();
    let mut streams = [Vec::new(), Vec::new()];
    for (pos, obus) in [
        vec![
            td(),
            output::operation(false),
            seq(),
            clk(),
            upper(seq()),
            upper(clk()),
        ],
        vec![td(), swap, upper(seq()), upper(svt_open())],
        vec![td(), upper(svt_regular_intra())],
        vec![td(), regular()],
        vec![td(), Av2Obu::decode_exact(&IVF[532..551]).unwrap()],
    ]
    .into_iter()
    .enumerate()
    {
        let unit = assemble(&mut a, obus).unwrap();
        assert_eq!(unit.is_closed_random_access(), pos == 0);
        for (index, frame) in unit.frames().iter().enumerate() {
            let picture = decoder.decode_frame(&unit, index).unwrap().unwrap();
            let mut bytes = Vec::new();
            for plane in 0..3 {
                for row in picture.rows_u8(plane) {
                    bytes.extend_from_slice(row);
                }
            }
            streams[usize::from(frame.stream_id())].push(bytes);
        }
    }
    // AVM 1.0.0 --num-streams=2 --rawvideo. Stream 1's two inter
    // pictures release in the opposite order from their coded payloads.
    streams[1].swap(1, 2);
    for (pictures, expected) in streams.iter().zip([
        "25b07b71a87a2e2d357c627325825e5f23d92d8b672feac9e011f430ffb15a1c",
        "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0",
    ]) {
        assert_eq!(format!("{:x}", Sha256::digest(pictures.concat())), expected);
    }
}

#[cfg(feature = "decode")]
#[test]
fn open_keys_preserve_the_imported_slots_and_decode_their_own_tile_data() {
    use codec_av2::decode::{Decoder, OutputMode};

    let key = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), clk()],
    )
    .unwrap();
    let expected = Decoder::default().decode_frame(&key, 0).unwrap().unwrap();
    for keys in [
        vec![svt_open()],
        vec![svt_open_with_repeated_id()],
        vec![svt_hidden_open(), svt_open_with_two_ids()],
    ] {
        let mut a = Av2TemporalAssembler::default();
        let mut records = vec![td(), seq(), svt_hidden_clk()];
        records.extend(keys);
        let first = assemble(&mut a, records).unwrap();
        let next = assemble(&mut a, vec![td(), svt_regular_intra()]).unwrap();
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let mut decoder = Decoder::new(mode);
            for unit in [&first, &next] {
                for (i, frame) in unit.frames().iter().enumerate() {
                    let decoded = decoder
                        .decode_frame(unit, i)
                        .unwrap_or_else(|e| panic!("{:?} at {i}: {e:?}", frame.header().obu_type))
                        .unwrap();
                    assert_eq!(decoded.size(), expected.size());
                    for plane in 0..3 {
                        assert!(decoded.rows_u8(plane).eq(expected.rows_u8(plane)));
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn avm_confirms_the_imported_key_and_cross_layer_prediction_vectors() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    let decode = |records: &[Av2Obu]| {
        // These vectors all retain the SVT fixture's 128x96, 8-bit format.
        let mut ivf = IVF[..44].to_vec();
        for record in records {
            ivf.extend(record.encode_to_vec().unwrap());
        }
        let size = u32::try_from(ivf.len() - 44).unwrap();
        ivf[24..28].copy_from_slice(&1u32.to_le_bytes());
        ivf[32..36].copy_from_slice(&size.to_le_bytes());
        let mut child = Command::new("avmdec")
            .args([
                "--codec=av2",
                "--i420",
                "--rawvideo",
                "--all-layers",
                "--threads=1",
                "--output-bit-depth=8",
                "-o",
                "-",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&ivf).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let key = decode(&[td(), seq(), clk()]);
    assert_eq!(key.len(), 128 * 96 * 3 / 2);
    for mut keys in [
        vec![svt_open()],
        vec![svt_open_with_repeated_id()],
        vec![svt_hidden_open(), svt_open_with_two_ids()],
    ] {
        let mut records = vec![td(), seq(), svt_hidden_clk()];
        records.append(&mut keys);
        records.extend([td(), svt_regular_intra()]);
        assert!(decode(&records) == key.repeat(2));
    }
    let ci = Av2Obu::decode_exact(&[3, 0x60, 0x60, 0x34][..]).unwrap();
    let inter = |slot| {
        decode(&[
            td(),
            svt_embedded_sequence(false, 3),
            ci.clone(),
            svt_embedded_key(0),
            in_embedded_layer(ci.clone(), 1),
            svt_embedded_key(1),
            td(),
            svt_m1_inter(slot),
        ])
    };
    let lower = inter(0);
    assert_eq!(lower.len(), 3 * key.len());
    assert!(lower[..2 * key.len()] == key.repeat(2));
    assert!(lower == inter(5));
}

#[test]
fn importing_keys_does_not_relax_ordinary_picture_order() {
    let short = svt_intra(&[0xd8, 1, 0x10, 0xe0, 0, 8, 0x44, 0, 0]);
    let hidden_open = || open_with_refs(2, 1, Some(1), &[], false);
    let interloper = picture_at(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None, 1, 2);
    for frames in [
        vec![clk(), svt_open()],
        vec![short, svt_open()],
        vec![svt_hidden_clk(), open_with_refs(4, 1, None, &[], true)],
        vec![svt_hidden_clk(), interloper, svt_open()],
        vec![hidden_open(), svt_hidden_clk(), svt_open()],
        vec![svt_hidden_clk(), hidden_open(), svt_regular_intra()],
        vec![svt_hidden_clk(), hidden_open(), ras_with_slot(1, 1)],
        vec![svt_hidden_clk(), svt_hidden_clk(), svt_open()],
    ] {
        let mut records = vec![td(), seq()];
        records.extend(frames);
        rejected(records, Problem::FrameOrder);
    }
}

#[test]
fn only_surviving_pre_open_long_term_frames_may_be_declared() {
    let leading = || svt_intra(&[0xd8, 1, 0x18, 0xe8, 0x14, 4, 0x22, 0, 0]);
    let omitted = || svt_intra(&[0xd9, 1, 0x14, 0xe0, 0x41, 8, 0x42, 0x20, 0, 0]);
    let replaced = svt_intra(&[0xd9, 1, 0x14, 0xe0, 0x88, 0x20, 8, 0x44, 0, 0]);
    for (open, overwrite, valid) in [
        (svt_open(), false, true),
        (omitted(), false, false),
        (replaced, false, false),
        (open_with_refs(4, 0, Some(0), &[0], true), false, false),
        (svt_open_with_repeated_id(), false, true),
        (svt_open(), true, false),
        (omitted(), true, true),
    ] {
        let mut a = Av2TemporalAssembler::default();
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        assemble(&mut a, vec![td(), seq(), open]).unwrap();
        if overwrite {
            assemble(&mut a, vec![td(), leading()]).unwrap();
        }
        let next = assemble(&mut a, vec![td(), svt_regular_intra()]);
        if valid {
            next.unwrap();
        } else {
            assert!(
                matches!(next.unwrap_err(), Av2CodecError::FrameHeader { offset: 2, source }
                if matches!(*source, Av2CodecError::InvalidField { field: "ref_long_term_id", value: 0 }))
            );
        }
    }
    // A cold join can still obtain LT0 externally. A new CLK, in turn,
    // starts a fresh CVS without consulting or guessing the old suffix.
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), svt_open()]).unwrap();
    assemble(&mut a, vec![td(), svt_regular_intra()]).unwrap();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assemble(&mut a, vec![td(), seq(), omitted()]).unwrap();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
}

#[test]
fn first_regular_after_open_access_discards_unknown_and_leading_slots() {
    let mut a = Av2TemporalAssembler::default();
    let open = assemble(&mut a, vec![td(), seq(), open_key()]).unwrap();
    assert_eq!(open.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert_eq!(open.frames()[0].info().refresh_mask(), Some(1));
    let leading = |slot| {
        picture_at(
            Kind::LeadingTileGroup,
            0,
            Av2Output::Immediate,
            None,
            1,
            slot,
        )
    };
    let before = assemble(&mut a, vec![td(), leading(2)]).unwrap();
    let next = assemble(&mut a, vec![td(), regular()]).unwrap();
    let info = next.frames()[0].info();
    assert_eq!(info.reference_slots(), Some(&[0][..]));
    assert!(info.has_all_tiles());
    assert!(!info.missing_reference_history());
    let mut sources = Av2ReferenceSources::<u32>::default();
    let mut expected = Av2ReferenceState::default();
    for (unit, id, refs) in [
        (&open, 44, Some(References(vec![]))),
        (&before, 12, None),
        (&next, 60, Some(References(vec![Some(44)]))),
    ] {
        assert_eq!(sources.snapshot().restore(), expected);
        assert_eq!(sources.observe(&unit.frames()[0], true, id), refs);
        expected.observe(&unit.frames()[0], true);
    }
    assert_eq!(sources.snapshot().restore(), expected);
    assert!(
        assemble(
            &mut a,
            vec![td(), finish_inter(explicit_inter_header(2, 3, None))]
        )
        .is_err()
    );

    let open = assemble(&mut a, vec![td(), seq(), open_key()]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&open.frames()[0], true);
    let overwrite = leading(0);
    let trace = Av2FrameInfo::inspect_bytes_with(
        overwrite.payload().clone(),
        Av2FrameContext {
            header: overwrite.header(),
            sequence: open.frames()[0].config().sequence(),
            multi_frame: None,
            references: Some(&state),
            first_picture_in_tu: true,
        },
    );
    assert!(trace.parsed.is_err());
    assert_eq!(
        trace
            .tree
            .find_by_path("frame_header_info.parameters.frame_to_refresh")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    assert!(assemble(&mut a, vec![td(), overwrite]).is_err());
}

fn ras_with_slot(id: u8, slot: u8) -> Av2Obu {
    ras_with_ids(&[id], slot)
}

fn ras_with_ids(ids: &[u8], slot: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap();
    bits.write_bit(true); // restricted prediction
    bits.write_bits(3, ids.len() as u64).unwrap();
    for &id in ids {
        bits.write_bits(3, id.into()).unwrap();
    }
    bits.write_bit(true); // immediate output, size override inferred
    bits.write_bits(7, 1).unwrap();
    bits.write_bits(3, 1).unwrap(); // one explicit reference
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bits(7, 127).unwrap();
    bits.write_bits(7, 95).unwrap();
    inter_tools(&mut bits, true);
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::RasFrame, bits)
}

#[test]
fn a_ras_or_olk_can_follow_multiple_imported_keys() {
    for target in [
        ras_with_ids(&[0, 1], 0),
        ras_with_ids(&[1, 0], 1),
        svt_open_with_two_ids(),
    ] {
        let mut a = Av2TemporalAssembler::default();
        let second = svt_hidden_open();
        let unit = assemble(&mut a, vec![td(), seq(), svt_hidden_clk(), second, target]).unwrap();
        assert!(unit.is_closed_random_access());
        let mut sources = Av2ReferenceSources::default();
        let mut state = Av2ReferenceState::default();
        for (i, f) in unit.frames().iter().enumerate() {
            assert_eq!(sources.snapshot().restore(), state);
            let selected = f.info().reference_slots().unwrap();
            let expected = selected.iter().map(|&s| Some(usize::from(s))).collect();
            assert_eq!(sources.observe(f, i == 0, i), Some(References(expected)));
            state.observe(f, i == 0);
        }
        assert_eq!(sources.snapshot().restore(), state);
        assemble(&mut a, vec![td(), svt_regular_intra()]).unwrap();
    }
}

#[test]
fn the_open_reference_check_is_per_layer_and_includes_transitive_dependants() {
    let key = |m: u8| {
        let key = svt_embedded_key(m);
        let mut payload = key.payload().to_vec();
        payload[0] += m << 2; // assign LT0, LT1 and LT2 to slots 0, 5 and 6
        Av2Obu::try_new(key.header(), payload.into()).unwrap()
    };
    for (transitive, base, upper, valid) in [
        (true, &[0, 1, 2][..], &[1, 2][..], true),
        (true, &[0, 1], &[1, 2], false), // M2 depends on M0 via M1
        (true, &[0, 1, 2], &[2], false), // M0's declaration cannot cover M1
        (false, &[0], &[1, 2], true),
        (false, &[0, 1], &[1, 2], false), // M1 is independent of M0
        (false, &[0], &[0, 1, 2], false), // lower M0 does not depend on M1
    ] {
        let mut a = Av2TemporalAssembler::default();
        let sequence = output::embedded_sequence(transitive);
        assemble(&mut a, vec![td(), sequence.clone(), key(0), key(1), key(2)]).unwrap();
        assemble(
            &mut a,
            vec![
                td(),
                sequence,
                open_with_refs(4, 1, None, base, true),
                in_embedded_layer(open_with_refs(4, 2, None, upper, true), 1),
            ],
        )
        .unwrap();
        let next = assemble(&mut a, vec![td(), svt_regular_intra()]);
        assert_eq!(
            next.is_ok(),
            valid,
            "base={base:?}, upper={upper:?}, {next:?}"
        );
    }
}

#[test]
fn the_olk_unit_itself_can_consume_or_replace_a_long_term_slot() {
    for (refs, valid) in [(&[0][..], false), (&[][..], true)] {
        let mut a = Av2TemporalAssembler::default();
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        let open = open_with_refs(4, 1, None, refs, false);
        let replacement = picture_at(Kind::RegularTileGroup, 0, Av2Output::Immediate, None, 5, 0);
        assemble(&mut a, vec![td(), seq(), open, replacement]).unwrap();
        assert_eq!(assemble(&mut a, vec![td(), show_slot(0, 6)]).is_ok(), valid);
    }
    for (refs, valid) in [(&[0][..], true), (&[][..], false)] {
        let mut a = Av2TemporalAssembler::default();
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        let open = open_with_refs(1, 1, None, refs, false);
        assert_eq!(
            assemble(
                &mut a.clone(),
                vec![td(), seq(), open.clone(), show_slot(0, 2)]
            )
            .is_ok(),
            valid,
        );
        let inter = finish_inter(explicit_inter_header(0, 2, None));
        assert_eq!(
            assemble(&mut a, vec![td(), seq(), open, inter]).is_ok(),
            valid
        );
    }
}

#[test]
fn ras_retains_only_listed_long_term_slots_and_one_new_picture() {
    let mut a = Av2TemporalAssembler::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert_eq!(key.frames()[0].info().long_term_id_plus_1, Some(1));
    let res = assemble(&mut a, vec![td(), seq(), ras_with_slot(0, 0)]).unwrap();
    assert_eq!(res.random_access(), Av2RandomAccess::OpenOrSwitch);
    let info = res.frames()[0].info();
    assert_eq!(info.refresh_mask(), Some(0xfe));
    assert_eq!(info.reference_slots(), Some(&[0][..]));
    assert!(info.has_all_tiles());

    let mut sources = Av2ReferenceSources::<u8>::default();
    let mut expected = Av2ReferenceState::default();
    sources.observe(&key.frames()[0], true, 74);
    expected.observe(&key.frames()[0], true);
    let before_ras = sources.snapshot();
    assert_eq!(before_ras.restore(), expected);
    assert_eq!(
        sources.observe(&res.frames()[0], true, 3),
        Some(References(vec![Some(74)]))
    );
    expected.observe(&res.frames()[0], true);
    assert_eq!(sources.snapshot().restore(), expected);
    let show = assemble(&mut a.clone(), vec![td(), show_slot(1, 2)]).unwrap();
    assert_eq!(
        sources.clone().observe(&show.frames()[0], true, 4),
        Some(ShowExisting(3))
    );
    // RAS preserves slot 0 for restricted prediction. It cannot be
    // displayed. Slot 2 was invalidated by the refresh.
    for slot in [0, 2] {
        let error = assemble(&mut a.clone(), vec![td(), show_slot(slot, 2)]).unwrap_err();
        assert!(matches!(
            error, Av2CodecError::FrameHeader { offset: 2, source }
                if matches!(*source, Av2CodecError::InvalidField { field: "frame_to_show_map_idx", value } if value == slot.into())
        ));
    }

    let next = finish_inter(explicit_inter_header(1, 3, Some(0)));
    assert!(
        assemble(&mut a, vec![td(), next]).unwrap().frames()[0]
            .info()
            .has_all_tiles()
    );
    let nonexistent = finish_inter(explicit_inter_header(2, 3, None));
    assert!(assemble(&mut a, vec![td(), nonexistent]).is_err());

    for bad in [
        ras_with_slot(1, 0),
        ras_with_slot(7, 0),
        ras_with_slot(0, 1),
    ] {
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        assert!(assemble(&mut a, vec![td(), seq(), bad]).is_err());
    }
}

fn global_from(slot: u8, default_model: bool) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first group, sequence 0
    bits.write_bits(3, 0b110).unwrap(); // immediate inter, no size inheritance
    bits.write_bits(7, 2).unwrap();
    bits.write_bits(2, 0).unwrap(); // primary derived
    bits.write_bit(true);
    bits.write_bits(3, 3).unwrap(); // refresh slot 3
    bits.write_bit(true); // explicit map
    bits.write_bits(3, 1).unwrap();
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bit(false); // no MV prediction
    inter_tools(&mut bits, false);
    bits.write_bit(true); // global motion
    bits.write_bit(default_model); // our_ref ns(2)
    if slot != 0 {
        bits.write_bit(false); // not global for the unrestricted reference
    }
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::RegularTileGroup, bits)
}

#[test]
fn restricted_slots_cannot_supply_size_or_a_global_motion_predictor() {
    let sequence = enable_inter_flag("enable_global_motion");
    let mut a = Av2TemporalAssembler::default();
    let key = assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    let ras = assemble(&mut a, vec![td(), sequence.clone(), ras_with_slot(0, 0)]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&key.frames()[0], true);
    state.observe(&ras.frames()[0], true);
    for (frame, path) in [
        (
            finish_inter(explicit_inter_header(0, 3, None)),
            "frame_header_info.parameters.size_reference[0].found_ref",
        ),
        // Slot 0 is restricted. Slot 1 is the RAS whose only saved predictor is restricted.
        (
            global_from(0, false),
            "frame_header_info.global_motion.our_ref",
        ),
        (
            global_from(1, false),
            "frame_header_info.global_motion.our_ref",
        ),
    ] {
        let ctx = Av2FrameContext {
            header: frame.header(),
            references: Some(&state),
            first_picture_in_tu: true,
            sequence: &sequence,
            multi_frame: None,
        };
        let report = Av2FrameInfo::inspect_bytes_with(frame.payload().clone(), ctx);
        assert!(report.parsed.is_err(), "{path}");
        assert_eq!(
            report.tree.find_by_path(path).unwrap().status,
            NodeStatus::Invalid,
            "{path}"
        );
        assert!(assemble(&mut a.clone(), vec![td(), frame]).is_err());
    }
    for slot in [0, 1] {
        let unit = assemble(&mut a.clone(), vec![td(), global_from(slot, true)]).unwrap();
        let info = unit.frames()[0].info();
        assert!(info.has_all_tiles());
        assert_eq!(info.global_motion.as_ref().unwrap().our_ref, 1);
    }
}

#[test]
fn open_key_with_long_term_ids_cannot_wrap_the_order_hint() {
    let mut a = Av2TemporalAssembler::default();
    let key = picture_at(Kind::ClosedLoopKey, 0, Av2Output::Immediate, None, 127, 0);
    let initial = assemble(&mut a, vec![td(), seq(), key]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&initial.frames()[0], true);
    let open = open_key();
    let ctx = Av2FrameContext {
        header: open.header(),
        references: Some(&state),
        first_picture_in_tu: true,
        sequence: initial.frames()[0].config().sequence(),
        multi_frame: None,
    };
    let report = Av2FrameInfo::inspect_bytes_with(open.payload().clone(), ctx);
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("frame_header_info.order_hint")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    assert!(assemble(&mut a, vec![td(), seq(), open]).is_err());
}

#[test]
fn hidden_closed_key_can_supply_the_output_of_its_own_unit() {
    let key = picture(Kind::ClosedLoopKey, 0, Av2Output::NotOutput, None);
    let show = group(Kind::RegularSef, 0xc6); // slot 0, derive, stop bit
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), key, show],
    )
    .unwrap();
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.frames()[1].info().display_order_hint(), Some(4));
    assert_eq!(unit.display_size(), Some((128, 96)));
}

#[test]
fn only_applying_grain_requires_a_film_grain_model() {
    let sequence = new_layout(0xa5);
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    assert!(unit.is_closed_random_access());
    let info = unit.frames()[0].info();
    assert_eq!(info.header_bits(), Some(43));
    assert_eq!(info.fgm_id, None);
    let key = clk();
    let mut src = MsbBitReader::new(key.payload());
    let mut bits = MsbBitWriter::new();
    for _ in 0..43 {
        bits.write_bit(src.read_bit().unwrap());
    }
    bits.write_bit(true);
    bits.write_bits(3, 5).unwrap();
    bits.write_bits(16, 0x1234).unwrap();
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    let frame = obu(Kind::ClosedLoopKey, bits);
    let info = Av2FrameInfo::inspect_bytes_with(
        frame.payload().clone(),
        Av2FrameContext {
            header: frame.header(),
            references: None,
            first_picture_in_tu: true,
            sequence: &sequence,
            multi_frame: None,
        },
    )
    .parsed
    .unwrap();
    assert_eq!(info.fgm_id, Some(5));
    assert_eq!(info.grain_seed, Some(0x1234));
    assert!(matches!(
        assemble(&mut a, vec![td(), sequence, frame]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingFilmGrain(5),
            ..
        })
    ));
}
