//! AV2-ISOBMFF §§2.1, 3.3.1 and 3.4.1. Exercise full samples that cannot
//! be represented by a transport track with one active decoder configuration.

use super::*;
use mp4_adapter::track::validate_av2_sample_clock;
use wire_codec::WireInspect;

const TIP: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
const SCALED: &[u8] =
    include_bytes!("../../../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
const RESTART: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-restart.obu");
const SEF: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-sef.obu");
const SEEK: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-seek.obu");

// Configurable profile, level 31, high tier. One entry can carry the
// different sub-stream and embedded-layer profiles in the AVM vectors.
const AU2C: &[u8] = &[7, 255];
const CLOSED: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-closed.obu");
const RENUMBER: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-x-renumber.obu");

// The two X layers have different active headers. Neither hidden pictures
// nor the physical number of output instructions changes the TU clock.
#[test]
fn one_clock_covers_every_extended_layer_and_cannot_use_a_non_output_marker() {
    // The first two cases have an MSDO. Also model an incomplete capture
    // without the common declaration, in both orders of the output modes.
    for (data, modes, closed) in [
        (&RENUMBER[2..291], [false, false], true),
        (&RENUMBER[2..291], [true, true], true),
        (&CLOSED[11..89], [true, false], false),
        (&CLOSED[11..89], [false, true], false),
    ] {
        let mut obus = Av2ObuStream::decode_exact(data).unwrap().obus;
        for (obu, monotonic) in obus
            .iter_mut()
            .filter(|o| o.sequence_header().is_some())
            .zip(modes)
        {
            if monotonic {
                let mut bytes = obu.encode_to_vec().unwrap();
                let report = Av2Obu::inspect_slice(&bytes);
                let flag = report
                    .tree
                    .nodes
                    .iter()
                    .find(|n| n.name() == "monotonic_output_order_flag")
                    .unwrap();
                let bit = flag.span.start.to_wire_bits() as usize;
                bytes[bit / 8] |= 1 << (7 - bit % 8);
                *obu = Av2Obu::decode_exact(&bytes[..]).unwrap();
            }
        }
        let unit = Av2TemporalAssembler::default()
            .assemble_external_unit(2, obus)
            .unwrap();
        assert_eq!(unit.is_closed_random_access(), closed);
        assert!(unit.config().is_none());
        assert_eq!(unit.frames().len(), 2);
        let observed = unit
            .frames()
            .iter()
            .map(|f| f.config().syntax().prefix.monotonic_output_order_flag)
            .collect::<Vec<_>>();
        assert_eq!(observed, modes);
        for offset in [0, 1, -1, i64::from(i32::MIN)] {
            let clock = SampleClock {
                composition_offset: offset,
                ..sample_clock(0)
            };
            assert_eq!(
                validate_av2_sample_clock(&unit, clock).is_ok(),
                offset == 0 || (!modes.contains(&true) && offset != i64::from(i32::MIN)),
                "{modes:?} {offset}"
            );
        }
    }
}

fn entry(kind: Av2SampleEntryKind, config: &[u8], size: (u16, u16), extra: &[u8]) -> Bytes {
    let mut body = VisualSampleEntryHeader::new(size.0, size.1)
        .encode_to_vec()
        .unwrap();
    if kind == Av02 {
        body.extend(
            encode_raw_box(FourCC::PIXI, &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80]).unwrap(),
        );
        body.extend(encode_raw_box(FourCC::COLR, b"nclx\0\x02\0\x02\0\x02\0").unwrap());
    }
    body.extend(extra);
    let tag = match kind {
        Av02 => FourCC::AV2C,
        Au02 => FourCC::AU2C,
    };
    body.extend(encode_raw_box(tag, config).unwrap());
    encode_raw_box(kind.fourcc(), &body).unwrap()
}

fn extract_exact(entry: Bytes, raw: &'static [u8], spans: &[usize], removed: usize) {
    let mut reader = Av2AnnexBExtractor::decode_exact(entry).unwrap();
    for (i, span) in spans.windows(2).enumerate() {
        let start = span[0] + 2 + if i == 0 { removed } else { 0 };
        let sample = Bytes::from_static(&raw[start..span[1]]);
        let clock = sample_clock(i as u64);
        if i == 0 {
            assert!(
                reader
                    .extract_sample(&av2_frames()[0], start as u64, clock, sample.clone())
                    .is_err()
            );
        }
        let marker = SampleClock {
            composition_offset: i64::from(i32::MIN),
            ..clock
        };
        assert!(matches!(
            reader.extract_file_sample(start as u64, marker, sample.clone()),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        let wire = reader
            .extract_file_sample(start as u64, clock, sample)
            .unwrap();
        assert_eq!(wire, &raw[span[0]..span[1]]);
    }
}

#[test]
fn au02_preserves_extended_layers_across_sparse_units_restarts_and_redisplays() {
    let entry = entry(Au02, AU2C, (128, 96), &[]);
    for (raw, spans) in [
        (CLOSED, &[0, 89, 112, 203, 234, 260][..]),
        (RENUMBER, &[0, 291, 523, 544, 797, 1048, 1070]),
        (RESTART, &[0, 291, 523, 544, 795, 1045, 1066]),
        (SEF, &[0, 87, 110, 160, 166, 186]),
        (SEEK, &[0, 48, 96, 146, 176, 205]),
    ] {
        extract_exact(entry.clone(), raw, spans, 0);
    }
}

#[test]
fn one_closed_key_can_supply_another_embedded_layer_and_a_later_tip() {
    let config = [&[0, 2][..], &TIP[2..42]].concat();
    extract_exact(
        entry(Av02, &config, (64, 64), &[]),
        TIP,
        &[0, 86, 113, 130],
        40,
    );
    let in_band = entry(Au02, AU2C, (64, 64), &[]);
    extract_exact(in_band.clone(), TIP, &[0, 86, 113, 130], 0);
    extract_exact(in_band, SCALED, &[0, 168, 278, 402], 0);
}

#[test]
fn av02_cannot_interleave_an_external_prefix_with_multiple_extended_layers() {
    let config = [&[0, 2][..], &RENUMBER[2..33], &RENUMBER[251..276]].concat();
    assert!(
        matches!(Av2AnnexBExtractor::decode_exact(entry(Av02,&config,(128,96),&[])),
        Err(Mp4AdapterError::UnsupportedCodec(ref message)) if message.contains("multiple extended layers"))
    );
}

#[test]
fn hidden_key_needs_its_display_trigger_and_a_marker_cannot_hide_the_overlay() {
    let overlay = include_bytes!("../../../../../../codec/av2/tests/data/avm-overlay.ivf");
    let mut reader = Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (128, 96), &[])).unwrap();
    let marker = SampleClock {
        composition_offset: i64::from(i32::MIN),
        ..sample_clock(0)
    };
    for clock in [marker, sample_clock(0)] {
        let err = reader
            .extract_file_sample(46, clock, Bytes::from_static(&overlay[46..333]))
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<Av2CodecError>(&err),
            Some(Av2CodecError::Assembly {
                offset: 71,
                problem: Av2AssemblyError::MissingOutput,
                ..
            })
        ));
    }
    let sample = Bytes::from_static(&overlay[46..343]);
    assert!(matches!(
        reader.extract_file_sample(46, marker, sample.clone()),
        Err(Mp4AdapterError::InvalidSampleTable(_))
    ));
    assert_eq!(
        reader
            .extract_file_sample(46, sample_clock(0), sample)
            .unwrap(),
        &overlay[44..343]
    );
}

#[test]
fn every_coded_layer_must_finish_its_tiles_but_redisplay_needs_only_a_live_slot() {
    let tiles = include_bytes!("../../../../../../codec/av2/tests/data/avm-tile-groups.ivf");
    let mut reader = Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (512, 256), &[])).unwrap();
    let err = reader
        .extract_file_sample(46, sample_clock(0), Bytes::from_static(&tiles[46..1249]))
        .unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<Av2CodecError>(&err),
        Some(Av2CodecError::Assembly {
            offset: 71,
            problem: Av2AssemblyError::TileRange,
            ..
        })
    ));
    assert_eq!(
        reader
            .extract_file_sample(46, sample_clock(0), Bytes::from_static(&tiles[46..2422]))
            .unwrap(),
        &tiles[44..2422]
    );

    // The M0 key refreshes slot 0 only. An M1 SEF referencing slot 5
    // must fail even though the first picture covers the entire tile grid.
    let mut reader = Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (64, 64), &[])).unwrap();
    let sef = |slot: u8| [&TIP[2..74], &[4, 0xb0, 0x20, 0xc0 | (slot << 3), 4]].concat();
    let err = reader
        .extract_file_sample(2, sample_clock(0), sef(5).into())
        .unwrap_err();
    assert_eq!(
        yams_diagnostics::find_source::<Av2CodecError>(&err)
            .unwrap()
            .assembly_offset(),
        Some(74)
    );
    let wire = reader
        .extract_file_sample(2, sample_clock(0), sef(0).into())
        .unwrap();
    assert_eq!(&wire[2..], sef(0));
    let unit = parse_gray(&wire);
    assert!(unit.is_closed_random_access());
    assert!(unit.frames()[0].info().has_all_tiles());
    assert_eq!(
        unit.frames()[1].output(),
        codec_av2::assembly::Av2Output::ShowExisting
    );
    assert!(!unit.frames()[1].info().has_all_tiles());
}

#[test]
fn a_scaled_enhancement_is_checked_even_when_the_base_fits_the_entry() {
    let mut reader = Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (32, 32), &[])).unwrap();
    let err = reader
        .extract_file_sample(2, sample_clock(0), Bytes::from_static(&SCALED[2..168]))
        .unwrap_err();
    assert!(matches!(
        err,
        Mp4AdapterError::Av2SampleDimensions {
            actual_width: 64,
            actual_height: 64,
            ..
        }
    ));
}

fn properties() -> Vec<u8> {
    let nclx = encode_raw_box(FourCC::COLR, b"nclx\0\x01\0\x01\0\x01\x80").unwrap();
    let pasp = encode_raw_box(FourCC::PASP, &[0, 0, 0, 4, 0, 0, 0, 3]).unwrap();
    [nclx, pasp].concat()
}

#[test]
fn direct_properties_follow_the_declared_stream_across_sparse_units_and_restarts() {
    let mut reader =
        Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (128, 96), &properties())).unwrap();
    for (i, (raw, start, end, expected_x)) in [
        (RESTART, 2, 291, Some(0)),
        (RESTART, 293, 523, None),
        (RESTART, 525, 544, None),
        (RESTART, 546, 795, Some(0)),
        (RESTART, 797, 1045, None),
        (RESTART, 1047, 1066, None),
        // A complete restart moves both X labels to 1 and 2.
        (CLOSED, 114, 203, Some(1)),
    ]
    .into_iter()
    .enumerate()
    {
        let wire = reader
            .extract_file_sample(
                start as u64,
                sample_clock(i as u64),
                Bytes::from_static(&raw[start..end]),
            )
            .unwrap();
        let records = Av2ObuStream::decode_exact(wire).unwrap();
        let cis = records
            .obus
            .iter()
            .filter_map(|o| o.content_interpretation().map(|ci| (o.header(), ci)))
            .collect::<Vec<_>>();
        if let Some(x) = expected_x {
            let [(header, ci)] = cis.as_slice() else {
                panic!("one direct CI at access")
            };
            assert_eq!((header.xlayer_id(), header.mlayer_id()), (x, 0));
            assert_eq!(
                ci.color(),
                Some(codec_av2::content::Av2Color::try_new(1, 1, 1, true).unwrap())
            );
            assert_eq!(ci.aspect_ratio.unwrap().ratio(), Some((4, 3)));
        } else {
            assert!(cis.is_empty());
        }
    }
}

#[test]
fn direct_properties_must_not_move_to_a_different_stream_or_dependent_picture() {
    let mut reader =
        Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (128, 96), &properties())).unwrap();
    // Both streams have identical physical prefixes up to the partial restart.
    assert_eq!(&RENUMBER[..544], &RESTART[..544]);
    for (i, (start, end)) in [(2, 291), (293, 523), (525, 544)].into_iter().enumerate() {
        reader
            .extract_file_sample(
                start as u64,
                sample_clock(i as u64),
                Bytes::from_static(&RENUMBER[start..end]),
            )
            .unwrap();
    }
    assert!(matches!(
        reader.extract_file_sample(
            546,
            sample_clock(3),
            Bytes::from_static(&RENUMBER[546..797])
        ),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    reader
        .extract_file_sample(546, sample_clock(3), Bytes::from_static(&RESTART[546..795]))
        .unwrap();

    let mut reader =
        Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (64, 64), &properties())).unwrap();
    let err = reader
        .extract_file_sample(2, sample_clock(0), Bytes::from_static(&TIP[2..86]))
        .unwrap_err();
    assert!(
        matches!(err, Mp4AdapterError::UnsupportedCodec(_)),
        "{err:?}"
    );
}

#[test]
fn av02_discards_optional_hls_copies_but_uses_the_original_av2c_lengths() {
    // Give the SH and the first frame one extra LEB128 byte each. Only the
    // SH's length comes from av2C, the picture's length comes from the sample.
    let config = [&[0, 2][..], &TIP[2..17], &[0x98, 0], &TIP[18..42]].concat();
    let mut reader = Av2AnnexBExtractor::decode_exact(entry(Av02, &config, (64, 64), &[])).unwrap();
    let sample = [&TIP[2..42], &[0x9f, 0], &TIP[43..86]].concat();
    let wire = reader
        .extract_file_sample(2, sample_clock(0), sample.into())
        .unwrap();
    assert_eq!(
        wire,
        [&TIP[..2], &config[2..], &[0x9f, 0], &TIP[43..86]].concat()
    );
    let next = reader
        .extract_file_sample(88, sample_clock(1), Bytes::from_static(&TIP[88..113]))
        .unwrap();
    assert_eq!(next, &TIP[86..113]);
}

#[test]
fn a_later_multistream_sample_needs_its_own_common_declaration() {
    let mut reader = Av2AnnexBExtractor::decode_exact(entry(Au02, AU2C, (128, 96), &[])).unwrap();
    // X0 only, followed by two keys with no MSDO or global LCR.
    reader
        .extract_file_sample(11, sample_clock(0), Bytes::from_static(&CLOSED[11..49]))
        .unwrap();
    let result =
        reader.extract_file_sample(11, sample_clock(1), Bytes::from_static(&CLOSED[11..89]));
    assert!(
        matches!(result, Err(Mp4AdapterError::UnsupportedCodec(_))),
        "{result:?}"
    );
    let valid = reader
        .extract_file_sample(2, sample_clock(1), Bytes::from_static(&CLOSED[2..89]))
        .unwrap();
    assert_eq!(valid, &CLOSED[..89]);
}

#[test]
fn an_absent_x_does_not_turn_multistream_history_into_a_transport_track() {
    let entry = entry(Au02, AU2C, (128, 96), &[]);
    let mut reader = Av2AnnexBExtractor::decode_exact(entry.clone()).unwrap();
    let header = &av2_frames()[0];
    let first = Bytes::from_static(&RENUMBER[2..291]);
    reader
        .extract_file_sample(2, sample_clock(0), first.clone())
        .unwrap();
    // This physical sample has only X0 and uses exactly the SVT header.
    // Its preceding MSDO still governs the complete stream.
    let sparse = Bytes::from_static(&RENUMBER[293..523]);
    assert!(matches!(
        reader.extract_sample(header, 293, sample_clock(1), sparse.clone()),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    assert_eq!(
        reader
            .extract_file_sample(293, sample_clock(1), sparse)
            .unwrap(),
        &RENUMBER[291..523]
    );

    // A failed multistream trial must not take the same choice away.
    let mut fresh = Av2AnnexBExtractor::decode_exact(entry).unwrap();
    let marker = SampleClock {
        composition_offset: i64::from(i32::MIN),
        ..sample_clock(0)
    };
    assert!(fresh.extract_file_sample(2, marker, first).is_err());
    assert_eq!(
        fresh
            .extract_sample(
                header,
                46,
                sample_clock(0),
                Bytes::from_static(&IVF[46..286])
            )
            .unwrap(),
        &IVF[44..286]
    );
}
