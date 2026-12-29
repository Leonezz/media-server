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
}

#[path = "open_multistream.rs"]
mod open;
