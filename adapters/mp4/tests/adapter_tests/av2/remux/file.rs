//! Verbatim file samples can contain multiple decoder configurations.
//! The same staged validation is used for preflight and the physical copy.
use super::*;
use mp4_adapter::{
    demux::Av2AnnexBExtractor,
    mux::{Av2FileRemuxEntry, Av2FileValidator, Av2RemuxClock},
};

const TIP: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
const SCALED: &[u8] =
    include_bytes!("../../../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
const X: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-restart.obu");
const SEF: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-sef.obu");
const AU2C: &[u8] = &[7, 255];
const COLOUR: &[u8] = &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80];

fn declaration(
    kind: Av2SampleEntryKind,
    config: &[u8],
    size: (u16, u16),
    pixels: Option<&[u8]>,
) -> Bytes {
    let mut body = VisualSampleEntryHeader::new(size.0, size.1)
        .encode_to_vec()
        .unwrap();
    if let Some(pixi) = pixels {
        body.extend(encode_raw_box(FourCC::PIXI, pixi).unwrap());
        body.extend(encode_raw_box(FourCC::COLR, b"nclx\0\x02\0\x02\0\x02\0").unwrap());
    }
    let tag = match kind {
        Av02 => FourCC::AV2C,
        Au02 => FourCC::AU2C,
    };
    body.extend(encode_raw_box(tag, config).unwrap());
    encode_raw_box(kind.fourcc(), &body).unwrap()
}

fn sample(payload: &[u8], i: u64, is_sync: bool) -> RemuxSample {
    RemuxSample {
        sap_groups: None,
        visual_groups: None,
        payload: Bytes::copy_from_slice(payload),
        clock: sample_clock(i),
        dts_ns: STEP * i,
        pts_ns: STEP * i,
        is_sync,
        presentation: None,
    }
}

fn media(bytes: &[u8]) -> Bytes {
    extract_top_level_boxes(bytes)
        .into_iter()
        .find(|(t, _)| *t == FourCC::MDAT)
        .unwrap()
        .1
}

fn roundtrip(bytes: Bytes, stream: &[u8], spans: &[usize], external: usize) {
    let entry = Av2FileRemuxEntry::decode_exact(bytes.clone(), 7).unwrap();
    assert_eq!(entry, entry.clone());
    let mut validator = Av2FileValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut baseline = Av2TemporalAssembler::default();
    let mut payloads = Vec::new();
    for (i, span) in spans.windows(2).enumerate() {
        let mut start = span[0] + 2;
        let obus = Av2ObuStream::decode_exact(&stream[start..span[1]])
            .unwrap()
            .obus;
        let unit = baseline.assemble_external_unit(start, obus).unwrap();
        if i == 0 {
            start += external;
        }
        let payload = &stream[start..span[1]];
        let selected = sample(payload, i as u64, unit.is_closed_random_access());
        validator
            .validate(&entry, None, start as u64, &selected)
            .unwrap();
        mux.write_av2_file_sample(&entry, None, start as u64, selected)
            .unwrap();
        payloads.push(payload);
    }
    validator.finish().unwrap();
    assert_eq!(mux.finish().unwrap().video_frames as usize, payloads.len());
    let file = out.into_inner();
    let (ftyp, movie) = init(&file);
    assert!(ftyp.has_compatible_brand(FourCC::AV02));
    assert_eq!(movie.tracks.len(), 1);
    assert_eq!(extents(&file), std::slice::from_ref(&bytes));
    let mdat = media(&file);
    assert_eq!(mdat, payloads.concat());
    let mut extractor = Av2AnnexBExtractor::decode_exact(bytes).unwrap();
    let mut offset = 0;
    for (i, span) in spans.windows(2).enumerate() {
        let end = offset + payloads[i].len();
        let recovered = extractor
            .extract_file_sample(
                offset as u64,
                sample_clock(i as u64),
                mdat.slice(offset..end),
            )
            .unwrap();
        assert_eq!(recovered, &stream[span[0]..span[1]]);
        offset = end;
    }
}

#[test]
fn coincident_temporal_points_require_a_single_instant_even_with_zero_ctts() {
    let config = [&[0, 2][..], &TIP[2..42]].concat();
    let second = |tick| {
        [
            &[5, 0x20, 0x22, 9, 2, 0x80][..],
            &TIP[88..100],
            &[6, 0xa0, 0x20, 0x22, 9, tick, 0x80],
            &TIP[100..113],
        ]
        .concat()
    };
    let bad = second(3);
    let ok = second(2);
    for (bytes, start) in [
        (declaration(Av02, &config, (64, 64), Some(COLOUR)), 42),
        (declaration(Au02, AU2C, (64, 64), None), 2),
    ] {
        let entry = Av2FileRemuxEntry::decode_exact(bytes.clone(), 7).unwrap();
        let mut validator = Av2FileValidator::default();
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        let mut extractor = Av2AnnexBExtractor::decode_exact(bytes).unwrap();
        let first = &TIP[start..86];
        for (i, at, payload, fail) in [
            (0, start, first, false),
            (1, 88, &bad[..], true),
            (1, 88, &ok[..], false),
        ] {
            let selected = sample(payload, i, i == 0);
            let checked = validator.validate(&entry, None, at as u64, &selected);
            let input =
                extractor.extract_file_sample(at as u64, selected.clock, selected.payload.clone());
            let written = mux.write_av2_file_sample(&entry, None, at as u64, selected);
            if fail {
                for err in [checked.err(), input.err(), written.err()] {
                    assert!(
                        matches!(
                            err,
                            Some(Mp4AdapterError::Av2TemporalPointConflict { offset: 111 })
                        ),
                        "{err:?}"
                    );
                }
            } else {
                checked.unwrap();
                input.unwrap();
                written.unwrap();
            }
        }
        validator.finish().unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 2);
        assert_eq!(media(&out.into_inner()), [first, &ok].concat());
    }
}

#[test]
fn copy_all_embedded_and_extended_layers_with_original_description_and_samples() {
    let config = [&[0, 2][..], &TIP[2..42]].concat();
    roundtrip(
        declaration(Av02, &config, (64, 64), Some(COLOUR)),
        TIP,
        &[0, 86, 113, 130],
        40,
    );
    for (stream, spans) in [
        (TIP, &[0, 86, 113, 130][..]),
        (SCALED, &[0, 168, 278, 402]),
        (X, &[0, 291, 523, 544, 795, 1045, 1066]),
        (SEF, &[0, 87, 110, 160, 166, 186]),
    ] {
        roundtrip(declaration(Au02, AU2C, (128, 96), None), stream, spans, 0);
    }
}

#[test]
fn av02_multi_x_can_be_copied_without_reordering_its_external_obus() {
    let config = [&[0, 2][..], &X[2..33], &X[251..276]].concat();
    let bytes = declaration(Av02, &config, (128, 96), Some(COLOUR));
    let entry = Av2FileRemuxEntry::decode_exact(bytes.clone(), 3).unwrap();
    assert!(Av2RemuxEntry::decode_exact(bytes.clone(), 3).is_err());
    assert!(Av2AnnexBExtractor::decode_exact(bytes.clone()).is_err());
    let key = [&X[33..251], &X[276..291]].concat();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_av2_file_sample(&entry, None, 901, sample(&key, 0, true))
        .unwrap();
    mux.finish().unwrap();
    assert_eq!(extents(out.get_ref()), [bytes]);
    assert_eq!(media(out.get_ref()), key);
}

#[test]
fn changed_slots_start_cleanly_and_failed_switches_never_take_the_old_decoder() {
    let bytes = declaration(Au02, AU2C, (64, 64), None);
    let first = Av2FileRemuxEntry::decode_exact(bytes.clone(), 9).unwrap();
    let second = Av2FileRemuxEntry::decode_exact(bytes.clone(), 3).unwrap();
    let replaced =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (65, 64), None), 9).unwrap();
    let key = &TIP[2..86];
    let inter = &TIP[88..113];
    let mut validator = Av2FileValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut accept = |entry, offset, sample: RemuxSample, valid| {
        let preflight = validator.validate(entry, None, offset, &sample);
        let written = mux.write_av2_file_sample(entry, None, offset, sample);
        assert_eq!(preflight.is_ok(), valid, "{preflight:?}");
        assert_eq!(written.is_ok(), valid, "{written:?}");
    };
    accept(&first, 900, sample(inter, 0, false), false);
    accept(&first, 900, sample(key, 0, false), false);
    accept(&first, u64::MAX, sample(key, 0, true), false);
    accept(&first, 900, sample(key, 0, true), true);
    accept(&second, 1000, sample(inter, 1, false), false);
    accept(&replaced, 1000, sample(key, 1, true), false);
    accept(&first, 1000, sample(inter, 1, false), true);
    accept(&second, 1100, sample(key, 2, true), true);
    accept(&first, 1200, sample(inter, 3, false), false);
    accept(&replaced, 1200, sample(key, 3, true), false);
    accept(&first, 1200, sample(key, 3, true), true);
    validator.finish().unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 4);
    assert_eq!(extents(out.get_ref()), [bytes.clone(), bytes]);
    assert_eq!(media(out.get_ref()), [key, inter, key, key].concat());
    let movie = init(out.get_ref()).1;
    let table = &movie.tracks[0].mdia.minf.stbl;
    assert_eq!(
        table
            .stsc
            .entries
            .iter()
            .map(|r| (r.first_chunk.get(), r.sample_description_index.get()))
            .collect::<Vec<_>>(),
        [(1, 1), (3, 2), (4, 1)]
    );
    assert_eq!(table.stts.entries.len(), 1);
    assert_eq!(table.stts.entries[0].sample_delta, 3600);
    assert_eq!(
        table
            .stss
            .as_ref()
            .unwrap()
            .sample_numbers
            .iter()
            .map(|n| n.get())
            .collect::<Vec<_>>(),
        [1, 3, 4]
    );
}

fn key_at_x(x: u8) -> (MediaFrame, Vec<u8>) {
    let bytes = super::super::parameters::at_x(&IVF[46..286], x);
    let unit = Av2TemporalAssembler::default()
        .assemble_external_unit(
            46,
            Av2ObuStream::decode_exact(bytes.as_slice()).unwrap().obus,
        )
        .unwrap();
    (configuration(&unit), bytes)
}

#[test]
fn a_transport_projection_keeps_one_x_across_file_description_changes() {
    let bytes = declaration(Au02, AU2C, (128, 96), None);
    let first = Av2FileRemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
    let second = Av2FileRemuxEntry::decode_exact(bytes.clone(), 2).unwrap();
    let (c5, x5) = key_at_x(5);
    let (c6, x6) = key_at_x(6);
    let mut validator = Av2FileValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut submit = |entry, config, i, payload: &[u8], sync| {
        let sample = sample(payload, i, sync);
        let offset = 46 + 300 * i;
        let preflight = validator.validate(entry, config, offset, &sample);
        let write = mux.write_av2_file_sample(entry, config, offset, sample);
        assert_eq!(
            preflight.is_ok(),
            write.is_ok(),
            "{preflight:?} / {write:?}"
        );
        preflight
    };
    // No direct properties bind X. A rejected candidate does not do so either.
    assert!(matches!(
        submit(&first, Some(&c6), 0, &x6, false),
        Err(Mp4AdapterError::Av2SyncMismatch)
    ));
    submit(&first, Some(&c5), 0, &x5, true).unwrap();
    let frames = av2_frames();
    for entry in [&first, &second] {
        for (header, key) in [(&c6, x6.as_slice()), (&frames[0], &IVF[46..286])] {
            assert!(matches!(
                submit(entry, Some(header), 1, key, true),
                Err(Mp4AdapterError::VideoConfigurationChanged)
            ));
        }
    }
    submit(&first, Some(&c5), 1, &x5, true).unwrap();
    // A file-only sample freezes the slot's projection. A fresh slot may
    // restart the decoder, but it still belongs to this transport track.
    submit(&first, None, 2, &x5, true).unwrap();
    assert!(matches!(
        submit(&first, Some(&c5), 3, &x5, true),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    assert!(matches!(
        submit(&second, Some(&c6), 3, &x6, true),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    submit(&second, Some(&c5), 3, &x5, true).unwrap();
    validator.finish().unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 4);
    assert_eq!(media(out.get_ref()), x5.repeat(4));
    assert_eq!(extents(out.get_ref()), [bytes.clone(), bytes]);
}

#[test]
fn a_verbatim_file_track_does_not_require_a_single_transport_x() {
    let bytes = declaration(Au02, AU2C, (128, 96), None);
    let first = Av2FileRemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
    let next = Av2FileRemuxEntry::decode_exact(bytes, 2).unwrap();
    let (_, x5) = key_at_x(5);
    let (c6, x6) = key_at_x(6);
    for (entry, header) in [(&first, None), (&next, None), (&next, Some(&c6))] {
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        mux.write_av2_file_sample(&first, None, 46, sample(&x5, 0, true))
            .unwrap();
        mux.write_av2_file_sample(entry, header, 346, sample(&x6, 1, true))
            .unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 2);
        assert_eq!(media(out.get_ref()), [&x5[..], &x6[..]].concat());
    }
}

#[test]
fn typed_evidence_is_checked_and_cannot_replace_a_file_only_history() {
    let bytes = source(Au02, false);
    let entry = Av2FileRemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
    let next = Av2FileRemuxEntry::decode_exact(bytes.clone(), 2).unwrap();
    let standard = Av2RemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
    let frames = av2_frames();
    let header = &frames[0];
    entry.validate_config(header).unwrap();
    assert!(entry.validate_config(&frames[1]).is_err());
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let key = &IVF[46..286];
    assert!(
        mux.write_av2_file_sample(&entry, Some(header), 20, sample(&X[2..291], 0, true))
            .is_err()
    );
    mux.write_av2_file_sample(&entry, Some(header), 46, raw(key, 0, true))
        .unwrap();
    assert!(mux.write_av2_remux_config(&standard, header).is_err());
    assert!(mux.write_frame(header).is_err());
    assert!(
        mux.write_sample(header, raw(&IVF[300..530], 1, false))
            .is_err()
    );
    mux.write_av2_file_sample(&entry, None, 300, raw(&IVF[300..530], 1, false))
        .unwrap();
    assert!(
        mux.write_av2_file_sample(&entry, Some(header), 532, raw(&IVF[532..551], 2, false))
            .is_err()
    );
    mux.write_av2_file_sample(&entry, None, 532, raw(&IVF[532..551], 2, false))
        .unwrap();
    mux.write_av2_file_sample(&next, Some(header), 601, sample(key, 3, true))
        .unwrap();
    mux.finish().unwrap();
    assert_eq!(extents(out.get_ref()), [bytes.clone(), bytes]);
    assert_eq!(
        media(out.get_ref()),
        [key, &IVF[300..530], &IVF[532..551], key].concat()
    );
    let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
    mux.write_av2_remux_config(&standard, header).unwrap();
    assert!(
        mux.write_av2_file_sample(&entry, None, 46, raw(key, 0, true))
            .is_err()
    );
    mux.write_sample(header, raw(key, 0, true)).unwrap();
    mux.finish().unwrap();
}

#[test]
fn check_direct_pixels_dimensions_and_unselected_alpha_declarations() {
    const ALPHA: &[u8] = &[
        13, 0x40, 4, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, 0, 0x1c, 0x40,
    ];
    let mut other = TIP[2..8].to_vec();
    other[2] = 8; // Local record 2, no embedded-layer map.
    let mut sequence = TIP[17..42].to_vec();
    sequence[4] = 0x40; // seq_lcr_id = 2.
    // seq_header_id = uvlc(1), leaving the original picture syntax intact.
    for i in (3..sequence.len()).rev() {
        sequence[i] = (sequence[i] >> 2) | (sequence[i - 1] << 6);
    }
    sequence[2] = 0x42;
    for headers in [
        [&[0, 2][..], ALPHA, &TIP[8..42]].concat(),
        [&[0, 4][..], ALPHA, &other, &TIP[8..42], &sequence].concat(),
        [
            &[0, 4][..],
            ALPHA,
            &other,
            &TIP[8..17],
            &sequence,
            &TIP[17..42],
        ]
        .concat(),
    ] {
        let wire = declaration(Av02, &headers, (64, 64), Some(COLOUR));
        let error = Av2FileRemuxEntry::decode_exact(wire, 1).unwrap_err();
        assert!(
            matches!(&error, Mp4AdapterError::UnsupportedCodec(reason) if reason.contains("embedded alpha")),
            "{error:?}"
        );
    }
    let mut unused = ALPHA.to_vec();
    unused[2] = 8;
    let bank = [&[0, 3][..], &unused, &TIP[2..42]].concat();
    let bytes = declaration(Av02, &bank, (64, 64), Some(COLOUR));
    Av2FileRemuxEntry::decode_exact(bytes, 1).unwrap();

    let mut bad_depth = COLOUR.to_vec();
    bad_depth[5..8].fill(10);
    let mut preflight = Av2FileValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let alpha = [ALPHA, &TIP[8..86]].concat();
    for (width, pixels, valid) in [
        (63, COLOUR, false),
        (64, &bad_depth[..], false),
        (64, COLOUR, true),
    ] {
        let bytes = declaration(Au02, AU2C, (width, 64), Some(pixels));
        let entry = Av2FileRemuxEntry::decode_exact(bytes, 1).unwrap();
        let key = sample(&alpha, 0, true);
        let result = preflight.validate(&entry, None, 10, &key);
        assert_eq!(result.is_ok(), valid, "{result:?}");
        assert_eq!(
            mux.write_av2_file_sample(&entry, None, 10, key).is_ok(),
            valid
        );
    }
    preflight.finish().unwrap();
    mux.finish().unwrap();
    assert_eq!(media(out.get_ref()), alpha);
}

#[test]
fn file_clock_keeps_source_and_output_checks_transactional() {
    use wire_codec::WireInspect;
    // Make the common mode monotonic on both extended streams.
    let mut key = Vec::new();
    for obu in Av2ObuStream::decode_exact(&X[2..291]).unwrap().obus {
        let mut bytes = obu.encode_to_vec().unwrap();
        if obu.sequence_header().is_some() {
            let trace = Av2Obu::inspect_slice(&bytes);
            let flag = trace
                .tree
                .nodes
                .iter()
                .find(|n| n.name() == "monotonic_output_order_flag")
                .unwrap();
            let bit = flag.span.start.to_wire_bits() as usize;
            bytes[bit / 8] |= 1 << (7 - bit % 8);
        }
        key.extend(bytes);
    }
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (128, 96), None), 1).unwrap();
    let mut validator = Av2FileValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    for (ticks, nanos) in [(1, 0), (0, 1), (-1, 0), (i64::from(i32::MIN), 0)] {
        let mut candidate = sample(&key, 0, true);
        candidate.clock.composition_offset = ticks;
        candidate.pts_ns = nanos;
        assert!(validator.validate(&entry, None, 70, &candidate).is_err());
        assert!(
            mux.write_av2_file_sample(&entry, None, 70, candidate)
                .is_err()
        );
    }
    let first = sample(&key, 0, true);
    validator.validate(&entry, None, 70, &first).unwrap();
    mux.write_av2_file_sample(&entry, None, 70, first).unwrap();
    for invalid in [
        SampleClock {
            duration: 0,
            ..sample_clock(1)
        },
        SampleClock {
            dts: 41,
            ..sample_clock(1)
        },
        SampleClock {
            timescale: NonZeroU32::MIN,
            ..sample_clock(1)
        },
        SampleClock {
            dts: u64::MAX,
            ..sample_clock(1)
        },
    ] {
        let candidate = RemuxSample {
            clock: invalid,
            ..sample(&key, 1, true)
        };
        assert!(validator.validate(&entry, None, 420, &candidate).is_err());
        assert!(
            mux.write_av2_file_sample(&entry, None, 420, candidate)
                .is_err()
        );
    }
    let second = sample(&key, 1, true);
    validator.validate(&entry, None, 420, &second).unwrap();
    mux.write_av2_file_sample(&entry, None, 420, second)
        .unwrap();
    validator.finish().unwrap();
    mux.finish().unwrap();
    assert_eq!(
        media(out.get_ref()),
        [key.as_slice(), key.as_slice()].concat()
    );

    // A valid source offset in milliseconds exceeds the full unsigned
    // ctts range after conversion to the 90 kHz movie clock.
    let mut far = sample(&X[2..291], 0, true);
    far.clock.composition_offset = i64::from(i32::MAX);
    far.pts_ns = i32::MAX as u64 * 1_000_000;
    let mut clock = Av2RemuxClock::default();
    clock.push_file(false, far.dts_ns, far.pts_ns).unwrap();
    assert!(clock.finish().is_err());
    let mut validator = Av2FileValidator::default();
    validator.validate(&entry, None, 70, &far).unwrap();
    assert!(validator.finish().is_err());
    let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
    mux.write_av2_file_sample(&entry, None, 70, far).unwrap();
    assert!(mux.finish().is_err());
}

#[test]
fn exact_external_lengths_and_optional_inline_copies_survive() {
    let config = [&[0, 2][..], &TIP[2..17], &[0x98, 0], &TIP[18..42]].concat();
    let key = [&TIP[2..42], &[0x9f, 0], &TIP[43..86]].concat();
    let bytes = declaration(Av02, &config, (64, 64), Some(COLOUR));
    let entry = Av2FileRemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_av2_file_sample(&entry, None, 100, sample(&key, 0, true))
        .unwrap();
    mux.finish().unwrap();
    assert_eq!(extents(out.get_ref()), [bytes]);
    assert_eq!(media(out.get_ref()), key);
}

#[test]
fn partial_transfer_is_terminal_even_after_an_earlier_complete_sample() {
    let bytes = declaration(Au02, AU2C, (64, 64), None);
    let entry = Av2FileRemuxEntry::decode_exact(bytes, 1).unwrap();
    let mut out = Cursor::new([0u8; 150]);
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_av2_file_sample(&entry, None, 2, sample(&TIP[2..86], 0, true))
        .unwrap();
    assert!(
        mux.write_av2_file_sample(&entry, None, 88, sample(&TIP[88..113], 1, false))
            .is_err()
    );
    assert!(mux.write_frame(&aac_config()).is_err());
    assert!(mux.finish().is_err());
    assert_eq!(out.position(), 150);
}

#[test]
fn each_stream_needs_its_own_reference_and_a_shared_multistream_declaration() {
    const CLOSED: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-closed.obu");
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (128, 96), None), 1).unwrap();
    let mut validator = Av2FileValidator::default();
    validator
        .validate(&entry, None, 11, &sample(&CLOSED[11..49], 0, true))
        .unwrap();
    let error = validator
        .validate(&entry, None, 111, &sample(&CLOSED[11..89], 1, false))
        .unwrap_err();
    assert!(
        matches!(&error,Mp4AdapterError::UnsupportedCodec(reason) if reason.contains("MSDO")),
        "{error:?}"
    );
    validator
        .validate(&entry, None, 202, &sample(&CLOSED[2..89], 1, true))
        .unwrap();
    validator.finish().unwrap();

    // M0 refreshes slot 0. M1 can redisplay that picture but cannot
    // silently fetch a missing reference from slot 5 at the cut.
    let key = |slot: u8| [&TIP[2..74], &[4, 0xb0, 0x20, 0xc0 | (slot << 3), 4]].concat();
    let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
    let err = mux
        .write_av2_file_sample(&entry, None, 102, sample(&key(5), 0, true))
        .unwrap_err();
    assert_eq!(
        yams_diagnostics::find_source::<Av2CodecError>(&err)
            .unwrap()
            .assembly_offset(),
        Some(174)
    );
    mux.write_av2_file_sample(&entry, None, 102, sample(&key(0), 0, true))
        .unwrap();
    mux.finish().unwrap();
}

#[test]
fn the_first_msdo_moves_an_absent_streams_reference_history_to_its_new_index() {
    const CLOSED: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-closed.obu");
    // Start one X without a table, then declare [1, 2] with just the
    // other key picture. Each P in the third TU must use its own key.
    for (old, new) in [(123, 163), (163, 123)] {
        let stream = [
            &CLOSED[..2],
            &CLOSED[old..old + 40],
            &CLOSED[112..123],
            &CLOSED[new..new + 40],
            &CLOSED[203..234],
        ]
        .concat();
        roundtrip(
            declaration(Au02, AU2C, (128, 96), None),
            &stream,
            &[0, 42, 93, 124],
            0,
        );
    }
}

#[test]
fn sap_dependency_uses_the_layer_declaration_even_in_a_sparse_clip() {
    use super::super::sap::assignment;
    const CLOSED: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-closed.obu");
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (128, 96), None), 1).unwrap();
    // Both clips show the same X0 key. Only the first includes the MSDO
    // declaring a second independent X absent from this particular TU.
    for (start, layered) in [(2, true), (11, false)] {
        let mut key = sample(&CLOSED[start..49], 0, true);
        key.sap_groups = Some(assignment(None, 0x81));
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        let mut validator = Av2FileValidator::default();
        validator
            .validate(&entry, None, start as u64, &key)
            .unwrap();
        mux.write_av2_file_sample(&entry, None, start as u64, key)
            .unwrap();
        for result in [validator.finish(), mux.finish().map(|_| ())] {
            if layered {
                result.unwrap();
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("dependent AV2 SAP")
                );
            }
        }
    }
}

#[test]
fn sap_reserved_types_and_unknown_identifiers_are_read_only() {
    use super::super::sap::assignment;
    let entry = Av2FileRemuxEntry::decode_exact(source(Au02, false), 1).unwrap();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut validator = Av2FileValidator::default();
    let make_key = || sample(&IVF[46..286], 0, true);
    for (parameter, value) in [(Some(3), 1), (None, 0), (None, 7), (None, 15)] {
        let mut key = make_key();
        let groups = assignment(parameter, value);
        assert!(groups.iter().next().unwrap().unwrap().description.is_some());
        key.sap_groups = Some(groups);
        assert!(validator.validate(&entry, None, 46, &key).is_err());
        assert!(mux.write_av2_file_sample(&entry, None, 46, key).is_err());
    }
    let mut key = make_key();
    key.sap_groups = Some(assignment(None, 1));
    validator.validate(&entry, None, 46, &key).unwrap();
    validator.finish().unwrap();
    mux.write_av2_file_sample(&entry, None, 46, key).unwrap();
    mux.finish().unwrap();
    let (_, movie) = init(&out.into_inner());
    assert_eq!(
        movie.tracks[0].mdia.minf.stbl.sbgp,
        [super::super::sap::runs(None, &[(1, 1)])]
    );
}

#[test]
fn sap_copy_checks_prior_and_later_layers_and_retries_the_original_sample() {
    use super::super::sap::{assignment, runs};
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (128, 96), None), 1).unwrap();
    for late in [false, true] {
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        let mut validator = Av2FileValidator::default();
        let push = |validator: &mut Av2FileValidator,
                    mux: &mut Mp4Muxer<_>,
                    s: RemuxSample,
                    error: Option<&str>| {
            let result = validator.validate(&entry, None, 0, &s);
            let write = mux.write_av2_file_sample(&entry, None, 0, s);
            for result in [result, write] {
                if let Some(msg) = error {
                    let e = result.unwrap_err().to_string();
                    assert!(e.contains(msg), "{e}");
                } else {
                    result.unwrap();
                }
            }
        };
        let mut first = sample(&X[2..291], 0, true);
        if !late {
            first.sap_groups = Some(assignment(Some(1), 0x84));
        }
        push(&mut validator, &mut mux, first, None);
        if late {
            // X1 only. Introducing the X0 mapping later would also
            // signal it on this sample in the flattened track.
            push(
                &mut validator,
                &mut mux,
                sample(&X[525..544], 1, false),
                None,
            );
            let mut invalid = sample(&X[2..291], 2, true);
            invalid.sap_groups = Some(assignment(Some(1), 1));
            push(&mut validator, &mut mux, invalid, Some("SAP target layer"));
            let mut valid = sample(&X[2..291], 2, true);
            valid.sap_groups = Some(assignment(Some(0x1f001), 0x84));
            push(&mut validator, &mut mux, valid, None);
        } else {
            push(
                &mut validator,
                &mut mux,
                sample(&X[525..544], 1, false),
                Some("SAP target layer"),
            );
            push(
                &mut validator,
                &mut mux,
                sample(&X[293..523], 1, false),
                None,
            );
        }
        validator.finish().unwrap();
        mux.finish().unwrap();
        let (_, movie) = init(&out.into_inner());
        let table = &movie.tracks[0].mdia.minf.stbl;
        let expected = if late {
            runs(Some(0x1f001), &[(2, 0), (1, 1)])
        } else {
            runs(Some(1), &[(1, 1), (1, 0)])
        };
        assert_eq!(table.sbgp, [expected]);
        assert_eq!(table.sgpd[0].entries[0].payload[0], 0x84);
    }
}

#[test]
fn a_gap_in_visual_groups_does_not_reassign_the_direct_layer() {
    const CLOSED: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-closed.obu");
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (128, 96), None), 1).unwrap();
    let mut msdo = CLOSED[114..123].to_vec();
    msdo[6] = 0x40; // X1 becomes stream 0 while the new X0 becomes stream 1.
    msdo.extend_from_slice(&CLOSED[11..49]);
    for kind in [FourCC::PASR, FourCC::CASG] {
        let group = super::super::visual::group(kind);
        for first_group in [None, Some(group.clone())] {
            let mut validator = Av2FileValidator::default();
            let mut first = sample(&CLOSED[123..163], 0, true);
            first.visual_groups = first_group;
            validator.validate(&entry, None, 100, &first).unwrap();
            validator
                .validate(&entry, None, 200, &sample(&msdo, 1, false))
                .unwrap();
            let mut last = sample(&CLOSED[91..101], 2, false);
            last.visual_groups = Some(group.clone());
            let err = validator.validate(&entry, None, 300, &last).unwrap_err();
            assert!(
                matches!(&err,Mp4AdapterError::UnsupportedCodec(reason) if reason.contains("direct")),
                "{err:?}"
            );
            last.visual_groups = None;
            validator.validate(&entry, None, 300, &last).unwrap();
            validator.finish().unwrap();
        }
    }
}

#[test]
fn direct_colour_stays_on_the_same_logical_stream_across_sparse_units() {
    const MOVED: &[u8] =
        include_bytes!("../../../../../../codec/av2/tests/data/avm-x-renumber.obu");
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (128, 96), Some(COLOUR)), 1)
            .unwrap();
    let mut validator = Av2FileValidator::default();
    for (i, (start, end)) in [(2, 291), (293, 523), (525, 544)].into_iter().enumerate() {
        validator
            .validate(
                &entry,
                None,
                start as u64,
                &sample(&X[start..end], i as u64, i == 0),
            )
            .unwrap();
    }
    let err = validator
        .validate(&entry, None, 546, &sample(&MOVED[546..797], 3, false))
        .unwrap_err();
    assert!(
        matches!(&err,Mp4AdapterError::UnsupportedCodec(reason) if reason.contains("direct")),
        "{err:?}"
    );
    validator
        .validate(&entry, None, 546, &sample(&X[546..795], 3, false))
        .unwrap();
    validator.finish().unwrap();
}

#[test]
fn a_cut_requires_every_tile_and_the_hidden_keys_display_instruction() {
    const TILES: &[u8] =
        include_bytes!("../../../../../../codec/av2/tests/data/avm-tile-groups.ivf");
    const OVERLAY: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-overlay.ivf");
    let entry =
        Av2FileRemuxEntry::decode_exact(declaration(Au02, AU2C, (512, 256), None), 1).unwrap();
    for (stream, short, full, reason) in [
        (TILES, 1249, 2422, Av2AssemblyError::TileRange),
        (OVERLAY, 333, 343, Av2AssemblyError::MissingOutput),
    ] {
        let mut validator = Av2FileValidator::default();
        let err = validator
            .validate(&entry, None, 146, &sample(&stream[46..short], 0, true))
            .unwrap_err();
        assert!(
            matches!(yams_diagnostics::find_source::<Av2CodecError>(&err), Some(Av2CodecError::Assembly {offset:171,problem,..}) if *problem == reason),
            "{err:?}"
        );
        validator
            .validate(&entry, None, 146, &sample(&stream[46..full], 0, true))
            .unwrap();
        validator.finish().unwrap();
    }
}
