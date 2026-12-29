//! §7.4.6. The two independent streams have distinct chroma formats and
//! different output schedules. AVM 1.0.0 --num-streams=2 --rawvideo produced
//! the digests below from SVT's reordered sequence and AVM's monochrome ramp.

use super::*;
use codec_av2::decode::{ReconstructionHistory, check_unit};
use wire_codec::WireEncode;

const INPUT: &[u8] = include_bytes!("../data/avm-x-restart.obu");

#[test]
fn a_local_closed_key_keeps_the_absent_streams_native_references() {
    let units = assemble(INPUT, &[(0, INPUT.len())]);
    assert_eq!(units.len(), 6);
    let mut history = None;
    let mut original = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        assert_eq!(unit.is_closed_random_access(), index == 0);
        check_unit(unit).unwrap();
        history = Some(ReconstructionHistory::advance(history.as_ref(), unit).unwrap());
        for record in unit.obus() {
            assert_eq!(record.offset, original.len());
            original.extend(record.obu.encode_to_vec().unwrap());
        }
    }
    assert_eq!(original, INPUT);
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut decoder = Decoder::new(mode);
        let mut output = [Vec::new(), Vec::new()];
        for unit in &units {
            for (index, frame) in unit.frames().iter().enumerate() {
                let x = usize::from(frame.header().xlayer_id());
                let picture = decoder.decode_frame(unit, index).unwrap().unwrap();
                assert_eq!(
                    picture.chroma_format(),
                    [Av2ChromaFormat::Yuv420, Av2ChromaFormat::Monochrome][x]
                );
                output[x].push(grain::visible_bytes(&picture));
            }
        }
        // X0 releases its first delayed picture at the local CLK. The
        // second sequence displays its last two producers in reverse order.
        assert_eq!(output[0].len(), 5);
        assert_eq!(output[1].len(), 3);
        output[0].swap(3, 4);
        for (frames, digest) in output.iter().zip([
            "038487df30918cc2723a53ecdcad1b4462b8fb5c3238e90c752661b5965020e7",
            "955ba8195c7a1b358f7f2cdad48346d20fb6bdc72882487b64943ffeb3356a20",
        ]) {
            assert_eq!(format!("{:x}", Sha256::digest(frames.concat())), digest);
        }
    }
}

#[test]
fn a_partial_restart_never_authorizes_a_seek_across_a_missing_layer() {
    let units = assemble(INPUT, &[(0, INPUT.len())]);
    let mut decoder = Decoder::default();
    let start = ReconstructionHistory::advance(None, &units[0]).unwrap();
    for history in [None, Some(&start)] {
        assert!(matches!(
            ReconstructionHistory::advance(history, &units[3]),
            Err(DecodeError::MissingReference)
        ));
    }
    decoder.decode_frame(&units[0], 0).unwrap();
    // Cannot skip the second stream of TU 0 or continue after the error.
    for unit in [&units[1], &units[2], &units[3]] {
        assert!(matches!(
            decoder.decode_frame(unit, 0),
            Err(DecodeError::MissingReference)
        ));
    }
    for unit in &units {
        for i in 0..unit.frames().len() {
            decoder.decode_frame(unit, i).unwrap();
        }
    }
}

#[test]
fn a_later_stream_can_join_without_discarding_the_first_reference_map() {
    // Split the two CLKs, then retain X1's P and the two joint/terminal
    // units. AVM accepts these exact bytes as a two-stream input.
    let bytes = [
        &INPUT[..251],
        &INPUT[..11],
        &INPUT[251..291],
        &INPUT[523..544],
        &INPUT[795..],
    ]
    .concat();
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        "c392a066e31d1502ffbea72f3203be40e0004542325dded72fdd80706f63a85f"
    );
    let units = assemble(&bytes, &[(0, bytes.len())]);
    let mut decoder = Decoder::default();
    let mut output = [Vec::new(), Vec::new()];
    assert_eq!(units.len(), 5);
    for (index, unit) in units.iter().enumerate() {
        assert_eq!(unit.is_closed_random_access(), index == 0);
        for (i, frame) in unit.frames().iter().enumerate() {
            let picture = decoder.decode_frame(unit, i).unwrap().unwrap();
            output[usize::from(frame.header().xlayer_id())].push(grain::visible_bytes(&picture));
        }
    }
    output[0].swap(1, 2);
    for (frames, expected) in output.iter().zip([
        "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0",
        "955ba8195c7a1b358f7f2cdad48346d20fb6bdc72882487b64943ffeb3356a20",
    ]) {
        assert_eq!(format!("{:x}", Sha256::digest(frames.concat())), expected);
    }
}

// AVM 1.0.0, 128×96 monochrome lossless. MSDO changes [0, 1] to
// [1, 0] at a CLK for stream 0. Both original sequence headers are
// identical, so confusing the two histories silently changes pixels.
#[test]
fn a_renumbered_stream_keeps_its_pixels_and_original_declarations() {
    let data = include_bytes!("../data/avm-x-swap.obu");
    let units = assemble(data, &[(0, data.len())]);
    assert_eq!(units.len(), 5);
    let mut decoder = Decoder::default();
    let mut pixels = Vec::new();
    for unit in &units {
        for i in 0..unit.frames().len() {
            let picture = decoder.decode_frame(unit, i).unwrap().unwrap();
            let bytes = grain::visible_bytes(&picture);
            assert_eq!(bytes, vec![bytes[0]; 128 * 96]);
            pixels.push(bytes[0]);
        }
    }
    assert_eq!(pixels, [16, 191, 16, 191, 62, 191, 63]);
    let frame = &units[3].frames()[0];
    assert_eq!(frame.header().xlayer_id(), 0);
    assert_eq!(frame.config().sequence_offset(), 52);
    assert_eq!(frame.config().sequence().header().xlayer_id(), 1);
    assert_eq!(frame.config().content_offset(), Some(76));
}

#[test]
fn a_bridge_after_an_msdo_swap_reads_the_logical_streams_slot() {
    // §§7.3.2, 7.4.6. Replace the first P after the exchange with a
    // 64×48 bridge of slot 0, followed by a SEF. AVM 1.0.0 with
    // --num-streams=2 shows stream 1 as 191, never stream 0's 16.
    let s = include_bytes!("../data/avm-x-swap.obu");
    let data = [
        &s[..96],
        &s[119..176],
        &[0x04, 0x4c, 0x83, 0xf5, 0xf0, 0x03, 0x30, 0xc0, 0x0c],
    ]
    .concat();
    let units = assemble(&data, &[(0, data.len())]);
    let src = &units[0].frames()[1];
    let bridge = &units[2].frames()[0];
    assert_eq!((src.stream_id(), src.header().xlayer_id()), (1, 1));
    assert_eq!((bridge.stream_id(), bridge.header().xlayer_id()), (1, 0));
    assert_eq!(bridge.info().bridge_frame_ref_idx, Some(0));
    assert_eq!(units[2].frames()[1].info().frame_to_show_map_idx, Some(0));
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut decoder = Decoder::new(mode);
        for (tu, unit) in units.iter().enumerate() {
            for i in 0..unit.frames().len() {
                let picture = decoder.decode_frame(unit, i).unwrap();
                match (tu, i) {
                    (2, 0) => {
                        assert_eq!(grain::visible_bytes(&picture.unwrap()), vec![191; 64 * 48])
                    }
                    (2, 1) => assert!(picture.is_none()),
                    _ => assert!(picture.is_some()),
                }
            }
        }
    }
}

#[test]
fn repeated_declarations_use_the_stream_identity_and_keep_their_new_offsets() {
    use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError};
    let data = include_bytes!("../data/avm-x-swap.obu");
    // Stream 1 is now X=0. Repeat its sequence and the original CI from
    // X=1 (with the extension byte removed) just before its next picture.
    let insert = 176;
    let seq = &data[11..34];
    let ci = [3, 0x60, 0x60, 0x44];
    let repeated = [&data[..insert], seq, &ci, &data[insert..]].concat();
    let units = assemble(&repeated, &[(0, repeated.len())]);
    let frame = &units[3].frames()[0];
    assert_eq!(frame.stream_id(), 1);
    assert_eq!(frame.config().sequence_offset(), insert);
    assert_eq!(frame.config().content_offset(), Some(insert + seq.len()));
    let mut decoder = Decoder::default();
    let mut levels = Vec::new();
    for unit in &units {
        for i in 0..unit.frames().len() {
            let picture = decoder.decode_frame(unit, i).unwrap().unwrap();
            levels.push(grain::visible_bytes(&picture)[0]);
        }
    }
    assert_eq!(levels, [16, 191, 16, 191, 62, 191, 63]);

    // The previous X=0's CI must not be accepted as a repetition.
    let invalid = [&data[..insert], &data[34..38], &data[insert..]].concat();
    let mut parser = Av2TemporalAssembler::default();
    let mut offset = 0;
    let result = Av2ObuStream::decode_exact(invalid.as_slice())
        .unwrap()
        .obus
        .into_iter()
        .try_for_each(|obu| {
            let n = obu.encoded_len();
            parser.push(offset, obu)?;
            offset += n;
            Ok(())
        });
    assert!(
        matches!(result, Err(Av2CodecError::Assembly {
        offset, problem: Av2AssemblyError::ContentChange(0), ..
    }) if offset == insert),
        "{result:?}"
    );
}

#[test]
fn a_reused_x_id_does_not_make_a_partial_restart_seekable() {
    let data = include_bytes!("../data/avm-x-seek.obu");
    let units = assemble(data, &[(0, data.len())]);
    assert_eq!(units.len(), 5);
    assert!(units[0].is_closed_random_access());
    assert!(units[1..].iter().all(|tu| !tu.is_closed_random_access()));
    let mut decoder = Decoder::default();
    let mut pixels = Vec::new();
    for unit in &units {
        for i in 0..unit.frames().len() {
            let picture = decoder.decode_frame(unit, i).unwrap().unwrap();
            pixels.push(grain::visible_bytes(&picture)[0]);
        }
    }
    assert_eq!(pixels, [16, 191, 62, 16, 63, 16, 64]);

    // AVM 1.0.0 --rawvideo on logical stream 1 extracted at byte 48.
    // Its active X0 moves to X1. Stream 0, now using X0, has no entry.
    let partial = cut(data, 48);
    assert_eq!(partial[2].waiting_xlayers(), 1);
    assert_eq!(partial[2].frames()[0].obu_range(), 2..3);
    assert_eq!(partial[2].frames()[0].stream_id(), 1);
    let pictures = decode(&partial);
    let raw: Vec<_> = pictures.iter().flat_map(grain::visible_bytes).collect();
    assert_eq!(
        format!("{:x}", Sha256::digest(raw)),
        "791abec0e606e45366bec039297c71f3f2dfd20c16027051dd94339c0b04c172"
    );
}

#[path = "open_multistream.rs"]
mod open;

fn cut(data: &[u8], mut offset: usize) -> Vec<Av2TemporalUnit> {
    let mut assembler = Av2TemporalAssembler::for_random_access();
    let mut units = Vec::new();
    for obu in Av2ObuStream::decode_exact(&data[offset..]).unwrap().obus {
        let n = obu.encoded_len();
        units.extend(assembler.push(offset, obu).unwrap());
        offset += n;
    }
    units.extend(assembler.finish().unwrap());
    units
}

#[test]
fn a_partial_entry_preserves_unavailable_obus_and_the_running_output_schedule() {
    use codec_av2::assembly::{Av2DecodeStep as Step, Av2OutputOrder, Av2RandomAccess as Access};

    // AVM 1.0.0 --rawvideo on the independent X0 extraction:
    // INPUT[544..546] + INPUT[555..1027] + INPUT[1045..]. The unfiltered
    // cut contains a P for X1 whose references predate the cut.
    let interposed = [&INPUT[..1045], &INPUT[523..544], &INPUT[1045..]].concat();
    for data in [INPUT, &interposed] {
        let units = cut(data, 544);
        assert_eq!(units[0].decode_step(), Step::Restart);
        assert_eq!(units[0].random_access(), Access::RequiresContext);
        assert_eq!(units[1].waiting_xlayers(), 1 << 1);
        assert_eq!(units[1].obus()[2].range(), 1027..1045);
        assert_eq!(units[1].frames()[0].obu_range(), 1..2);
        let mut order = Av2OutputOrder::default();
        let mut history = None;
        let mut decoder = Decoder::new(OutputMode::Display);
        let mut pictures = Vec::new();
        let mut shown = Vec::new();
        let mut offset = 544;
        for unit in &units {
            for record in unit.obus() {
                assert_eq!(record.offset, offset);
                assert_eq!(record.obu.encode_to_vec().unwrap(), &data[record.range()]);
                offset = record.range().end;
            }
            check_unit(unit).unwrap();
            history = Some(ReconstructionHistory::advance(history.as_ref(), unit).unwrap());
            let batch = order.observe_unit(unit, |_| pictures.len());
            if unit.frames().is_empty() {
                assert_eq!(unit.waiting_xlayers(), 1 << 1);
                assert_eq!(unit.decode_step(), Step::Continue);
                assert_eq!(unit.random_access(), Access::NotSignalled);
                assert!(batch.is_none());
                continue;
            }
            let [frame] = unit.frames() else { panic!() };
            assert_eq!(frame.stream_id(), 0);
            assert_eq!(frame.config().sequence_offset(), 555);
            let batch = &batch.unwrap()[0];
            shown.extend_from_slice(&batch.before);
            if frame.output() == codec_av2::assembly::Av2Output::Immediate {
                shown.push(pictures.len());
            }
            pictures.push(decoder.decode_frame(unit, 0).unwrap().unwrap());
            shown.extend_from_slice(&batch.after);
        }
        assert_eq!(offset, data.len());
        assert_eq!(shown, [0, 2, 1]);
        assert!(order.finish().is_empty());
        pictures.swap(1, 2);
        assert_eq!(
            pixel_hash(&pictures),
            "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0"
        );
    }
}

#[test]
fn waiting_tracks_the_logical_stream_across_a_swap_and_a_later_join() {
    use codec_av2::assembly::{Av2DecodeStep as Step, Av2RandomAccess as Access};

    // Only stream 0 starts. It moves X0 -> X1, leaving X0 waiting
    // for stream 1 even though that physical ID was decoded earlier.
    let s = include_bytes!("../data/avm-x-swap.obu");
    let bytes = [&s[..52], &s[119..130], &s[176..186], &s[130..], &s[..96]].concat();
    for at in [0, 52] {
        let units = cut(&bytes, at);
        let mixed = &units[usize::from(at == 0)];
        assert_eq!(mixed.waiting_xlayers(), 1);
        assert_eq!(mixed.decode_step(), Step::Restart);
        assert_eq!(mixed.random_access(), Access::RequiresContext);
        assert_eq!(mixed.frames()[0].stream_id(), 0);
        assert_eq!(mixed.frames()[0].header().xlayer_id(), 1);
        assert_eq!(mixed.frames()[0].obu_range(), 5..6);
        assert_eq!(mixed.frames()[0].config().sequence_offset(), 73);
        assert!(units[units.len() - 3].frames().is_empty());
        assert!(units.last().unwrap().is_closed_random_access());
        let values: Vec<_> = decode(&units)
            .iter()
            .map(|p| grain::visible_bytes(p)[0])
            .collect();
        assert_eq!(values, &[16, 62, 63, 16, 191][usize::from(at != 0)..]);
    }
}

#[test]
fn a_waiting_show_existing_instruction_never_uses_another_streams_slots() {
    // AVM 1.0.0 --rawvideo on the independent X1 sub-bitstream. The
    // omitted X0 show-existing instruction refers to a pre-cut picture.
    let data = include_bytes!("../data/avm-x-sef.obu");
    let units = cut(data, 110);
    assert_eq!(units.len(), 3);
    assert_eq!(units[1].waiting_xlayers(), 1);
    assert_eq!(units[1].obus()[1].range(), 162..166);
    assert!(units[1].frames().is_empty());
    assert!(units[2].follows(&units[0].position()));
    let output = decode(&units)
        .iter()
        .flat_map(grain::visible_bytes)
        .collect::<Vec<_>>();
    assert_eq!(
        format!("{:x}", Sha256::digest(output)),
        "be2ea2cfad73fceaf9cc16841d9cc5ccf27d39c90f72f6af5fd07200ab3763df"
    );
}

#[test]
fn first_msdo_keeps_the_absent_streams_original_reference_and_reservation() {
    use codec_av2::assembly::Av2DecodeStep;
    let data = include_bytes!("../data/avm-x-closed.obu");
    // §7.1 per-X extraction, AVM 1.0.0 --rawvideo. Start one physical
    // X before the first MSDO [1, 2]. The new CLK belongs to its peer.
    for (old, peer, expected) in [
        (123..163, 163..203, [62, 191, 63, 191]),
        (163..203, 123..163, [191, 62, 63, 191]),
    ] {
        let input = [
            &data[112..114],
            &data[old],
            &data[112..123],
            &data[peer],
            &data[203..234],
        ]
        .concat();
        let units = assemble(&input, &[(0, input.len())]);
        assert_eq!(units[1].decode_step(), Av2DecodeStep::Continue);
        assert!(matches!(
            ReconstructionHistory::advance(None, &units[1]),
            Err(DecodeError::MissingReference)
        ));
        let mut decoder = Decoder::default();
        let mut actual = Vec::new();
        for unit in &units {
            for i in 0..unit.frames().len() {
                let picture = decoder.decode_frame(unit, i).unwrap().unwrap();
                let bytes = grain::visible_bytes(&picture);
                assert_eq!(bytes, vec![bytes[0]; 128 * 96]);
                actual.push(bytes[0]);
            }
        }
        assert_eq!(actual, expected);
    }
}
