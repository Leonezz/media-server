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
