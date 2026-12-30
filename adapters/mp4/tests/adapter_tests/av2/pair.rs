//! AV2-ISOBMFF §3.5.1.1. Independently encoded 64 × 64 AVM lossless
//! sources. The monochrome frame has 16-pixel bars of 0, 85, 170 and 255.

#[path = "pair/reorder.rs"]
mod reorder;

use super::*;
use mp4_adapter::mux::{Av2AlphaEntry, Av2PairSample, Av2PairValidator, Av2RemuxEntry};
use mp4_formats::boxes::{Av2AlphaRole, HandlerType, moov::MovieInventory};

const COLOUR: &[u8] = &[
    0x01, 0x08, 0x0c, 0x04, 0x82, 0x0a, 0x55, 0xff, 0xf1, 0xc3, 0x9d, 0xd8, 0x46, 0xe0, 0x22, 0x22,
    0x10, 0xe2, 0x00, 0x00, 0x34, 0x02, 0xbf, 0x50, 0xf2, 0x0e, 0xd6, 0x4c, 0xce, 0x1d, 0x27, 0x4a,
    0xdb, 0x28, 0x9b, 0x9d, 0x76, 0x09, 0xaf, 0xe8, 0x47, 0xc4, 0x0c, 0xc1, 0xfd, 0xab, 0xa4, 0x20,
    0xdb, 0xa8,
];
const ALPHA: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x95, 0x7f, 0xfc, 0x61, 0xfb, 0xb0, 0x40, 0x88, 0x19, 0x10,
    0xe2, 0x00, 0x00, 0x34, 0x02, 0xbf, 0x51, 0x13, 0x9d, 0x76, 0x4c, 0xc7, 0xde, 0x39, 0xd2, 0xb3,
    0xc8, 0xe9, 0xb9, 0xd4, 0x1a, 0x4b, 0xbf, 0xe0,
];

// Three more AVM monochrome samples, this time a real reference chain.
// The last two pictures are both constant 128. Only the first has an SH.
const VARYING: &[u8] = include_bytes!("../../../../../codec/av2/tests/data/avm-alpha.obu");

fn entry(kind: Av2SampleEntryKind, alpha: bool) -> Bytes {
    let pixels: &[u8] = if alpha {
        &[0, 0, 0, 1, 1, 8, 0xa0]
    } else {
        &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80]
    };
    entry_with_pixels(kind, alpha, pixels)
}

fn entry_with_pixels(kind: Av2SampleEntryKind, alpha: bool, pixels: &[u8]) -> Bytes {
    let mut body = VisualSampleEntryHeader::new(64, 64)
        .encode_to_vec()
        .unwrap();
    let mut child = |name, data: &[u8]| body.extend(encode_raw_box(name, data).unwrap());
    child(FourCC::PIXI, pixels);
    let sequence = if alpha {
        &ALPHA[2..14]
    } else {
        child(FourCC::COLR, b"nclx\0\x02\0\x02\0\x02\0");
        &COLOUR[2..15]
    };
    match kind {
        Av02 => child(FourCC::AV2C, &[&[0, 0][..], sequence].concat()),
        Au02 => child(FourCC::AU2C, &[1, 15]),
    }
    encode_raw_box(kind.fourcc(), &body).unwrap()
}

struct Fixture {
    colour_entry: Av2RemuxEntry,
    alpha_entry: Av2AlphaEntry,
    header: MediaFrame,
    colour: &'static [u8],
    alpha: &'static [u8],
}

impl Fixture {
    fn new(colour: Av2SampleEntryKind, alpha: Av2SampleEntryKind) -> Self {
        let colour_entry = Av2RemuxEntry::decode_exact(entry(colour, false), 6).unwrap();
        let alpha_entry = Av2AlphaEntry::decode_exact(entry(alpha, true), 4).unwrap();
        let mut assembler = Av2TemporalAssembler::default();
        let colour = if colour == Av02 {
            assembler
                .install_external_parameters(2, &[Av2Obu::decode_exact(&COLOUR[2..15]).unwrap()])
                .unwrap();
            &COLOUR[15..]
        } else {
            &COLOUR[2..]
        };
        let unit = assembler
            .assemble_external_unit(100, Av2ObuStream::decode_exact(colour).unwrap().obus)
            .unwrap();
        let header = configuration(&unit);
        let alpha = if alpha == Av02 {
            &ALPHA[14..]
        } else {
            &ALPHA[2..]
        };
        Self {
            colour_entry,
            alpha_entry,
            header,
            colour,
            alpha,
        }
    }

    fn sample(&self, dts: u64, duration: u32) -> Av2PairSample<'_> {
        let raw = |payload, factor: u32| RemuxSample {
            sap_groups: None,
            visual_groups: None,
            payload: Bytes::from_static(payload),
            clock: SampleClock {
                timescale: NonZeroU32::new(1_000 * factor).unwrap(),
                dts: dts * u64::from(factor),
                composition_offset: 0,
                duration: duration * factor,
            },
            dts_ns: dts * 1_000_000,
            pts_ns: dts * 1_000_000,
            is_sync: true,
            presentation: None,
        };
        Av2PairSample {
            colour_entry: &self.colour_entry,
            colour_config: Some(&self.header),
            colour: raw(self.colour, 1),
            alpha_entry: &self.alpha_entry,
            alpha: raw(self.alpha, 90),
            end_of_bitstream: false,
        }
    }
}

#[test]
fn fourth_colour_survives_source_file_typed_and_paired_copy() {
    use super::remux::extents;
    use mp4_adapter::{demux::Av2AnnexBExtractor, mux::Av2FileRemuxEntry};

    // The third coded component carries the fourth colour (channel_idc 7).
    for kind in [Av02, Au02] {
        let raw = entry_with_pixels(kind, false, &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0xe0]);
        assert!(matches!(
            Av2AnnexBExtractor::decode_exact(raw.clone()),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        let mut f = Fixture::new(kind, kind);
        f.colour_entry = Av2RemuxEntry::decode_exact(raw.clone(), 6).unwrap();
        let entry = Av2FileRemuxEntry::decode_exact(raw.clone(), 6).unwrap();

        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        mux.write_av2_file_sample(&entry, None, 100, f.sample(0, 40).colour)
            .unwrap();
        mux.finish().unwrap();
        assert_eq!(extents(out.get_ref()), std::slice::from_ref(&raw));

        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        mux.write_av2_remux_config(&f.colour_entry, &f.header)
            .unwrap();
        mux.write_sample(&f.header, f.sample(0, 40).colour).unwrap();
        mux.finish().unwrap();
        assert_eq!(extents(out.get_ref()), std::slice::from_ref(&raw));

        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        mux.write_av2_pair(f.sample(0, 40)).unwrap();
        mux.finish().unwrap();
        assert_eq!(extents(out.get_ref()), [raw]);
    }
}

#[test]
fn paired_verbatim_copy_requires_an_unprojectable_but_valid_colour_declaration() {
    use mp4_adapter::track::av2_allows_colour_preview;
    use mp4_formats::boxes::Av2SourceEntry;

    for kind in [Av02, Au02] {
        let f = Fixture::new(kind, Au02);
        let entry = |ids: [u8; 3]| {
            let pixels = [&[0, 0, 0, 1, 3, 8, 8, 8][..], &ids].concat();
            let raw = entry_with_pixels(kind, false, &pixels);
            let source = Av2SourceEntry::decode_exact(raw.clone()).unwrap();
            let SampleEntry::Av2 { pixi, .. } = source.entry() else {
                unreachable!()
            };
            assert!(!av2_allows_colour_preview(pixi.as_ref()));
            Av2RemuxEntry::decode_exact(raw, 6).unwrap()
        };
        let unused = entry([0; 3]);
        let mut validator = Av2PairValidator::default();
        let mut output = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut output);
        let sample = |colour, config| Av2PairSample {
            colour_entry: colour,
            colour_config: config,
            ..f.sample(0, 40)
        };
        // No generic raw fallback, even with an independently decodable sample.
        assert!(matches!(
            validator.validate(sample(&f.colour_entry, None)),
            Err(Mp4AdapterError::Av2ConfigurationMismatch)
        ));
        for config in [None, Some(&f.header)] {
            assert!(matches!(
                validator.validate(sample(&unused, config)),
                Err(Mp4AdapterError::UnsupportedCodec(reason)) if reason.contains("every channel unused")
            ));
            assert!(mux.write_av2_pair(sample(&unused, config)).is_err());
        }
        let colour = entry([0x40, 0x60, 0xe0]);
        let bad = aac_config();
        assert!(validator.validate(sample(&colour, Some(&bad))).is_err());
        let swapped = || {
            let mut pair = sample(&colour, None);
            pair.alpha.payload = Bytes::from_static(&COLOUR[2..]);
            pair
        };
        assert!(validator.validate(swapped()).is_err());
        assert!(mux.write_av2_pair(swapped()).is_err());
        validator.validate(sample(&colour, None)).unwrap();
        mux.write_av2_pair(sample(&colour, None)).unwrap();
        // A later transport header cannot silently move this pair to a
        // named layer. Both validation and writing must allow a raw retry.
        let other = f.header.clone().with_video_layer(Some("other".into()));
        let next = |config| Av2PairSample {
            colour_entry: &colour,
            colour_config: config,
            ..f.sample(40, 40)
        };
        assert!(matches!(
            validator.validate(next(Some(&other))),
            Err(Mp4AdapterError::Av2ConfigurationMismatch)
        ));
        assert!(mux.write_av2_pair(next(Some(&other))).is_err());
        validator.validate(next(None)).unwrap();
        mux.write_av2_pair(next(None)).unwrap();
        mux.finish().unwrap();
        assert_eq!(
            super::remux::extents(output.get_ref()),
            [entry_with_pixels(
                kind,
                false,
                &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0xe0]
            )]
        );
    }
}

#[test]
fn a_single_fourth_colour_needs_a_matching_monochrome_raster() {
    let f = Fixture::new(Au02, Au02);
    let raw = entry_with_pixels(Au02, false, &[0, 0, 0, 1, 1, 8, 0xe0]);
    let colour = Av2RemuxEntry::decode_exact(raw.clone(), 6).unwrap();
    let sample = || Av2PairSample {
        colour_entry: &colour,
        colour_config: None,
        ..f.sample(0, 40)
    };
    let mut output = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut output);
    assert!(matches!(
        mux.write_av2_pair(sample()),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    let mut mono = sample();
    mono.colour.payload = Bytes::from_static(&ALPHA[2..]);
    mux.write_av2_pair(mono).unwrap();
    mux.finish().unwrap();
    assert_eq!(super::remux::extents(output.get_ref()), [raw]);
}

#[test]
fn sap_tables_are_per_plane_and_a_rejected_mask_cannot_change_the_colour_runs() {
    use super::sap::{assignment, runs};
    let fixture = Fixture::new(Av02, Au02);
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut preview = Av2PairValidator::default();
    for dts in [0, 40, 80] {
        let pair = |bad| {
            let mut p = fixture.sample(dts, 40);
            if dts != 40 || bad {
                p.colour.sap_groups = Some(assignment(Some(1), if bad { 3 } else { 1 }));
            }
            if dts >= 40 {
                p.alpha.sap_groups = Some(assignment(Some(if bad { 0x11 } else { 0 }), 2));
            }
            p
        };
        if dts == 40 {
            assert!(
                preview
                    .validate(pair(true))
                    .unwrap_err()
                    .to_string()
                    .contains("SAP target layer")
            );
            assert!(
                mux.write_av2_pair(pair(true))
                    .unwrap_err()
                    .to_string()
                    .contains("SAP target layer")
            );
        }
        preview.validate(pair(false)).unwrap();
        mux.write_av2_pair(pair(false)).unwrap();
    }
    preview.finish_with_presentation(None).unwrap();
    mux.finish().unwrap();
    let (_, movie) = init(&out.into_inner());
    let colour = &movie.tracks[0].mdia.minf.stbl;
    let mask = &movie.tracks[1].mdia.minf.stbl;
    assert_eq!(colour.sbgp, [runs(Some(1), &[(1, 1), (1, 0), (1, 1)])]);
    assert_eq!(mask.sbgp, [runs(Some(0), &[(1, 0), (2, 1)])]);
    for (table, value) in [(colour, 1), (mask, 2)] {
        assert_eq!(table.sgpd.len(), 1);
        assert_eq!(table.sgpd[0].entries.len(), 1);
        assert_eq!(table.sgpd[0].entries[0].payload[0], value);
    }
}

#[test]
fn paired_avm_samples_preserve_both_bindings_and_share_the_colour_vfr_clock() {
    for (colour, alpha) in [(Av02, Au02), (Au02, Av02), (Av02, Av02), (Au02, Au02)] {
        let fixture = Fixture::new(colour, alpha);
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        let mut preview = Av2PairValidator::default();
        for (dts, duration) in [(50, 40), (90, 65), (155, 20)] {
            preview.validate(fixture.sample(dts, duration)).unwrap();
            mux.write_av2_pair(fixture.sample(dts, duration)).unwrap();
        }
        let stats = mux.finish().unwrap();
        assert_eq!(stats.video_frames, 3);
        let wire = out.into_inner();
        assert_eq!(stats.bytes_written, wire.len() as u64);
        let (ftyp, movie) = init(&wire);
        assert!(ftyp.has_compatible_brand(FourCC::AV02));
        assert_eq!(movie.tracks.len(), 2);
        let links = movie.av2_alpha();
        let (_, moov) = extract_top_level_boxes(&wire)
            .into_iter()
            .find(|(t, _)| *t == FourCC::MOOV)
            .unwrap();
        let inventory = MovieInventory::read(moov.clone()).unwrap();
        for (i, role, handler, kind, data) in [
            (
                0,
                Av2AlphaRole::Colour,
                HandlerType::Video,
                colour,
                fixture.colour,
            ),
            (
                1,
                Av2AlphaRole::Auxiliary,
                HandlerType::AuxiliaryVideo,
                alpha,
                fixture.alpha,
            ),
        ] {
            let binding = links.get(i).unwrap();
            assert_eq!(binding.issue, None);
            assert_eq!(binding.role, role);
            assert_eq!(binding.related_tracks, [1 - i]);
            let t = &movie.tracks[i];
            assert_eq!(t.mdia.hdlr.handler_type, handler);
            assert!(t.edts.is_none());
            assert_eq!(t.mdia.mdhd.duration, 11_250);
            let stbl = &t.mdia.minf.stbl;
            assert_eq!(
                moov.slice(inventory.tracks[i].entries[0].range.clone()),
                entry(kind, i == 1)
            );
            assert_eq!(
                stbl.stts
                    .entries
                    .iter()
                    .map(|e| e.sample_delta)
                    .collect::<Vec<_>>(),
                [3600, 5850, 1800]
            );
            assert_eq!(stbl.stco.offsets.len(), 3);
            for offset in &stbl.stco.offsets {
                assert_eq!(&wire[*offset as usize..][..data.len()], data);
            }
        }
        assert!(Mp4Demuxer::open(Cursor::new(wire), Default::default()).is_err());
    }
}

#[test]
fn linked_tracks_bind_independent_x_ids_across_retries_and_description_changes() {
    use super::parameters::at_x;

    let f = Fixture::new(Au02, Au02);
    let next_colour = Av2RemuxEntry::decode_exact(entry(Au02, false), 7).unwrap();
    let next_alpha = Av2AlphaEntry::decode_exact(entry(Au02, true), 5).unwrap();
    let c5 = configuration(&parse_gray(&at_x(COLOUR, 5)));
    let c6 = configuration(&parse_gray(&at_x(COLOUR, 6)));
    let sample = |time, x, y| {
        let mut pair = f.sample(time, 40);
        pair.colour_config = Some(if x == 5 { &c5 } else { &c6 });
        pair.colour.payload = at_x(f.colour, x).into();
        pair.alpha.payload = at_x(f.alpha, y).into();
        if time >= 40 {
            pair.alpha_entry = &next_alpha;
        }
        if time >= 80 {
            pair.colour_entry = &next_colour;
        }
        pair
    };
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut validator = Av2PairValidator::default();
    // A failure on the second plane cannot bind the first one.
    for (time, x, y, valid) in [
        (0, 6, 5, false),
        (0, 5, 6, true),
        (40, 5, 5, false),
        (40, 5, 6, true),
        (80, 6, 6, false),
        (80, 5, 6, true),
    ] {
        let attempt = || {
            let mut pair = sample(time, x, y);
            if time == 0 && !valid {
                pair.alpha.is_sync = false;
            }
            pair
        };
        let result = validator.validate(attempt());
        assert_eq!(result.is_ok(), valid, "{time} X{x}/X{y}: {result:?}");
        assert_eq!(mux.write_av2_pair(attempt()).is_ok(), valid);
    }
    validator.finish_with_presentation(None).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 3);
    let wire = out.into_inner();
    let (_, movie) = init(&wire);
    for (track, expected, second) in [
        (&movie.tracks[0], at_x(f.colour, 5), 3),
        (&movie.tracks[1], at_x(f.alpha, 6), 2),
    ] {
        // Equal presentation instants from distinct 1 kHz / 90 kHz clocks.
        assert_eq!(track.mdia.mdhd.duration, 10_800);
        let table = &track.mdia.minf.stbl;
        assert_eq!(table.stsd.entries.len(), 2);
        assert_eq!(table.stsc.entries[1].first_chunk.get(), second);
        assert_eq!(table.stco.offsets.len(), 3);
        for &offset in &table.stco.offsets {
            assert_eq!(&wire[offset as usize..][..expected.len()], expected);
        }
    }
}

#[test]
fn alpha_depth_is_checked_on_the_actual_nonzero_x() {
    use mp4_adapter::track::validate_av2_paired_plane;

    let alpha = parse_gray(&super::parameters::at_x(ALPHA, 6));
    for depth in [8, 10] {
        let pixi = Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, depth, 0xa0][..]).unwrap();
        let result = validate_av2_paired_plane(Some(&pixi), &alpha, Av2AlphaRole::Auxiliary);
        assert_eq!(result.is_ok(), depth == 8);
    }
}

#[test]
fn a_typed_remux_binds_x_only_when_the_first_sample_commits() {
    use super::parameters::at_x;

    let f = Fixture::new(Au02, Au02);
    let second = Av2RemuxEntry::decode_exact(entry(Au02, false), 7).unwrap();
    let c5 = configuration(&parse_gray(&at_x(COLOUR, 5)));
    let c6 = configuration(&parse_gray(&at_x(COLOUR, 6)));
    let sample = |time, x| {
        let mut colour = f.sample(time, 40).colour;
        colour.payload = at_x(f.colour, x).into();
        colour
    };
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_av2_remux_config(&f.colour_entry, &c6).unwrap();
    assert!(mux.write_sample(&c6, sample(0, 5)).is_err());
    mux.write_av2_remux_config(&f.colour_entry, &c5).unwrap();
    mux.write_sample(&c5, sample(0, 5)).unwrap();
    assert!(matches!(
        mux.write_av2_remux_config(&second, &c6),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    mux.write_sample(&c5, sample(40, 5)).unwrap();
    mux.write_av2_remux_config(&second, &c5).unwrap();
    mux.write_sample(&c5, sample(80, 5)).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 3);
    let (_, movie) = init(out.get_ref());
    let table = &movie.tracks[0].mdia.minf.stbl;
    assert_eq!(table.stsd.entries.len(), 2);
    assert_eq!(table.stsc.entries[1].first_chunk.get(), 3);
}

#[test]
fn explicit_full_resolution_alpha_pairs_under_both_sample_entries() {
    use mp4_adapter::track::validate_av2_paired_plane;
    use mp4_formats::boxes::Av2AlphaRole::Auxiliary;

    let alpha = parse_gray(ALPHA);
    for kind in [Av02, Au02] {
        let fixture = Fixture::new(Av02, kind);
        // MPEG w25891 Table XX2 gives all six positions the same (0, 0)
        // offset for type 0. Reserved combinations cannot establish a grid.
        for grid in [0, 1, 2, 3, 4, 5, 6, 15, 0x10, 0x20, 0x40, 0xf0] {
            let raw = [0, 0, 0, 1, 1, 8, 0xa2, grid];
            let pixi = Av2PixelInformationBox::decode_exact(&raw[..]).unwrap();
            assert_eq!(pixi.encode_to_vec().unwrap(), raw);
            let plane = validate_av2_paired_plane(Some(&pixi), &alpha, Auxiliary);
            let entry = Av2AlphaEntry::decode_exact(entry_with_pixels(kind, true, &raw), 4);
            if grid <= 5 {
                assert_eq!(plane.unwrap(), Some((64, 64)));
                let entry = entry.unwrap();
                let mut pair = fixture.sample(0, 40);
                pair.alpha_entry = &entry;
                Av2PairValidator::default().validate(pair).unwrap();
            } else {
                assert!(plane.is_err());
                assert!(entry.is_err());
            }
        }
    }
}

#[test]
fn direct_channels_preserve_identity_and_cannot_stand_in_for_alpha() {
    use mp4_adapter::{
        mux::Av2FileRemuxEntry,
        track::{av2_allows_colour_preview, av2_unmapped_channels},
    };
    use mp4_formats::boxes::{Av2SourceEntry, PixelChannelId::*};

    let channels = Av2PixelInformationBox::decode_exact(
        &[
            0, 0, 0, 1, 8, 8, 8, 8, 8, 8, 8, 8, 8, 0xe0, 0x20, 0x40, 0x60, 0x80, 0, 0xc0, 0xa0,
        ][..],
    )
    .unwrap();
    assert!(av2_unmapped_channels(Some(&channels)).eq([FourthColour, Unused, Depth, Alpha]));
    assert!(av2_unmapped_channels(None).next().is_none());
    assert!(av2_allows_colour_preview(None));
    for (id, allowed) in [
        (Unused, false),
        (Unspecified, true),
        (FirstColour, true),
        (Alpha, false),
        (Depth, false),
        (FourthColour, false),
    ] {
        let pixels = [0, 0, 0, 1, 1, 8, (id as u8) << 5];
        let pixi = Av2PixelInformationBox::decode_exact(&pixels[..]).unwrap();
        assert_eq!(av2_allows_colour_preview(Some(&pixi)), allowed);
    }
    for kind in [Av02, Au02] {
        let alpha = entry(kind, true);
        let source = Av2SourceEntry::decode_exact(alpha.clone()).unwrap();
        assert!(matches!(
            decode_sample_entry(source.entry()),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        assert!(Av2FileRemuxEntry::decode_exact(alpha.clone(), 1).is_err());
        Av2AlphaEntry::decode_exact(alpha, 1).unwrap();

        for channels in [[0x40, 0x60, 0xc0], [0xa0, 0xc0, 0x20], [0xc0, 0xe0, 0]] {
            let pixels = [&[0, 0, 0, 1, 3, 8, 8, 8][..], &channels].concat();
            let raw = entry_with_pixels(kind, false, &pixels);
            assert!(Av2AlphaEntry::decode_exact(raw.clone(), 1).is_err());
            assert!(Av2RemuxEntry::decode_exact(raw.clone(), 1).is_err());
            assert!(Av2FileRemuxEntry::decode_exact(raw, 1).is_err());
        }
    }
}

#[test]
fn direct_depth_is_file_only_even_without_a_layer_configuration_record() {
    use super::remux::extents;
    use mp4_adapter::{demux::Av2AnnexBExtractor, mux::Av2FileRemuxEntry};
    use mp4_formats::boxes::Av2SourceEntry;

    for kind in [Av02, Au02] {
        let f = Fixture::new(kind, kind);
        // §3.2.3.2 only constrains an LCR if one is signalled. Reuse
        // the independent AVM monochrome raster, without any alpha link.
        let raw = entry_with_pixels(kind, true, &[0, 0, 0, 1, 1, 8, 0xc2, 0]);
        let source = Av2SourceEntry::decode_exact(raw.clone()).unwrap();
        assert!(matches!(
            decode_sample_entry(source.entry()),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        assert!(Av2AnnexBExtractor::decode_exact(raw.clone()).is_err());
        assert!(Av2AlphaEntry::decode_exact(raw.clone(), 1).is_err());
        assert!(Av2RemuxEntry::decode_exact(raw.clone(), 1).is_err());
        let entry = Av2FileRemuxEntry::decode_exact(raw.clone(), 1).unwrap();
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        let sample = || f.sample(0, 40).alpha;
        let config = configuration(&parse_gray(ALPHA));
        assert!(
            mux.write_av2_file_sample(&entry, Some(&config), 100, sample())
                .is_err()
        );
        if kind == Au02 {
            // An in-band switch cannot put a 4:2:0 picture in a single depth channel.
            assert!(
                mux.write_av2_file_sample(&entry, None, 100, f.sample(0, 40).colour)
                    .is_err()
            );
        }
        mux.write_av2_file_sample(&entry, None, 100, sample())
            .unwrap();
        mux.finish().unwrap();
        assert_eq!(extents(out.get_ref()), [raw]);
        let (_, data) = extract_top_level_boxes(out.get_ref())
            .into_iter()
            .find(|(kind, _)| *kind == FourCC::MDAT)
            .unwrap();
        assert_eq!(data.as_ref(), f.alpha);
        assert!(Mp4Demuxer::open(Cursor::new(out.get_ref()), Default::default()).is_err());
    }
}

#[test]
fn depth_declaration_follows_only_the_direct_layer() {
    use mp4_adapter::mux::{Av2FileRemuxEntry, Av2FileValidator};

    // AVM 1.0.0 --num-streams=2 --rawvideo reproduces each original
    // 64x64 raster (4096 and 6144 bytes), in either stream order.
    let sample = |first: &'static [u8], second: &'static [u8]| {
        let msdo = &include_bytes!("../../../../../codec/av2/tests/data/avm-x-restart.obu")[2..11];
        let mut peer = Av2ObuStream::decode_exact(&second[2..]).unwrap();
        for obu in &mut peer.obus {
            let h = obu.header();
            let header =
                Av2ObuHeader::try_new(h.obu_type, h.tlayer_id(), Some((h.mlayer_id(), 1))).unwrap();
            *obu = Av2Obu::try_new(header, obu.payload().clone()).unwrap();
        }
        let mut raw = Fixture::new(Au02, Au02).sample(0, 40).alpha;
        raw.payload = [msdo, &first[2..], &peer.encode_to_vec().unwrap()]
            .concat()
            .into();
        raw
    };
    let raw = entry_with_pixels(Au02, true, &[0, 0, 0, 1, 1, 8, 0xc0]);
    let entry = Av2FileRemuxEntry::decode_exact(raw, 1).unwrap();
    let mut state = Av2FileValidator::default();
    let bad = sample(COLOUR, ALPHA);
    assert!(matches!(
        state.validate(&entry, None, 10, &bad),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    let good = sample(ALPHA, COLOUR);
    state.validate(&entry, None, 10, &good).unwrap();
    state.finish().unwrap();
}

#[test]
fn auxiliary_selection_requires_the_declared_and_active_alpha_plane() {
    use mp4_adapter::{
        mux::{Av2FileRemuxEntry, Av2FileValidator},
        track::validate_av2_paired_plane,
    };
    use mp4_formats::boxes::Av2AlphaRole::Auxiliary;
    let f = Fixture::new(Av02, Au02);
    let pixi = Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0xa0][..]).unwrap();
    validate_av2_paired_plane(Some(&pixi), &parse_gray(ALPHA), Auxiliary).unwrap();
    assert!(validate_av2_paired_plane(Some(&pixi), &parse_gray(COLOUR), Auxiliary).is_err());
    assert!(Av2AlphaEntry::decode_exact(entry(Au02, false), 1).is_err());
    assert!(Av2AlphaEntry::decode_exact(entry(Av02, true), 0).is_err());
    assert!(Av2RemuxEntry::decode_exact(entry(Av02, true), 1).is_err());

    // §3.2.3.2. The only supplied embedded-layer description must
    // identify an auxiliary alpha layer. A depth layer is not a mask.
    let mut header = VARYING[2..52].to_vec();
    header[4] |= 8; // seq_lcr_id = 1
    let alpha = &[10, 0x40, 4, 0, 0x10, 1, 0x10, 0x10, 0, 8, 0x40][..];
    let depth = &[10, 0x40, 4, 0, 0x10, 1, 0x10, 0x10, 0x10, 8, 0x40][..];
    let texture = &[9, 0x40, 4, 0, 0x10, 1, 0x10, 0, 8, 0x40][..];
    let depth_entry = Av2FileRemuxEntry::decode_exact(
        entry_with_pixels(Au02, true, &[0, 0, 0, 1, 1, 8, 0xc0]),
        1,
    )
    .unwrap();
    let mut paired = Av2PairValidator::default();
    let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
    // Rejected replacements must not consume the first sample on either track.
    for lcr in [depth, texture, alpha] {
        let pair = || {
            let mut pair = f.sample(0, 40);
            pair.alpha.payload = [lcr, &header].concat().into();
            pair
        };
        let depth_result =
            Av2FileValidator::default().validate(&depth_entry, None, 100, &pair().alpha);
        assert_eq!(depth_result.is_ok(), lcr == depth, "{depth_result:?}");
        let result = paired.validate(pair());
        assert_eq!(result.is_ok(), lcr == alpha, "{result:?}");
        assert_eq!(mux.write_av2_pair(pair()).is_ok(), lcr == alpha);
    }
    paired.finish_with_presentation(None).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 1);
}

#[test]
fn both_visual_bounds_and_pixel_aspect_ratios_must_match_the_pictures() {
    let f = Fixture::new(Av02, Au02);
    let original = entry(Au02, true);
    let mut preview = Av2PairValidator::default();
    let mut small = original.to_vec();
    let header = VisualSampleEntryHeader::new(63, 64)
        .encode_to_vec()
        .unwrap();
    small[8..][..header.len()].copy_from_slice(&header);
    let small = Av2AlphaEntry::decode_exact(small.into(), 4).unwrap();
    let mut pair = f.sample(0, 40);
    pair.alpha_entry = &small;
    assert!(matches!(
        preview.validate(pair),
        Err(Mp4AdapterError::Av2SampleDimensions { .. })
    ));
    for (spacing, valid) in [(3, false), (2, true)] {
        let pasp = encode_raw_box(FourCC::PASP, &[0, 0, 0, spacing, 0, 0, 0, 2]).unwrap();
        let modified = encode_raw_box(FourCC::AU02, &[&original[8..], &pasp].concat()).unwrap();
        let alternate = Av2AlphaEntry::decode_exact(modified, 4).unwrap();
        let mut pair = f.sample(0, 40);
        pair.alpha_entry = &alternate;
        assert_eq!(preview.validate(pair).is_ok(), valid);
    }
}

#[test]
fn invalid_pairs_fail_preflight_and_do_not_open_the_file() {
    use mp4_adapter::matching_av2_sample_clocks;
    let f = Fixture::new(Av02, Au02);
    let mut preview = Av2PairValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let c = f.sample(50, 40).colour.clock;
    let a = f.sample(50, 40).alpha.clock;
    assert!(matching_av2_sample_clocks(c, a));
    let high = SampleClock {
        timescale: NonZeroU32::MAX,
        dts: u64::MAX - 1,
        duration: 1,
        composition_offset: i64::from(i32::MIN) + 1,
    };
    assert!(matching_av2_sample_clocks(high, high));
    for altered in [
        SampleClock {
            dts: a.dts + 1,
            ..a
        },
        SampleClock {
            duration: a.duration - 1,
            ..a
        },
        SampleClock {
            composition_offset: -1,
            ..a
        },
        SampleClock {
            timescale: NonZeroU32::MAX,
            ..a
        },
    ] {
        assert!(!matching_av2_sample_clocks(c, altered));
        let bad = || {
            let mut pair = f.sample(50, 40);
            pair.alpha.clock = altered;
            pair
        };
        assert!(preview.validate(bad()).is_err());
        assert!(mux.write_av2_pair(bad()).is_err());
    }
    for invalid in [
        SampleClock { duration: 0, ..c },
        SampleClock {
            composition_offset: i64::from(i32::MIN),
            ..c
        },
    ] {
        assert!(!matching_av2_sample_clocks(invalid, invalid));
    }
    let mut pair = f.sample(50, 40);
    pair.alpha.pts_ns += 1;
    assert!(mux.write_av2_pair(pair).is_err());
    let mut pair = f.sample(50, 40);
    pair.alpha.payload = Bytes::from_static(&COLOUR[2..]);
    assert!(mux.write_av2_pair(pair).is_err());
    let mut pair = f.sample(50, 40);
    pair.alpha.payload = Bytes::from_static(&ALPHA[14..]); // au02 missing its initial SH
    assert!(mux.write_av2_pair(pair).is_err());
    let mut pair = f.sample(50, 40);
    pair.colour.payload = Bytes::from_static(&COLOUR[15..COLOUR.len() - 1]);
    assert!(mux.write_av2_pair(pair).is_err());
    let mut pair = f.sample(50, 40);
    let audio = aac_config();
    pair.colour_config = Some(&audio);
    assert!(mux.write_av2_pair(pair).is_err());
    assert!(mux.finish().is_err());
    assert!(out.into_inner().is_empty());
    preview.validate(f.sample(50, 40)).unwrap();
    assert!(preview.validate(f.sample(91, 40)).is_err());
    preview.validate(f.sample(90, 40)).unwrap();
}

#[test]
fn distinct_physical_slots_do_not_collapse_and_audio_keeps_its_own_clock() {
    use mp4_adapter::mux::VideoPresentation;
    let f = Fixture::new(Au02, Av02);
    let other_colour = Av2RemuxEntry::decode_exact(entry(Au02, false), 2).unwrap();
    let other_alpha = Av2AlphaEntry::decode_exact(entry(Av02, true), 3).unwrap();
    let mut out = Cursor::new(Vec::new());
    let edit = VideoPresentation::try_new(20_000_000, 80_000_000).unwrap();
    let mut mux = Mp4Muxer::new(&mut out).with_video_presentation(edit);
    mux.write_frame(&aac_config()).unwrap();
    mux.write_frame(&aac_frame(0, ChannelLayout::Stereo))
        .unwrap();
    for i in 0..4 {
        let mut pair = f.sample(40 * i, 40);
        if i == 1 {
            pair.colour_entry = &other_colour;
        }
        if i == 2 {
            pair.alpha_entry = &other_alpha;
        }
        mux.write_av2_pair(pair).unwrap();
    }
    mux.write_frame(&aac_frame(21_333_333, ChannelLayout::Stereo))
        .unwrap();
    let stats = mux.finish().unwrap();
    assert_eq!((stats.video_frames, stats.audio_frames), (4, 2));
    let wire = out.into_inner();
    let (_, m) = init(&wire);
    let [c, a, audio] = m.tracks.as_slice() else {
        panic!()
    };
    assert_eq!(m.mvhd.next_track_id, 4);
    assert!(c.edts.is_some() && c.mdia.minf.stbl.ctts.is_none());
    assert_eq!(c.edts, a.edts);
    assert_eq!(c.mdia.mdhd, a.mdia.mdhd);
    assert_eq!(c.mdia.minf.stbl.ctts, a.mdia.minf.stbl.ctts);
    assert_eq!(audio.mdia.hdlr.handler_type, HandlerType::Audio);
    assert_eq!(audio.mdia.mdhd.timescale.get(), 48_000);
    assert!(audio.tref.is_none());
    for (track, second) in [(c, 2), (a, 3)] {
        let stbl = &track.mdia.minf.stbl;
        let [first, next] = stbl.stsd.entries.as_slice() else {
            panic!()
        };
        assert_eq!(first, next);
        assert_eq!(
            stbl.stsc
                .entries
                .iter()
                .map(|e| (e.first_chunk.get(), e.sample_description_index.get()))
                .collect::<Vec<_>>(),
            [(1, 1), (second, 2), (second + 1, 1)]
        );
    }
}

#[test]
fn a_file_cannot_switch_between_ordinary_and_paired_video() {
    let f = Fixture::new(Av02, Au02);
    let mut file = Mp4Muxer::new(Cursor::new(Vec::new()));
    file.write_av2_pair(f.sample(0, 40)).unwrap();
    assert!(file.write_frame(&f.header).is_err());
    assert!(
        file.write_frame(&video(parse_gray(COLOUR), STEP, STEP))
            .is_err()
    );
    assert!(
        file.write_av2_remux_config(&f.colour_entry, &f.header)
            .is_err()
    );
    assert!(
        file.write_sample(&f.header, f.sample(40, 40).colour)
            .is_err()
    );
    file.write_av2_pair(f.sample(40, 40)).unwrap();
    assert_eq!(file.finish().unwrap().video_frames, 2);
    let mut file = Mp4Muxer::new(Cursor::new(Vec::new()));
    file.write_av2_remux_config(&f.colour_entry, &f.header)
        .unwrap();
    assert!(file.write_av2_pair(f.sample(0, 40)).is_err());
    file.write_sample(&f.header, f.sample(0, 40).colour)
        .unwrap();
    assert_eq!(file.finish().unwrap().video_frames, 1);
}

#[test]
fn a_partial_auxiliary_transfer_cannot_be_finalized_or_retried() {
    use std::io::{Seek, SeekFrom, Write};
    #[derive(Default)]
    struct ShortAlpha(Cursor<Vec<u8>>);
    impl Write for ShortAlpha {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes == &ALPHA[14..] {
                return self.0.write(&bytes[..1]);
            }
            if bytes == &ALPHA[15..] {
                return Err(io::Error::other("short alpha"));
            }
            self.0.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    impl Seek for ShortAlpha {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }
    let f = Fixture::new(Av02, Av02);
    let mut io = ShortAlpha::default();
    let mut file = Mp4Muxer::new(&mut io);
    assert!(
        file.write_av2_pair(f.sample(0, 40))
            .unwrap_err()
            .to_string()
            .contains("short alpha")
    );
    assert!(file.write_av2_pair(f.sample(0, 40)).is_err());
    assert!(file.write_frame(&aac_config()).is_err());
    assert!(file.finish().is_err());
    assert!(
        io.0.into_inner()
            .ends_with(&[f.colour, &ALPHA[14..15]].concat())
    );
}

#[test]
fn a_failed_auxiliary_switch_keeps_the_previous_reference_and_both_offsets() {
    let f = Fixture::new(Av02, Au02);
    let other = Av2AlphaEntry::decode_exact(entry(Au02, true), 5).unwrap();
    let conflict = Av2AlphaEntry::decode_exact(entry(Av02, true), 4).unwrap();
    let sample = |i: usize| {
        let mut pair = f.sample(40 * i as u64, 40);
        pair.alpha.payload =
            Bytes::from_static([&VARYING[2..52], &VARYING[54..65], &VARYING[67..77]][i]);
        pair.alpha.is_sync = i == 0;
        pair
    };
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let mut preview = Av2PairValidator::default();
    assert!(preview.validate(sample(1)).is_err());
    preview.validate(sample(0)).unwrap();
    mux.write_av2_pair(sample(0)).unwrap();
    for entry in [&other, &conflict] {
        let bad = || Av2PairSample {
            alpha_entry: entry,
            ..sample(1)
        };
        assert!(preview.validate(bad()).is_err());
        assert!(mux.write_av2_pair(bad()).is_err());
    }
    let mut bad = sample(1);
    bad.alpha.is_sync = true;
    assert!(matches!(
        mux.write_av2_pair(bad),
        Err(Mp4AdapterError::Av2SyncMismatch)
    ));
    let mut bad = sample(1);
    bad.alpha.payload = Bytes::from_static(&VARYING[52..65]); // delimiter forbidden in a sample
    assert!(mux.write_av2_pair(bad).is_err());
    for i in [1, 2] {
        preview.validate(sample(i)).unwrap();
        mux.write_av2_pair(sample(i)).unwrap();
    }
    mux.finish().unwrap();
    let wire = out.into_inner();
    let (_, movie) = init(&wire);
    let colour = &movie.tracks[0].mdia.minf.stbl;
    let alpha = &movie.tracks[1].mdia.minf.stbl;
    assert!(colour.stss.is_none());
    assert_eq!(
        alpha.stss.as_ref().unwrap().sample_numbers,
        [NonZeroU32::MIN]
    );
    assert_eq!(alpha.stsd.entries.len(), 1);
    let (_, mdat) = extract_top_level_boxes(&wire)
        .into_iter()
        .find(|(kind, _)| *kind == FourCC::MDAT)
        .unwrap();
    assert_eq!(
        mdat,
        [
            f.colour,
            &VARYING[2..52],
            f.colour,
            &VARYING[54..65],
            f.colour,
            &VARYING[67..77]
        ]
        .concat()
    );
}

#[test]
fn standalone_file_samples_never_bypass_the_colour_and_alpha_association() {
    use mp4_adapter::{mux::Av2FileRemuxEntry, track::Av2PairLayout};
    use mp4_formats::boxes::TrackHeaderBox;
    let f = Fixture::new(Au02, Av02);
    let standalone = Av2FileRemuxEntry::decode_exact(entry(Au02, false), 6).unwrap();
    assert!(Av2FileRemuxEntry::decode_exact(entry(Av02, true), 4).is_err());
    let mut single = Mp4Muxer::new(Cursor::new(Vec::new()));
    single
        .write_av2_file_sample(&standalone, Some(&f.header), 100, f.sample(0, 40).colour)
        .unwrap();
    assert!(single.write_av2_pair(f.sample(40, 40)).is_err());
    single.finish().unwrap();
    let layout = Av2PairLayout::from(&TrackHeaderBox::default_video(1, 64, 64, 80));
    for configured in [false, true] {
        let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
        if configured {
            mux = mux.with_av2_pair_layout(layout);
            assert!(
                mux.write_av2_file_sample(&standalone, None, 100, f.sample(0, 40).colour)
                    .is_err()
            );
        }
        mux.write_av2_pair(f.sample(0, 40)).unwrap();
        assert!(
            mux.write_av2_file_sample(&standalone, None, 200, f.sample(40, 40).colour)
                .is_err()
        );
        mux.write_av2_pair(f.sample(40, 40)).unwrap();
        mux.finish().unwrap();
    }
}
