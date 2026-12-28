//! An MP4 sample entry can describe several AV2 pictures and also trigger
//! output of a picture that belongs to an earlier description.
use super::{IVF, open, ready};
use analyzer_core::{AnalysisSession, VideoColor};
use analyzer_decode::playback;
use analyzer_playback::VideoSelection;
use mp4_formats::{
    boxes::{
        Av2CodecConfiguration, Av2SampleEntryKind, ColourInformationBox, ColourType, MovieBox,
        SampleEntry, SampleSizeMode, StscEntry, SyncSampleBox,
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box, encode_raw_box},
};
use std::num::NonZeroU32;
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireDecodeWith};

fn movie(samples: [&[u8]; 3], switch: bool) -> AnalysisSession {
    movie_with(samples, switch, |_| {})
}

fn movie_with(
    samples: [&[u8]; 3],
    switch: bool,
    customize: impl FnOnce(&mut SampleEntry),
) -> AnalysisSession {
    // Keep the original brands and 40 ms clock. Give each sample a chunk.
    let input = analyzer_inputs::demo::build_edited_av2_mp4(&[], false);
    let start = input.windows(4).position(|b| b == b"moov").unwrap();
    let mut movie = MovieBox::decode_exact(input.slice(start + 4..)).unwrap();
    let table = &mut movie.tracks[0].mdia.minf.stbl;
    let set_color = |mut entry: SampleEntry, code, full_range_flag| {
        let SampleEntry::Av2 {
            visual_ext, config, ..
        } = &mut entry
        else {
            unreachable!()
        };
        *config = Av2CodecConfiguration::decode_with_exact(
            Bytes::from_static(&[7, 255]),
            Av2SampleEntryKind::Au02,
        )
        .unwrap();
        visual_ext.colr = Some(ColourInformationBox {
            colour_type: ColourType::Nclx {
                colour_primaries: code,
                transfer_characteristics: code,
                matrix_coefficients: code,
                full_range_flag,
            },
        });
        entry
    };
    let entry = table.stsd.entries.remove(0);
    table.stsd.entries = vec![set_color(entry.clone(), 1, true)];
    customize(&mut table.stsd.entries[0]);
    table.stsc.entries[0].samples_per_chunk = 1;
    if switch {
        table.stsd.entries.push(set_color(entry, 6, false));
        table.stsc.entries.push(StscEntry {
            first_chunk: NonZeroU32::new(3).unwrap(),
            samples_per_chunk: 1,
            sample_description_index: NonZeroU32::new(2).unwrap(),
        });
        table.stss = Some(SyncSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_numbers: [1, 3].map(|i| NonZeroU32::new(i).unwrap()).to_vec(),
        });
    }
    let mut offset = table.stco.offsets[0];
    let ftyp = input.slice(..offset as usize - 8);
    table.stco.offsets = samples
        .iter()
        .map(|sample| {
            let start = offset;
            offset += sample.len() as u64;
            start
        })
        .collect();
    table.stsz.mode = SampleSizeMode::Variable(samples.iter().map(|s| s.len() as u32).collect());
    let mdat = encode_raw_box(FourCC::MDAT, &samples.concat()).unwrap();
    let moov = encode_box(FourCC::MOOV, &movie).unwrap();
    open("color.mp4", [ftyp.as_ref(), &mdat, &moov].concat())
}

// AVM 1.0.0 scalable_encoder with a replacement LCR. The Y planes of
// the second picture of each pair are the opacity reference, decoded
// independently with avmdec --all-layers --i420 --output-bit-depth=8.
fn opacity_movie(out_of_band: bool, omit_last_mask: bool) -> AnalysisSession {
    use mp4_formats::boxes::{Av2PixelInformationBox, VisualSampleEntryHeader};
    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    const LCR: &[u8] = &[
        13, 0x40, 4, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, 0, 0x1c, 0x40,
    ];
    let tu = [LCR, &TIP[8..86]].concat();
    let first = if out_of_band { &TIP[42..86] } else { &tu[..] };
    let last = if omit_last_mask {
        &TIP[115..122]
    } else {
        &TIP[115..]
    };
    movie_with([first, &TIP[88..113], last], false, |entry| {
        let SampleEntry::Av2 {
            config,
            visual,
            visual_ext,
            pixi,
            ..
        } = entry
        else {
            unreachable!()
        };
        if out_of_band {
            *config = Av2CodecConfiguration::decode_with_exact(
                Bytes::from([&[0, 2][..], LCR, &TIP[8..42]].concat()),
                Av2SampleEntryKind::Av02,
            )
            .unwrap();
        }
        *visual = VisualSampleEntryHeader::new(64, 64);
        *pixi = Some(
            Av2PixelInformationBox::decode_exact(Bytes::from_static(&[
                0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80,
            ]))
            .unwrap(),
        );
        visual_ext.colr = Some(ColourInformationBox {
            colour_type: ColourType::Nclx {
                colour_primaries: 2,
                transfer_characteristics: 2,
                matrix_coefficients: 2,
                full_range_flag: false,
            },
        });
    })
}

#[test]
fn embedded_alpha_uses_each_display_instruction_and_preserves_raw_layers() {
    use analyzer_inputs::MovieInventory;
    use sha2::{Digest, Sha256};
    let expected = [
        "9d4c5ab0567ddf439915389488b723375b3f7485154ccddc46fd32e2b3be8d31",
        "2b6b8aa48ef7118e80ac140cbd9c3cd5533937397298b06149c2b6a68efc9ad2",
        "2264679527c7dd0db1a363ad9c6bbdab0a9bba555736a6de5947c2c280086c77",
    ];
    for external in [false, true] {
        let session = opacity_movie(external, false);
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), 6, "{:?}", session.diagnostics);
        let mut decoder = playback().video();
        for i in [2, 0, 1, 2] {
            let event = &graph.displays()[2 * i];
            let record = graph.action(event.trigger).unwrap().record;
            let binding = session.mp4_av2_embedded_alpha(record).unwrap();
            assert!(analyzer_inputs::record_preview_compatible(
                &session,
                session.frame(record).unwrap()
            ));
            assert_eq!(binding.pairs.len(), 1);
            assert_eq!(binding.pairs[0].alpha.mlayer_id, 1);
            assert_eq!(
                graph.displays_for_record(record).collect::<Vec<_>>(),
                [event]
            );
            let mask = &graph.displays()[2 * i + 1];
            assert!(graph.is_auxiliary_display(mask.id));
            assert!(!graph.is_auxiliary_display(event.id));
            let raw = ready(decoder.decode_selection(
                &session,
                record,
                VideoSelection::Picture(mask.target.unwrap()),
                || false,
            ));
            assert!(raw.planes.alpha().is_none());
            let y = &raw.planes.as_u8().unwrap()[0];
            assert_eq!(format!("{:x}", Sha256::digest(y)), expected[i]);
            for image in [
                ready(
                    decoder.decode_selection(&session, record, VideoSelection::Default, || false),
                ),
                ready(decoder.decode_selection(
                    &session,
                    record,
                    VideoSelection::Display(event.id),
                    || false,
                )),
                ready(
                    playback()
                        .video()
                        .decode_thumbnail(&session, record, || false),
                ),
            ] {
                let (depth, alpha) = image.planes.alpha().unwrap();
                assert_eq!(depth, 8);
                assert!(alpha.iter().copied().eq(y.iter().copied().map(u16::from)));
            }
        }
    }
}

#[test]
fn embedded_alpha_resolves_sparse_outputs_without_guessing_between_two_masks() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane};
    use analyzer_playback::DecodeState;
    use mp4_formats::boxes::Av2PixelInformationBox;
    // Three independent streams in one MSDO. AVM 1.0.0 --num-streams=3
    // --all-layers --rawvideo gives two constant 8-bit opacity streams,
    // X1 = 0 and X2 = 191. Each has two outputs. Both share X0's view.
    const DATA: &[u8] = include_bytes!("../../../inputs/tests/av2-alpha-sparse.obu");
    let [a, b, c] = [&DATA[2..367], &DATA[369..682], &DATA[684..]];
    let out = [
        [&a[43..261], &a[298..313], &a[350..]].concat(),
        [&b[43..261], &b[298..]].concat(),
        [&c[43..261], &c[298..]].concat(),
    ];
    for external in [false, true] {
        let samples = if external {
            out.each_ref().map(Vec::as_slice)
        } else {
            [a, b, c]
        };
        let s = movie_with(samples, false, |entry| {
            let SampleEntry::Av2 {
                config,
                pixi,
                visual_ext,
                ..
            } = entry
            else {
                unreachable!()
            };
            if external {
                // Move the MSDO and three LCR/SH pairs to av2C.
                *config = Av2CodecConfiguration::decode_with_exact(
                    Bytes::from([&[0, 6][..], &a[..43], &a[261..298], &a[313..350]].concat()),
                    Av2SampleEntryKind::Av02,
                )
                .unwrap();
            }
            *pixi = Some(
                Av2PixelInformationBox::decode_exact(Bytes::from_static(&[
                    0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80,
                ]))
                .unwrap(),
            );
            visual_ext.colr = Some(ColourInformationBox {
                colour_type: ColourType::Nclx {
                    colour_primaries: 2,
                    transfer_characteristics: 2,
                    matrix_coefficients: 2,
                    full_range_flag: false,
                },
            });
        });
        let g = s.presentation();
        let d = g.displays();
        assert_eq!(d.len(), 7, "{:?}", s.diagnostics);
        let first = g.action(d[0].trigger).unwrap().record;
        assert_eq!(
            s.mp4_av2_plane(d[0].id),
            Mp4Av2Plane::MissingOrAmbiguousOpacity
        );
        for mask in [&d[1], &d[2]] {
            assert_eq!(s.mp4_av2_plane(mask.id), Mp4Av2Plane::Opacity);
        }
        let mut decoder = playback().video();
        assert!(matches!(
            decoder.decode_thumbnail(&s, first, || false),
            DecodeState::Undecodable { .. }
        ));
        for (index, value) in [(5, 191), (3, 0), (5, 191)] {
            let event = &d[index];
            let id = g.action(event.trigger).unwrap().record;
            let planes = s.mp4_av2_embedded_alpha(id).unwrap();
            assert_eq!((planes.pairs.len(), planes.opacity.len()), (2, 1));
            assert_eq!(
                s.mp4_av2_plane(event.id),
                Mp4Av2Plane::Colour {
                    opacity: d[index + 1].id
                }
            );
            assert!(analyzer_inputs::record_preview_compatible(
                &s,
                s.frame(id).unwrap()
            ));
            let image = ready(decoder.decode_selection(&s, id, VideoSelection::Default, || false));
            let (depth, alpha) = image.planes.alpha().unwrap();
            assert_eq!((depth, alpha.len()), (8, 128 * 96));
            assert!(alpha.iter().all(|&sample| sample == value));
        }
        assert!(matches!(
            decoder.decode_selection(&s, first, VideoSelection::Default, || false),
            DecodeState::Undecodable { .. }
        ));
    }
}

#[test]
fn missing_embedded_alpha_does_not_reuse_a_mask_or_silently_turn_opaque() {
    use analyzer_inputs::MovieInventory;
    use analyzer_playback::DecodeState;
    for external in [false, true] {
        let session = opacity_movie(external, true);
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), 5, "{:?}", session.diagnostics);
        let mut decoder = playback().video();
        let first = graph.action(graph.displays()[0].trigger).unwrap().record;
        assert!(
            ready(decoder.decode_thumbnail(&session, first, || false))
                .planes
                .alpha()
                .is_some()
        );
        let last = &graph.displays()[4];
        let record = graph.action(last.trigger).unwrap().record;
        assert!(!analyzer_inputs::record_preview_compatible(
            &session,
            session.frame(record).unwrap()
        ));
        assert!(
            session
                .mp4_av2_embedded_alpha(record)
                .unwrap()
                .opacity
                .is_empty()
        );
        assert!(matches!(
            decoder.decode_selection(&session, record, VideoSelection::Display(last.id), || false),
            DecodeState::Undecodable { .. }
        ));
        assert!(matches!(
            decoder.decode_thumbnail(&session, record, || false),
            DecodeState::Undecodable { .. }
        ));
        let raw = ready(decoder.decode_selection(
            &session,
            record,
            VideoSelection::Picture(last.target.unwrap()),
            || false,
        ));
        assert!(raw.planes.alpha().is_none());
    }
}

#[test]
fn direct_nclx_does_not_recolour_the_other_extended_layer() {
    const CLOSED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
    let session = movie([&CLOSED[2..89]; 3], false);
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), 6, "{:?}", session.diagnostics);
    let mut cursor = playback().video();
    for i in [1, 0, 3, 2, 1] {
        let event = &graph.displays()[i];
        let record = graph.action(event.trigger).unwrap().record;
        let pic = graph.picture(event.target.unwrap()).unwrap();
        assert_eq!(analyzer_inputs::ingest::video_color(&session, record), None);
        for target in [
            VideoSelection::Display(event.id),
            VideoSelection::Picture(pic.id),
        ] {
            let image = ready(cursor.decode_selection(&session, record, target, || false));
            if i % 2 == 0 {
                assert_eq!(
                    image.color.container(),
                    Some(VideoColor::new(1, 1, 1, true))
                );
            } else {
                let p = image.probe_pixel(0, 0).unwrap();
                assert_eq!((p.luma_y, p.r, p.g, p.b), (191, 204, 204, 204));
                assert_eq!(image.color.container(), None);
            }
        }
    }
}

#[test]
fn a_direct_colour_box_does_not_apply_to_an_embedded_enhancement_layer() {
    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let session = movie([&TIP[2..86], &TIP[88..113], &TIP[115..130]], false);
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), 6, "{:?}", session.diagnostics);
    let mut cursor = playback().video();
    for i in [1, 0, 5, 4, 3, 2] {
        let event = &graph.displays()[i];
        let record = graph.action(event.trigger).unwrap().record;
        assert_eq!(analyzer_inputs::ingest::video_color(&session, record), None);
        let image = ready(cursor.decode_selection(
            &session,
            record,
            VideoSelection::Display(event.id),
            || false,
        ));
        let expected = (i % 2 == 0).then_some(VideoColor::new(1, 1, 1, true));
        assert_eq!(image.color.container(), expected, "display {i}");
    }
}

#[test]
fn a_sparse_sample_with_only_x1_has_no_direct_layer_colour() {
    const STREAM: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu");
    let key = &STREAM[2..291];
    let session = movie([key, &STREAM[525..544], key], false);
    let graph = session.presentation();
    assert_eq!(graph.pictures().len(), 5, "{:?}", session.diagnostics);
    let pic = &graph.pictures()[2];
    let record = graph.action(pic.producer).unwrap().record;
    assert_eq!(analyzer_inputs::ingest::video_color(&session, record), None);
    let image = ready(playback().video().decode_selection(
        &session,
        record,
        VideoSelection::Picture(pic.id),
        || false,
    ));
    assert_eq!(image.color.container(), None);
}

#[test]
fn implicit_release_uses_its_own_sample_entry_after_a_switch() {
    let key = &IVF[46..286];
    let session = movie([key, &IVF[300..530], key], true);
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), 3, "{:?}", session.diagnostics);
    assert_eq!(graph.displays()[1].trigger, graph.displays()[2].trigger);
    let mut cursor = playback().video();
    for i in [1, 2, 1, 0, 2] {
        let event = &graph.displays()[i];
        let record = graph.action(event.trigger).unwrap().record;
        let image = ready(cursor.decode_selection(
            &session,
            record,
            VideoSelection::Display(event.id),
            || false,
        ));
        let expected = if i == 2 {
            VideoColor::new(6, 6, 6, false)
        } else {
            VideoColor::new(1, 1, 1, true)
        };
        if i == 1 {
            let p = image.probe_pixel(0, 0).unwrap();
            assert_eq!([p.r, p.g, p.b], [105, 70, 0]);
        }
        assert_eq!(image.color.container(), Some(expected));
    }
}
