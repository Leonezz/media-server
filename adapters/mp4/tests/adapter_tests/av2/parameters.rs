//! Single-layer AV2-ISOBMFF §§3.2.2.2 and 3.3.2. The SVT sequence
//! selects local LCR 1, global LCR 1, and a 128x96 global atlas.

use super::*;

const GLOBAL: &[u8] = &[10, 0xc0, 31, 0x20, 0, 0, 0, 0x42, 0, 0xa0, 0x40];
const GLOBAL_ATLAS: &[u8] = &[7, 0xc4, 31, 0xac, 4, 0, 0x18, 8];
const PREFIX: &[u8] = &[5, 0xa0, 31, 8, 1, 0x80];
const LOCAL: &[u8] = &[5, 0x40, 0x24, 0, 0, 0x40];
const ATLAS: &[u8] = &[4, 0x44, 0x1d, 0xbe, 0x40];
// AVM 1.0.0 OPS with three points, its replacement and cancellation.
const OPS: &[u8] = &[
    0x0e, 0x48, 0x0b, 0, 0, 2, 0, 0x44, 2, 0, 0x44, 2, 0, 0x44, 0x40,
];
const ONE: &[u8] = &[8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
const CLEAR: &[u8] = &[3, 0x48, 8, 0x40];
const BRT: &[u8] = &[4, 0x3c, 0x8b, 0x41, 0xc7];
const BRT_ONE: &[u8] = &[3, 0x3c, 0x89, 0x82];
const GRAIN: &[u8] = &[
    0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
];
const MATRIX: &[u8] = &[
    0x12, 0x58, 0x80, 0x05, 0xa8, 0x8c, 0x80, 0x45, 0x80, 0x43, 0x46, 0x20, 0x80, 0x29, 0x98, 0x3f,
    0xc1, 0x20, 0xe7,
];

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn sequence() -> Av2Obu {
    let mut bytes = IVF[46..68].to_vec();
    bytes[4] = 0x20; // seq_lcr_id = 1
    obu(&bytes)
}

fn headers() -> Vec<Av2Obu> {
    let mut records = [GLOBAL, GLOBAL_ATLAS, PREFIX, LOCAL, OPS, ATLAS]
        .map(obu)
        .to_vec();
    records.push(sequence());
    records
}

fn read(bytes: &[u8]) -> Vec<MediaFrame> {
    let mut file = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
    std::iter::from_fn(|| file.next_frame().unwrap()).collect()
}

fn unit(frame: &MediaFrame) -> &Av2TemporalUnit {
    let MediaFrame::Video {
        payload: VideoFrameUnit::Av2 { unit },
        ..
    } = frame
    else {
        panic!()
    };
    unit
}

fn raw_sample(records: &[&[u8]], index: u64) -> RemuxSample {
    RemuxSample {
        visual_groups: None,
        payload: Bytes::from(records.concat()),
        ..raw(&[], index, index == 0)
    }
}

#[test]
fn different_leb128_widths_do_not_reinitialize_an_identical_av2c() {
    let mut source = Av2TemporalAssembler::default();
    let mut frames = Vec::new();
    for i in [0, 1] {
        let sequence = if i == 0 {
            obu(&IVF[46..68])
        } else {
            obu(&[&[0x95, 0][..], &IVF[47..68]].concat())
        };
        assert_eq!(sequence.length_field_len(), i + 1);
        let key = source
            .assemble_external_unit(100 + 400 * i, vec![sequence, obu(&IVF[68..286])])
            .unwrap();
        frames.push(configuration(&key));
        frames.push(video(key, STEP * i as u64, STEP * i as u64));
    }
    for fragmented in [true, false] {
        let bytes = encoded(Av02, fragmented, &frames);
        let movie = init(&bytes).1;
        let entries = &movie.tracks[0].mdia.minf.stbl.stsd.entries;
        let [SampleEntry::Av2 { config, .. }] = entries.as_slice() else {
            panic!()
        };
        assert_eq!(&config.as_bytes()[2..], &IVF[46..68]);
        assert_eq!(read(&bytes).len(), 4);
    }
}

#[test]
fn typed_av02_cannot_strip_an_in_band_change_that_matches_an_inactive_slot() {
    let mut later = ONE.to_vec();
    later[3] = 0x10;
    let mut source = Av2TemporalAssembler::default();
    let key = source
        .assemble_external_unit(
            100,
            vec![obu(ONE), obu(&later), obu(&IVF[46..68]), obu(&IVF[68..286])],
        )
        .unwrap();
    let branch = |point| {
        let next = source
            .clone()
            .assemble_external_unit(500, vec![obu(point), obu(BRT_ONE), obu(&IVF[300..530])])
            .unwrap();
        video(next, STEP, 2 * STEP)
    };
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, Av02);
    mux.write_frame(&configuration(&key)).unwrap();
    mux.write_frame(&video(key, 0, 0)).unwrap();
    assert!(matches!(
        mux.write_frame(&branch(ONE)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_frame(&branch(&later)).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
    let frames = read(out.get_ref());
    let binding = unit(&frames[3]).frames()[0].removal_timings()[0]
        .operating_points
        .unwrap();
    assert!(binding.external);
    assert_eq!(&out.get_ref()[binding.offset..][..later.len()], later);
}

#[test]
fn optional_av2c_copy_must_not_supersede_a_later_declaration() {
    // Both sets have the same OPS id and point count. A BRT count check
    // alone would accept the earlier set even though its priority differs.
    let mut later = ONE.to_vec();
    later[3] = 0x10;
    let mut assembler = Av2TemporalAssembler::default();
    assembler
        .install_external_parameters(20, &[obu(ONE), obu(&later), obu(&IVF[46..68])])
        .unwrap();
    let key = assembler
        .assemble_external_unit(100, vec![obu(BRT_ONE), obu(&IVF[68..286])])
        .unwrap();
    let cfg = configuration(&key);
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, Av02);
    mux.write_frame(&cfg).unwrap();
    assert!(matches!(
        mux.write_sample(&cfg, raw_sample(&[ONE, BRT_ONE, &IVF[68..286]], 0)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_sample(&cfg, raw_sample(&[&later, BRT_ONE, &IVF[68..286]], 0))
        .unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 1);
    let frames = read(out.get_ref());
    let binding = unit(&frames[2]).frames()[0].removal_timings()[0]
        .operating_points
        .unwrap();
    assert!(!binding.external);
    assert_eq!(&out.get_ref()[binding.offset..][..later.len()], later);
}

#[test]
fn cmaf_checks_dormant_sequences_and_single_sequence_manifests_allow_layer_metadata() {
    // SVT sequence with seq_header_id = 1, level 2.1 instead of 2.0.
    let other = obu(&[
        0x16, 4, 0x40, 0x06, 0x80, 0x06, 0x6f, 0xf7, 0xd5, 0x10, 0x78, 0xbb, 0x9a, 0x4c, 0x62,
        0xca, 0xc5, 0xfb, 0xd3, 0x73, 0x45, 0x68, 0x40,
    ]);
    for external in [true, false] {
        let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut records = vec![other.clone(), obu(&IVF[46..68])];
        let mut source = Av2TemporalAssembler::default();
        if external {
            source.install_external_parameters(20, &records).unwrap();
            records.clear();
        }
        records.push(obu(&IVF[68..286]));
        let key = source.assemble_external_unit(100, records).unwrap();
        let result = mux
            .push_frame(&configuration(&key))
            .and_then(|_| mux.push_frame(&video(key, 0, 0)));
        assert!(matches!(
            result,
            Err(Mp4AdapterError::VideoConfigurationChanged)
        ));
        assert_eq!(mux.pending_samples(), 0);
    }

    let mut manifest = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let mut source = Av2TemporalAssembler::default();
    source.install_external_parameters(20, &headers()).unwrap();
    let key = source
        .assemble_external_unit(100, vec![obu(&IVF[68..286])])
        .unwrap();
    assert!(
        manifest
            .push_frame(&configuration(&key))
            .unwrap()
            .is_empty()
    );
    let events = manifest.push_frame(&video(key, 0, 0)).unwrap();
    assert!(
        matches!(events.as_slice(), [CmafEvent::Init(segment)] if segment.codecs_attr().as_deref()==Some("av02.0000M"))
    );
}

#[test]
fn layer_and_operating_point_colour_are_projected_and_checked_at_activation() {
    // LCR id 1 without a global record. Both declarations select full-range
    // BT.709 using rg(2) = 1 in their respective colour descriptions.
    let lcr: &[u8] = &[5, 0x40, 4, 0, 0x23, 0x40];
    let point: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40];
    for records in [
        vec![obu(lcr), sequence()],
        vec![obu(point), obu(&IVF[46..68])],
        vec![obu(lcr), obu(point), sequence()],
    ] {
        let mut source = Av2TemporalAssembler::default();
        source.install_external_parameters(20, &records).unwrap();
        let key = source
            .assemble_external_unit(100, vec![obu(&IVF[68..286])])
            .unwrap();
        let frames = [configuration(&key), video(key, 0, 0)];
        for kind in [Av02, Au02] {
            let bytes = encoded(kind, true, &frames);
            let (_, movie) = init(&bytes);
            let entry = &movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
            let SampleEntry::Av2 { visual_ext, .. } = entry else {
                panic!()
            };
            assert!(matches!(
                visual_ext.colr.as_ref().unwrap().colour_type,
                ColourType::Nclx {
                    colour_primaries: 1,
                    transfer_characteristics: 1,
                    matrix_coefficients: 1,
                    full_range_flag: true,
                }
            ));
            let decoded = read(&bytes);
            let active = unit(&decoded[2]).config().unwrap();
            assert!(active.content_is_external());
            assert!(active.color().unwrap().full_range);
            let payload = extract_top_level_boxes(&bytes)
                .into_iter()
                .find(|(k, _)| *k == FourCC::MDAT)
                .unwrap()
                .1;
            // The original declaration has an explicit nclx [2, 2, 2, studio].
            let damaged = custom_stream(
                kind,
                |_, movie| {
                    if let SampleEntry::Av2 { config, .. } =
                        &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
                        && let SampleEntry::Av2 {
                            config: expected, ..
                        } = entry
                    {
                        config.clone_from(expected);
                    }
                },
                &[(1, &payload)],
            );
            let mut live = Fmp4StreamDemuxEngine::new(Default::default());
            let mut out = Vec::new();
            let error = live.push_bytes(&damaged, &mut out).unwrap_err();
            assert!(
                yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
                    .any(|e| matches!(e, Mp4AdapterError::Av2ConfigurationMismatch))
            );
            assert!(!out.iter().any(MediaFrame::is_video));
        }
    }
}

#[test]
fn single_stream_descriptions_reject_cross_stream_declarations_even_when_unused() {
    let msdo: &[u8] = &[8, 0x50, 4, 0x24, 0x40, 0, 2, 0x42, 0x70];
    let global = &[10, 0xc0, 31, 0x20, 0, 0, 0, 0xc0, 3, 0, 0x40];
    let points = &[0x0d, 0xc8, 0x1f, 0x11, 0, 1, 6, 0, 0, 0, 2, 0, 0x88, 0x40];
    let atlas = &[
        0x19, 0x44, 0xaa, 0x02, 0x04, 0x0c, 0x2c, 0x58, 0x31, 0x02, 0x48, 0xc1, 0x89, 0xc1, 0x88,
        0x12, 0x48, 0x06, 0x11, 0xa0, 0xc4, 0x09, 0x30, 0x8f, 0xe0, 0x34,
    ];
    let (_, mut movie) = init(&encoded(Av02, true, &av2_frames()[..2]));
    let entry = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
    for unsupported in [msdo, global, points, atlas] {
        let SampleEntry::Av2 { config, .. } = entry else {
            panic!()
        };
        *config =
            OutOfBandAv2CodecConfigurationBox::try_new(vec![obu(unsupported), obu(&IVF[46..68])])
                .unwrap()
                .try_into()
                .unwrap();
        assert!(matches!(
            decode_sample_entry(entry),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        let data = [unsupported, &IVF[46..286]].concat();
        let bytes = custom_stream(Au02, |_, _| {}, &[(1, &data)]);
        let mut live = Fmp4StreamDemuxEngine::new(Default::default());
        let mut out = Vec::new();
        assert!(live.push_bytes(&bytes, &mut out).is_err());
        assert!(!out.iter().any(MediaFrame::is_video));
    }
}

#[test]
fn raw_au02_cannot_drop_an_external_set_unused_until_the_next_sample() {
    let mut source = Av2TemporalAssembler::default();
    source
        .install_external_parameters(20, &[obu(OPS), obu(&IVF[46..68])])
        .unwrap();
    let key = source
        .assemble_external_unit(100, vec![obu(&IVF[68..286])])
        .unwrap();
    let config = configuration(&key);
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, Au02);
    mux.write_frame(&config).unwrap();
    for bad in [vec![&IVF[46..286]], vec![ONE, &IVF[46..286]]] {
        assert!(matches!(
            mux.write_sample(&config, raw_sample(&bad, 0)),
            Err(Mp4AdapterError::Av2ConfigurationMismatch)
        ));
    }
    mux.write_sample(&config, raw_sample(&[OPS, &IVF[46..286]], 0))
        .unwrap();
    mux.write_sample(&config, raw_sample(&[BRT, &IVF[300..530]], 1))
        .unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
    let frames = read(out.get_ref());
    let selected = unit(&frames[3]).frames()[0].removal_timings()[0]
        .operating_points
        .unwrap();
    assert!(!selected.external);
    assert_eq!(&out.get_ref()[selected.offset..][..OPS.len()], OPS);
}

#[test]
fn raw_copy_keeps_the_complete_configuration_and_recovers_after_a_bad_timing() {
    let mut source = Av2TemporalAssembler::default();
    source.install_external_parameters(20, &headers()).unwrap();
    let first = source
        .assemble_external_unit(100, vec![obu(&IVF[68..286])])
        .unwrap();
    let config = configuration(&first);
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, Av02);
    mux.write_frame(&config).unwrap();
    let unrelated = &av2_frames()[0];
    assert!(matches!(
        mux.write_sample(unrelated, raw(&IVF[68..286], 0, true)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_sample(&config, raw(&IVF[68..286], 0, true))
        .unwrap();
    for bad in [
        vec![BRT_ONE, &IVF[300..530]],
        vec![ONE, BRT_ONE, &IVF[300..530]],
        vec![CLEAR, &IVF[300..530]],
    ] {
        assert!(mux.write_sample(&config, raw_sample(&bad, 1)).is_err());
    }
    mux.write_sample(&config, raw_sample(&[BRT, &IVF[300..530]], 1))
        .unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
    check_headers(out.get_ref(), Av02);
}

#[test]
fn retransmitted_identical_headers_keep_source_positions_without_changing_generation() {
    let records = headers();
    let data: Vec<u8> = records
        .iter()
        .flat_map(|o| o.encode_to_vec().unwrap())
        .collect();
    let copy = [data.as_slice(), &IVF[68..286]].concat();
    let next = [BRT, &IVF[68..286]].concat();
    let bytes = custom_stream(
        Av02,
        |_, movie| {
            let SampleEntry::Av2 { config, .. } =
                &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
            else {
                panic!()
            };
            *config = OutOfBandAv2CodecConfigurationBox::try_new(records)
                .unwrap()
                .try_into()
                .unwrap();
        },
        &[(1, &copy), (1, &next)],
    );
    let frames = read(&bytes);
    assert_eq!(frames.len(), 4);
    let first = unit(&frames[2]);
    let second = unit(&frames[3]);
    let a = first.config().unwrap();
    let b = second.config().unwrap();
    assert!(!a.sequence_is_external() && b.sequence_is_external());
    assert!(a.same_decoder_config(b));
    assert_eq!(a.external_parameters().len(), headers().len());
    assert!(
        second.frames()[0].removal_timings()[0]
            .operating_points
            .unwrap()
            .external
    );
    let copied = encoded(Av02, true, &frames);
    let movie = init(&copied).1;
    let entries = &movie.tracks[0].mdia.minf.stbl.stsd.entries;
    let [SampleEntry::Av2 { config, .. }] = entries.as_slice() else {
        panic!()
    };
    assert_eq!(config.obus(), headers());
}

#[test]
fn external_per_picture_models_are_in_band_only_and_can_first_be_selected_late() {
    for grain in [true, false] {
        let mut seq = IVF[46..68].to_vec();
        let (model, next) = if grain {
            seq[21] = 0xa5; // film_grain_params_present
            // Intra-only, offset 2, slot 5 and seed 0x1234, followed by a tile sentinel.
            (
                GRAIN,
                &[0xe8, 0x15, 0x07, 0xc0, 0x00, 0x1a, 0x24, 0x68, 0xb0][..],
            )
        } else {
            // Intra-only, offset 5, QM level 14 for luma and chroma.
            (MATRIX, &[0xe8, 0x2d, 0x07, 0xc7, 0xa0, 0, 0xb0][..])
        };
        let mut assembler = Av2TemporalAssembler::default();
        let selected = obu(model);
        assembler
            .install_external_parameters(20, &[obu(&seq), selected.clone()])
            .unwrap();
        let key = assembler
            .assemble_external_unit(100, vec![obu(&IVF[68..286])])
            .unwrap();
        let regular = Av2Obu::try_new(
            Av2ObuHeader::new(Av2ObuType::RegularTileGroup),
            Bytes::copy_from_slice(next),
        )
        .unwrap();
        let dependent = assembler
            .assemble_external_unit(500, vec![regular])
            .unwrap();
        let source = &dependent.frames()[0];
        if grain {
            assert!(source.film_grain_is_external());
        } else {
            assert!(source.quantization_matrix_is_external(14));
        }
        let frames = [
            configuration(&key),
            video(key, 0, 0),
            video(dependent, STEP, STEP),
        ];
        for kind in [Av02, Au02] {
            for fragmented in [true, false] {
                let bytes = encoded(kind, fragmented, &frames);
                let decoded = read(&bytes);
                assert_eq!(decoded.len(), 4);
                let key = unit(&decoded[2]);
                assert!(
                    key.config()
                        .unwrap()
                        .external_parameters()
                        .all(|(_, o)| o.sequence_header().is_some())
                );
                assert!(!key.obus().iter().any(|r| r.obu == selected));
                let restored = unit(&decoded[3]);
                assert_eq!(restored.obus()[0].obu, selected);
                let picture = &restored.frames()[0];
                let offset = if grain {
                    assert!(!picture.film_grain_is_external());
                    assert_eq!(picture.film_grain_obu(), Some(&selected));
                    picture.film_grain_offset().unwrap()
                } else {
                    assert!(!picture.quantization_matrix_is_external(14));
                    assert_eq!(picture.quantization_matrix_obu(14), Some(&selected));
                    picture.quantization_matrix_offset(14).unwrap()
                };
                assert_eq!(&bytes[offset..][..model.len()], model);
            }
        }
    }
}

fn check_headers(bytes: &[u8], kind: Av2SampleEntryKind) -> Vec<MediaFrame> {
    let movie = init(bytes).1;
    let entries = &movie.tracks[0].mdia.minf.stbl.stsd.entries;
    let [SampleEntry::Av2 { config, .. }] = entries.as_slice() else {
        panic!()
    };
    let external = kind == Av02;
    let expected = headers();
    if external {
        assert_eq!(config.obus(), expected);
    } else {
        assert!(config.obus().is_empty());
    }
    let frames = read(bytes);
    assert_eq!(frames.len(), 4);
    let key = unit(&frames[2]);
    let next = unit(&frames[3]);
    let active = key.config().unwrap();
    assert!(active.same_decoder_config(next.config().unwrap()));
    assert_eq!(active.external_parameters().len(), config.obus().len());
    for (offset, obu) in active.external_parameters() {
        assert_eq!(
            &bytes[offset..][..obu.encoded_len()],
            obu.encode_to_vec().unwrap()
        );
    }
    assert_eq!(active.sequence_is_external(), external);
    let layers = key.frames()[0].layer_selection().unwrap();
    for (source, raw) in [
        (layers.global(), GLOBAL),
        (layers.global_atlas(), GLOBAL_ATLAS),
        (layers.local(), LOCAL),
    ] {
        let source = source.unwrap();
        assert_eq!(source.is_external(), external);
        assert_eq!(&bytes[source.offset()..][..raw.len()], raw);
    }
    // The key did not use OPS. Its physical declaration must still survive.
    assert!(key.frames()[0].removal_timings().is_empty());
    let source = next.frames()[0].removal_timings()[0]
        .operating_points
        .unwrap();
    assert_eq!(source.external, external);
    assert_eq!(&bytes[source.offset..][..OPS.len()], OPS);
    assert_eq!(
        key.obus().len(),
        if external { 1 } else { expected.len() + 1 }
    );
    assert_eq!(next.obus().len(), 2);
    let reconstructed = annex_b::extract(bytes);
    let first = Av2ObuStream::decode_exact(reconstructed[0].clone()).unwrap();
    assert_eq!(&first.obus[1..=expected.len()], &expected);
    assert_eq!(first.obus.last().unwrap(), &obu(&IVF[68..286]));
    assert_eq!(
        reconstructed[1],
        [&IVF[298..300], BRT, &IVF[300..530]].concat()
    );
    frames
}

#[test]
fn late_ops_and_layer_sources_survive_both_physical_bindings_and_remux() {
    use mp4_adapter::track::{validate_av2_paired_plane, validate_av2_sample_clock};
    use mp4_formats::boxes::Av2AlphaRole;

    for external in [true, false] {
        let mut assembler = Av2TemporalAssembler::default();
        let mut records = headers();
        if external {
            assembler.install_external_parameters(20, &records).unwrap();
            records.clear();
        }
        records.push(obu(&IVF[68..286]));
        let first = assembler.assemble_external_unit(100, records).unwrap();
        // The single input has one presentation clock. Its active atlas
        // still requires composition before pairing an external mask.
        let mut clock = raw(&[], 0, true).clock;
        clock.composition_offset = i64::from(i32::MIN);
        assert!(validate_av2_sample_clock(&first, clock).is_err());
        assert!(validate_av2_paired_plane(None, &first, Av2AlphaRole::Colour).is_err());
        let next = assembler
            .assemble_external_unit(500, vec![obu(BRT), obu(&IVF[300..530])])
            .unwrap();
        let frames = [
            configuration(&first),
            video(first, 0, 0),
            video(next, STEP, 2 * STEP),
        ];
        for (kind, other) in [(Av02, Au02), (Au02, Av02)] {
            for fragmented in [true, false] {
                let bytes = encoded(kind, fragmented, &frames);
                let copied = check_headers(&bytes, kind);
                check_headers(&encoded(other, !fragmented, &copied), other);
            }
        }
    }
}

#[test]
fn external_replacement_is_transactional_and_cannot_mutate_prior_snapshots() {
    let mut assembler = Av2TemporalAssembler::default();
    let original = [obu(OPS), obu(&IVF[46..68])];
    assembler
        .install_external_parameters(20, &original)
        .unwrap();
    let first = assembler
        .assemble_external_unit(100, vec![obu(&IVF[68..286])])
        .unwrap();
    let before = first.config().unwrap();
    for invalid in [ONE, CLEAR] {
        assert!(
            assembler
                .assemble_external_unit(500, vec![obu(invalid), obu(BRT), obu(&IVF[300..530])])
                .is_err()
        );
    }
    let restored = assembler
        .assemble_external_unit(900, vec![obu(BRT), obu(&IVF[68..286])])
        .unwrap();
    assert!(before.same_decoder_config(restored.config().unwrap()));
    let source = restored.frames()[0].removal_timings()[0]
        .operating_points
        .unwrap();
    assert!(source.external);
    assert_eq!(source.offset, 20);
    let next = assembler
        .assemble_external_unit(1300, vec![obu(ONE), obu(BRT_ONE), obu(&IVF[300..530])])
        .unwrap();
    let after = next.config().unwrap();
    assert!(before.same_coding_parameters(after));
    assert!(!before.same_decoder_config(after));
    assert!(before.retained_heap_bytes() > after.retained_heap_bytes());
    assert_eq!(before.external_parameters().len(), 2);
    assert_eq!(after.external_parameters().len(), 1);
    assert_eq!(
        before.external_parameters().next().unwrap(),
        (20, &original[0])
    );
    assert!(
        !next.frames()[0].removal_timings()[0]
            .operating_points
            .unwrap()
            .external
    );
    assert!(
        assembler
            .assemble_external_unit(1800, vec![obu(BRT), obu(&IVF[68..286])])
            .is_err()
    );
    let frames = [
        configuration(&restored),
        video(restored, 0, 0),
        configuration(&next),
        video(next, STEP, 2 * STEP),
    ];
    for fragmented in [true, false] {
        let bytes = encoded(Au02, fragmented, &frames);
        let decoded = read(&bytes);
        assert_eq!(decoded.len(), 4);
        for (i, record) in [(2, OPS), (3, ONE)] {
            let binding = unit(&decoded[i]).frames()[0].removal_timings()[0]
                .operating_points
                .unwrap();
            assert!(!binding.external);
            assert_eq!(&bytes[binding.offset..][..record.len()], record);
        }
    }
}

// §3.2.2.2 allows global prefix metadata in av2C. A local suffix or a
// cancellation inside a coded frame remains in its physical sample.
#[test]
fn global_and_local_metadata_keep_their_origins_across_both_entries() {
    const GLOBAL_VALUE: &[u8] = &[7, 0xa0, 31, 0x10, 3, 0x41, 5, 0x80];
    const SUFFIX: &[u8] = &[6, 0x20, 0xa1, 3, 0x41, 6, 0x80];
    const CANCEL: &[u8] = &[4, 0x20, 0x28, 3, 0x80];
    for external in [false, true] {
        let mut source = Av2TemporalAssembler::default();
        let mut headers = vec![obu(GLOBAL_VALUE), obu(&IVF[46..68])];
        if external {
            source.install_external_parameters(4, &headers).unwrap();
            headers.clear();
        }
        headers.push(obu(&IVF[68..286]));
        let key = source.assemble_external_unit(100, headers).unwrap();
        let next = source
            .assemble_external_unit(400, vec![obu(&IVF[300..530]), obu(SUFFIX)])
            .unwrap();
        let last = source
            .assemble_external_unit(800, vec![obu(CANCEL), obu(&IVF[532..551])])
            .unwrap();
        let frames = [
            configuration(&key),
            video(key, 0, 0),
            video(next, STEP, 2 * STEP),
            video(last, 2 * STEP, STEP),
        ];
        for kind in [Av02, Au02] {
            for fragmented in [false, true] {
                let bytes = encoded(kind, fragmented, &frames);
                let decoded = read(&bytes);
                assert_eq!(decoded.len(), 5);
                let reconstructed = annex_b::extract(&bytes);
                assert_eq!(
                    reconstructed[0],
                    [&IVF[44..46], GLOBAL_VALUE, &IVF[46..286]].concat()
                );
                assert_eq!(reconstructed[1], [&IVF[298..530], SUFFIX].concat());
                assert_eq!(
                    reconstructed[2],
                    [&IVF[530..532], CANCEL, &IVF[532..551]].concat()
                );
                let mut first = None;
                for (index, raw) in [GLOBAL_VALUE, SUFFIX, GLOBAL_VALUE].into_iter().enumerate() {
                    let picture = &unit(&decoded[index + 2]).frames()[0];
                    assert!(picture.same_metadata(&unit(&frames[index + 1]).frames()[0]));
                    let [source] = picture.metadata() else {
                        panic!()
                    };
                    assert_eq!(source.is_external(), kind == Av02 && index != 1);
                    assert_eq!(&bytes[source.offset()..][..raw.len()], raw);
                    assert_eq!(
                        &bytes[source.payload_range().unwrap()],
                        &raw[raw.len() - 3..raw.len() - 1]
                    );
                    if index == 0 {
                        first = Some(source.offset());
                    }
                    if index == 2 {
                        assert_eq!(first, Some(source.offset()));
                        let [cancel] = picture.metadata_updates() else {
                            panic!()
                        };
                        assert!(cancel.unit().is_cancelled());
                        assert_eq!(&bytes[cancel.offset()..][..CANCEL.len()], CANCEL);
                    }
                }
            }
        }
    }
}

#[test]
fn av02_optional_metadata_cannot_change_the_value_revealed_by_later_cancellation() {
    const OLD: &[u8] = &[7, 0xa0, 31, 0x10, 3, 0x41, 1, 0x80];
    const CURRENT: &[u8] = &[7, 0xa0, 31, 0x10, 3, 0x41, 2, 0x80];
    const LOCAL: &[u8] = &[6, 0x20, 0x21, 3, 0x41, 3, 0x80];
    const CANCEL: &[u8] = &[4, 0x20, 0x28, 3, 0x80];
    let mut source = Av2TemporalAssembler::default();
    source
        .install_external_parameters(20, &[obu(OLD), obu(CURRENT), obu(&IVF[46..68])])
        .unwrap();
    let mut altered = source.clone();
    let mut stripped = source.clone();
    let a = altered
        .assemble_external_unit(100, vec![obu(OLD), obu(LOCAL), obu(&IVF[68..286])])
        .unwrap();
    let b = stripped
        .assemble_external_unit(100, vec![obu(LOCAL), obu(&IVF[68..286])])
        .unwrap();
    assert!(a.frames()[0].same_metadata(&b.frames()[0]));
    assert!(!altered.same_metadata_state(&stripped));
    for (mut branch, expected) in [(altered, OLD), (stripped, CURRENT)] {
        let next = branch
            .assemble_external_unit(500, vec![obu(CANCEL), obu(&IVF[300..530])])
            .unwrap();
        assert_eq!(next.frames()[0].metadata()[0].obu(), &obu(expected));
    }
    let cfg = configuration(&b);
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, Av02);
    mux.write_frame(&cfg).unwrap();
    assert!(matches!(
        mux.write_sample(&cfg, raw_sample(&[OLD, LOCAL, &IVF[68..286]], 0)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_sample(&cfg, raw_sample(&[CURRENT, LOCAL, &IVF[68..286]], 0))
        .unwrap();
    mux.write_sample(&cfg, raw_sample(&[CANCEL, &IVF[300..530]], 1))
        .unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
    let decoded = read(out.get_ref());
    let source = &unit(&decoded[3]).frames()[0].metadata()[0];
    assert_eq!(source.obu(), &obu(CURRENT));
    assert!(!source.is_external());
    assert_eq!(&out.get_ref()[source.offset()..][..CURRENT.len()], CURRENT);
}
