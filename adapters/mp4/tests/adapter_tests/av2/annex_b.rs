//! AV2-ISOBMFF §3.4.1. Read each actual stsd extent and each media
//! sample extent, including when a TU spans several picture instructions.

#[path = "annex_b/layers.rs"]
mod layers;

use super::*;
use codec_av2::assembly::Av2RandomAccess;
use mp4_adapter::demux::Av2AnnexBExtractor;

pub(super) fn extract(bytes: &[u8]) -> Vec<Bytes> {
    let [entry] = remux::extents(bytes).try_into().unwrap();
    let mut extractor = Av2AnnexBExtractor::decode_exact(entry).unwrap();
    let mut reader = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
    let mut header = None;
    let mut output = Vec::new();
    while let Some(item) = reader.next_frame_with_source().unwrap() {
        match item.frame {
            MediaFrame::VideoConfig { .. } => header = Some(item.frame),
            MediaFrame::Video { .. } => {
                let source = item.source.unwrap();
                assert_eq!(source.description_index, 1);
                let SamplePayload::Data { span, clock } = source.payload else {
                    panic!()
                };
                let at = reader.boxes()[item.media_box.unwrap()].start + span.offset;
                let raw = &bytes[at as usize..][..span.size as usize];
                output.push(
                    extractor
                        .extract_sample(
                            header.as_ref().unwrap(),
                            at,
                            clock,
                            Bytes::copy_from_slice(raw),
                        )
                        .unwrap(),
                );
            }
            MediaFrame::Metadata { .. } => {}
            _ => panic!(),
        }
    }
    output
}

#[test]
fn both_bindings_reconstruct_the_original_three_svt_units_in_decoding_order() {
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let file = encoded(kind, fragmented, &av2_frames());
            assert_eq!(
                extract(&file),
                [&IVF[44..286], &IVF[298..530], &IVF[530..551]]
            );
        }
    }
}

const BASIC: &[u8] = &[7, 0xa0, 0x1f, 0x11, 3, 0x41, 7, 0x80];
const CANCEL_BASIC: &[u8] = &[4, 0x20, 0x28, 3, 0x80];

fn open_key() -> Bytes {
    // SVT key residual, with an independently decodable OLK frame header.
    [
        &[0xd9, 1, 0x14, 0xe8, 0x41, 8, 0x42, 0x20, 0, 0][..],
        &IVF[77..286],
    ]
    .concat()
    .into()
}

fn metadata_source() -> (Av2AnnexBExtractor, Av2TemporalAssembler) {
    let record = [&[0, 1][..], BASIC, &IVF[46..68]].concat();
    let mut body = VisualSampleEntryHeader::new(128, 96)
        .encode_to_vec()
        .unwrap();
    body.extend(encode_raw_box(FourCC::PIXI, &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80]).unwrap());
    body.extend(encode_raw_box(FourCC::COLR, b"nclx\0\x02\0\x02\0\x02\0").unwrap());
    body.extend(encode_raw_box(FourCC::AV2C, &record).unwrap());
    let entry = encode_raw_box(FourCC::AV02, &body).unwrap();
    let mut source = Av2TemporalAssembler::default();
    source
        .install_external_parameters(2, &Av2ObuStream::decode_exact(&record[2..]).unwrap().obus)
        .unwrap();
    (Av2AnnexBExtractor::decode_exact(entry).unwrap(), source)
}

fn cancelled_open_stream() -> Vec<u8> {
    let (mut extractor, mut source) = metadata_source();
    let mut cold = source.clone();
    let key = [CANCEL_BASIC, &IVF[68..286]].concat();
    let first = source
        .assemble_external_unit(100, Av2ObuStream::decode_exact(&key[..]).unwrap().obus)
        .unwrap();
    let open = open_key();
    let olk = Av2Obu::decode_exact(open.clone()).unwrap();
    let next = source
        .assemble_external_unit(400, vec![olk.clone()])
        .unwrap();
    let revived = cold.assemble_external_unit(400, vec![olk]).unwrap();
    assert_eq!(next.random_access(), Av2RandomAccess::RequiresContext);
    assert!(next.frames()[0].metadata().is_empty());
    assert_eq!(revived.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert!(!revived.frames()[0].same_metadata(&next.frames()[0]));
    assert!(!source.same_metadata_state(&cold));
    let header = configuration(&first);
    assert!(matches!(
        extractor.extract_sample(&header, 400, sample_clock(1), open.clone()),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    let first_out = extractor
        .extract_sample(&header, 100, sample_clock(0), key.clone().into())
        .unwrap();
    assert_eq!(
        first_out,
        [&IVF[44..46], BASIC, &IVF[46..68], &key].concat()
    );
    assert!(
        extractor
            .extract_sample(&configuration(&gray()), 400, sample_clock(1), open.clone())
            .is_err()
    );
    // A physical inline copy that revives the cancelled value is not
    // optional under §3.3.2. The failed attempt cannot advance the bank.
    let revived = [BASIC, &IVF[46..68], &open].concat();
    assert!(matches!(
        extractor.extract_sample(&header, 400, sample_clock(1), revived.into()),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    let next_out = extractor
        .extract_sample(&header, 400, sample_clock(1), open.clone())
        .unwrap();
    assert_eq!(next_out, [&IVF[44..68], &open[..]].concat());
    let mut projected = Av2TemporalAssembler::default();
    let mut offset = 0;
    for (encoded, expected) in [(&first_out, &first), (&next_out, &next)] {
        for obu in Av2ObuStream::decode_exact(encoded.clone()).unwrap().obus {
            let len = obu.encoded_len();
            assert!(projected.push(offset, obu).unwrap().is_none());
            offset += len;
        }
        let actual = projected.finish().unwrap().unwrap();
        assert!(actual.frames()[0].same_metadata(&expected.frames()[0]));
        if expected.random_access() == Av2RandomAccess::RequiresContext {
            assert_eq!(actual.random_access(), Av2RandomAccess::OpenOrSwitch);
        }
    }
    assert!(source.same_metadata_state(&projected));
    // A genuine new CVS must receive the external declaration again.
    let restarted = extractor
        .extract_sample(
            &header,
            700,
            sample_clock(2),
            Bytes::from_static(&IVF[68..286]),
        )
        .unwrap();
    assert_eq!(restarted, [&IVF[44..46], BASIC, &IVF[46..286]].concat());
    [first_out, next_out].concat()
}

#[test]
fn an_open_key_does_not_revive_cancelled_external_basic_metadata() {
    cancelled_open_stream();
}

#[test]
fn an_open_key_still_depends_on_an_in_band_replacement() {
    const LOCAL: &[u8] = &[6, 0x20, 0x21, 3, 0x41, 9, 0x80];
    let (mut extractor, mut source) = metadata_source();
    let key = [LOCAL, &IVF[68..286]].concat();
    let first = source
        .assemble_external_unit(100, Av2ObuStream::decode_exact(&key[..]).unwrap().obus)
        .unwrap();
    let open = open_key();
    let next = source
        .assemble_external_unit(400, vec![Av2Obu::decode_exact(open.clone()).unwrap()])
        .unwrap();
    assert_eq!(next.random_access(), Av2RandomAccess::RequiresContext);
    assert_eq!(
        next.frames()[0].metadata()[0]
            .obu()
            .encode_to_vec()
            .unwrap(),
        LOCAL
    );
    let header = configuration(&first);
    let key_out = extractor
        .extract_sample(&header, 100, sample_clock(0), key.into())
        .unwrap();
    let open_out = extractor
        .extract_sample(&header, 400, sample_clock(1), open.clone())
        .unwrap();
    assert_eq!(open_out, [&IVF[44..68], &open[..]].concat());
    let mut projected = Av2TemporalAssembler::default();
    let mut offset = 0;
    for obu in Av2ObuStream::decode_exact([key_out, open_out].concat().as_slice())
        .unwrap()
        .obus
    {
        let length = obu.encoded_len();
        projected.push(offset, obu).unwrap();
        offset += length;
    }
    let emitted = projected.finish().unwrap().unwrap();
    assert_eq!(emitted.random_access(), Av2RandomAccess::RequiresContext);
    assert!(emitted.frames()[0].same_metadata(&next.frames()[0]));
    assert!(source.same_metadata_state(&projected));
}

#[test]
fn an_open_key_with_uncancelled_external_metadata_keeps_its_cold_start_value() {
    let (mut extractor, mut source) = metadata_source();
    let first = source
        .assemble_external_unit(100, vec![Av2Obu::decode_exact(&IVF[68..286]).unwrap()])
        .unwrap();
    let open = open_key();
    let next = source
        .assemble_external_unit(400, vec![Av2Obu::decode_exact(open.clone()).unwrap()])
        .unwrap();
    assert_eq!(next.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert_eq!(next.frames()[0].metadata().len(), 1);
    let header = configuration(&first);
    extractor
        .extract_sample(
            &header,
            100,
            sample_clock(0),
            Bytes::from_static(&IVF[68..286]),
        )
        .unwrap();
    let out = extractor
        .extract_sample(&header, 400, sample_clock(1), open.clone())
        .unwrap();
    assert_eq!(out, [&IVF[44..46], BASIC, &IVF[46..68], &open[..]].concat());
}

#[test]
fn a_sample_keeps_every_hidden_picture_and_tile_continuation() {
    // Independent AVM 1.0.0 key with hidden reconstruction and overlay,
    // two tile groups in separate OBUs, and an SVT 10-bit closed key.
    let overlay = include_bytes!("../../../../../codec/av2/tests/data/avm-overlay.ivf");
    let tiles = include_bytes!("../../../../../codec/av2/tests/data/avm-tile-groups.ivf");
    let ten = include_bytes!("../../../../../codec/av2/tests/data/ten-bit.ivf");
    for (raw, frames, continuations) in [
        (&overlay[44..343], 2, 0),
        (&tiles[44..2422], 1, 1),
        (&ten[44..324], 1, 0),
    ] {
        let VideoFrameUnit::Av2 { unit } =
            codec_common::video::reader::parse_to_nal_units(raw, VideoCodecCommon::AV2, None)
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(unit.frames().len(), frames);
        assert_eq!(unit.frames()[0].continuations().len(), continuations);
        let input = [configuration(&unit), video(*unit, 0, 0)];
        for kind in [Av02, Au02] {
            assert_eq!(extract(&encoded(kind, false, &input)), [raw]);
        }
    }
}

#[test]
fn inline_copy_uses_the_configuration_leb128_but_frame_lengths_are_physical() {
    let sequence = [&[0x95, 0][..], &IVF[47..68]].concat();
    let picture = [&[0xd8, 0x81, 0][..], &IVF[70..286]].concat();
    for kind in [Av02, Au02] {
        let mut extractor = Av2AnnexBExtractor::decode_exact(remux::source(kind, false)).unwrap();
        let header = &av2_frames()[0];
        let inline = if kind == Av02 {
            &IVF[46..68]
        } else {
            &sequence
        };
        let payload = [inline, &picture].concat();
        let unit = extractor
            .extract_sample(header, 46, sample_clock(0), payload.into())
            .unwrap();
        assert_eq!(unit, [&IVF[44..46], &sequence, &picture].concat());
        assert_eq!(Av2ObuStream::decode_exact(unit).unwrap().obus.len(), 3);
    }
}

fn with_properties(kind: Av2SampleEntryKind) -> Vec<u8> {
    let key = content::interpreted(&[0x38, 0x56, 0xc3, 0x90]);
    let frames = [configuration(&key), video(key, 0, 0)];
    encoded(kind, false, &frames)
}

#[test]
fn nclx_pixi_and_pasp_become_a_real_ci_between_sequence_and_frame() {
    for kind in [Av02, Au02] {
        let units = extract(&with_properties(kind));
        let raw = &units[0];
        let records = Av2ObuStream::decode_exact(raw.clone()).unwrap();
        let [td, sh, ci, frame] = records.obus.as_slice() else {
            panic!()
        };
        assert_eq!(td.header().obu_type, Av2ObuType::TemporalDelimiter);
        assert_eq!(sh.encode_to_vec().unwrap(), &IVF[46..68]);
        assert_eq!(frame.encode_to_vec().unwrap(), &IVF[68..286]);
        let value = ci.content_interpretation().unwrap();
        assert_eq!(
            value.color(),
            Some(codec_av2::content::Av2Color::try_new(9, 16, 9, true).unwrap())
        );
        assert_eq!(value.aspect_ratio.unwrap().ratio(), Some((4, 3)));
        assert_eq!(
            value
                .chroma_positions
                .unwrap()
                .ci_chroma_sample_position_top,
            codec_av2::content::Av2ChromaPosition::TopLeft
        );
        assert!(value.timing_info.is_none());
    }
}

#[test]
fn redundant_hdr_boxes_require_matching_active_metadata_even_after_a_cancellation() {
    const CLL: &[u8] = &[8, 0x20, 0xa1, 1, 3, 0x80, 0, 10, 0x80];
    const MDCV: &[u8] = &[
        28, 0x20, 0xa1, 2, 0, 5, 0, 6, 0, 7, 0, 8, 0, 9, 0, 10, 0, 11, 0, 12, 0, 0x98, 0x96, 0x80,
        0, 0, 0, 1, 0x80,
    ];
    const CANCEL: &[u8] = &[4, 0x20, 0x28, 1, 0x80];
    let mut entry = remux::source(Au02, false).to_vec();
    entry.extend(encode_raw_box(FourCC::CLLI, &CLL[4..8]).unwrap());
    entry.extend(encode_raw_box(FourCC::MDCV, &MDCV[4..28]).unwrap());
    let size = entry.len() as u64;
    entry[8..16].copy_from_slice(&size.to_be_bytes());
    let mut extractor = Av2AnnexBExtractor::decode_exact(entry.into()).unwrap();
    let header = &av2_frames()[0];
    for (cll, mdcv, name) in [(&[][..], MDCV, "clli"), (CLL, &[][..], "mdcv")] {
        let key = [&IVF[46..286], cll, mdcv].concat();
        assert!(matches!(
            extractor.extract_sample(header, 46, sample_clock(0), key.into()),
            Err(Mp4AdapterError::UnsupportedCodec(reason)) if reason.contains(name)
        ));
    }
    let key = [&IVF[46..286], CLL, MDCV].concat();
    let mut changed = key.clone();
    let last = changed.len() - 2;
    changed[last] ^= 1;
    assert!(matches!(
        extractor.extract_sample(header, 46, sample_clock(0), changed.into()),
        Err(Mp4AdapterError::UnsupportedCodec(reason)) if reason.contains("mdcv")
    ));
    let first = extractor
        .extract_sample(header, 46, sample_clock(0), key.into())
        .unwrap();
    assert_eq!(first, [&IVF[44..286], CLL, MDCV].concat());
    let cancelled = [CANCEL, &IVF[300..530]].concat();
    assert!(matches!(
        extractor.extract_sample(header, 400, sample_clock(1), cancelled.into()),
        Err(Mp4AdapterError::UnsupportedCodec(reason)) if reason.contains("clli")
    ));
    assert_eq!(
        extractor
            .extract_sample(
                header,
                400,
                sample_clock(1),
                Bytes::from_static(&IVF[300..530])
            )
            .unwrap(),
        &IVF[298..530]
    );
}

#[test]
fn unsupported_and_corrupt_entry_bytes_are_rejected_before_any_samples() {
    for kind in [Av02, Au02] {
        assert!(matches!(
            Av2AnnexBExtractor::decode_exact(remux::source(kind, true)),
            Err(Mp4AdapterError::UnsupportedCodec(reason)) if reason.contains("ICC")
        ));
        let bytes = remux::source(kind, false);
        let mut invalid = bytes.to_vec();
        invalid[22..24].fill(0); // 16-byte header, six reserved bytes
        assert!(matches!(
            Av2AnnexBExtractor::decode_exact(invalid.into()),
            Err(Mp4AdapterError::InvalidSampleTable(reason)) if reason.contains("reference")
        ));
        let mut encrypted = bytes.to_vec();
        encrypted[4..8].copy_from_slice(b"encv");
        assert!(Av2AnnexBExtractor::decode_exact(encrypted.into()).is_err());
        assert!(Av2AnnexBExtractor::decode_exact(bytes.slice(..bytes.len() - 1)).is_err());
        assert!(Av2AnnexBExtractor::decode_exact([bytes.as_ref(), &[0]].concat().into()).is_err());
    }
}

#[test]
fn delimiter_and_external_bank_are_charged_before_an_elementary_unit_is_committed() {
    let mut extractor = Av2AnnexBExtractor::decode_exact(remux::source(Av02, false)).unwrap();
    let header = &av2_frames()[0];
    // Header-only reserved OBUs are legal. The physical sample is one
    // below the limit, but both the delimiter and av2C consume an OBU.
    let mut sample = [1, 0].repeat(Av2TemporalAssembler::MAX_UNIT_OBUS - 2);
    sample.extend_from_slice(&IVF[68..286]);
    let sample = Bytes::from(sample);
    let error = extractor
        .extract_sample(header, 64, sample_clock(0), sample.clone())
        .unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<Av2CodecError>(&error),
        Some(Av2CodecError::Assembly {
            problem: Av2AssemblyError::UnitLimit,
            ..
        })
    ));
    let retry = sample.slice(2..);
    let accepted = extractor
        .extract_sample(header, 66, sample_clock(0), retry.clone())
        .unwrap();
    assert!(accepted.ends_with(&retry));
    assert_eq!(
        Av2ObuStream::decode_exact(accepted).unwrap().obus.len(),
        Av2TemporalAssembler::MAX_UNIT_OBUS
    );
}

#[test]
fn missing_history_and_failed_samples_never_advance_either_assembler() {
    for (kind, start) in [(Av02, 68), (Au02, 46)] {
        let file = encoded(kind, false, &av2_frames());
        let mut extractor =
            Av2AnnexBExtractor::decode_exact(remux::extents(&file).remove(0)).unwrap();
        let mut reader = Mp4Demuxer::open(Cursor::new(file), Default::default()).unwrap();
        reader.next_frame().unwrap().unwrap();
        let header = reader.next_frame().unwrap().unwrap();
        let key = Bytes::from_static(&IVF[start..286]);
        let delta = Bytes::from_static(&IVF[300..530]);
        assert!(
            extractor
                .extract_sample(&header, 300, sample_clock(1), delta.clone())
                .is_err()
        );
        if kind == Au02 {
            assert!(
                extractor
                    .extract_sample(
                        &header,
                        68,
                        sample_clock(0),
                        Bytes::from_static(&IVF[68..286])
                    )
                    .is_err()
            );
        }
        assert!(
            extractor
                .extract_sample(&configuration(&gray()), 46, sample_clock(0), key.clone())
                .is_err()
        );
        assert!(
            extractor
                .extract_sample(&header, u64::MAX, sample_clock(0), key.clone())
                .is_err()
        );
        assert!(
            extractor
                .extract_sample(
                    &header,
                    44,
                    sample_clock(0),
                    Bytes::from_static(&IVF[44..286])
                )
                .is_err()
        );
        assert_eq!(
            extractor
                .extract_sample(&header, start as u64, sample_clock(0), key)
                .unwrap(),
            &IVF[44..286]
        );
        assert!(
            extractor
                .extract_sample(
                    &header,
                    300,
                    sample_clock(1),
                    delta.slice(..delta.len() - 1)
                )
                .is_err()
        );
        // A late configuration mismatch follows a successful parse. A
        // retry must still see the exact references from the closed key.
        assert!(
            extractor
                .extract_sample(&configuration(&gray()), 300, sample_clock(1), delta.clone())
                .is_err()
        );
        assert_eq!(
            extractor
                .extract_sample(&header, 300, sample_clock(1), delta)
                .unwrap(),
            &IVF[298..530]
        );
        assert_eq!(
            extractor
                .extract_sample(
                    &header,
                    532,
                    sample_clock(2),
                    Bytes::from_static(&IVF[532..551])
                )
                .unwrap(),
            &IVF[530..551]
        );
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn avm_decodes_reconstructed_samples_and_the_original_ivf_to_identical_pixels() {
    use std::{
        fs::{OpenOptions, remove_file},
        io::{Seek, Write},
        process::Command,
    };

    fn decode(bytes: &[u8]) -> Vec<u8> {
        // AVM seeks while probing. Keep the input private to this test
        // and remove it before checking the decoder's exit status.
        let path = std::env::temp_dir().join(format!("yams-av2-{:016x}", rand::random::<u64>()));
        let mut source = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        source.write_all(bytes).unwrap();
        source.rewind().unwrap();
        let output = Command::new("avmdec")
            .args([
                "--i420",
                "--threads=1",
                "--output-bit-depth=8",
                "-o",
                "-",
                "-",
            ])
            .stdin(source)
            .output();
        remove_file(path).unwrap();
        let output = output.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    let original = decode(IVF);
    assert!(decode(&extract(&content::changing_ops_movie(None)).concat()) == original);
    let picture = 128 * 96 * 3 / 2;
    assert_eq!(original.len(), 3 * picture);
    let restarted = decode(&cancelled_open_stream());
    assert_eq!(restarted.len(), 2 * picture);
    assert!(restarted[..picture] == original[..picture]);
    assert!(restarted[picture..] == original[..picture]);
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let file = encoded(kind, fragmented, &av2_frames());
            assert!(decode(&extract(&file).concat()) == original);
        }
        assert!(decode(&extract(&with_properties(kind)).concat()) == original[..picture]);
    }
}
