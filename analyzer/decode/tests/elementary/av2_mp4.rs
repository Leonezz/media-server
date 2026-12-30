//! An MP4 sample entry can describe several AV2 pictures and also trigger
//! output of a picture that belongs to an earlier description.
use super::{IVF, open, ready};
use analyzer_core::{AnalysisSession, VideoColor};
use analyzer_decode::playback;
use analyzer_playback::VideoSelection;
use codec_av2::lcr::Av2LcrAuxiliaryType as Auxiliary;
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
    open("color.mp4", movie_bytes(samples, switch, customize))
}

fn movie_bytes(
    samples: [&[u8]; 3],
    switch: bool,
    customize: impl FnOnce(&mut SampleEntry),
) -> Vec<u8> {
    // Keep the original brands and 40 ms clock. Give each sample a chunk.
    let (input, mut movie) = template();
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
    sample_bytes(input, movie, &[&samples])
}

fn template() -> (Bytes, MovieBox) {
    let input = analyzer_inputs::demo::build_edited_av2_mp4(&[], false);
    let start = input.windows(4).position(|b| b == b"moov").unwrap();
    let movie = MovieBox::decode_exact(input.slice(start + 4..)).unwrap();
    (input, movie)
}

fn sample_file(input: Bytes, movie: MovieBox, tracks: &[&[&[u8]]]) -> AnalysisSession {
    open("color.mp4", sample_bytes(input, movie, tracks))
}

fn sample_bytes(input: Bytes, mut movie: MovieBox, tracks: &[&[&[u8]]]) -> Vec<u8> {
    assert_eq!(tracks.len(), movie.tracks.len());
    let offset = movie.tracks[0].mdia.minf.stbl.stco.offsets[0];
    let ftyp = input.slice(..offset as usize - 8);
    let mut data = Vec::new();
    for (track, samples) in movie.tracks.iter_mut().zip(tracks) {
        let table = &mut track.mdia.minf.stbl;
        table.stco.offsets = samples
            .iter()
            .map(|sample| {
                let start = offset + data.len() as u64;
                data.extend_from_slice(sample);
                start
            })
            .collect();
        table.stsz.mode =
            SampleSizeMode::Variable(samples.iter().map(|s| s.len() as u32).collect());
    }
    let mdat = encode_raw_box(FourCC::MDAT, &data).unwrap();
    let moov = encode_box(FourCC::MOOV, &movie).unwrap();
    [ftyp.as_ref(), &mdat, &moov].concat()
}

fn point_movie(bytes: Vec<u8>, point: &str) -> AnalysisSession {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    InputOptions::default()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point(point).unwrap())
        .with_av2_complete_stream()
        .open_source(
            ByteSource::from_bytes("point.mp4", bytes.into()),
            formats::MP4,
        )
        .unwrap()
}

#[test]
fn av2_mp4_global_point_replay_does_not_cross_sample_descriptions() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    use mp4_formats::boxes::{Av2PixelInformationBox, TrackHeaderBox, VisualSampleEntryHeader};

    let [a, b, p, _] = super::independent_av2_units();
    // X1 repeats the same global OPS reset. Pixel replay may ignore it,
    // but never carries X0's reference across a sample-description switch.
    let reset = &[4, 0xc8, 31, 0x80, 0x40][..];
    for external in [false, true] {
        let (input, mut movie) = template();
        let track = &mut movie.tracks[0];
        track.tkhd = TrackHeaderBox::default_video(1, 128, 96, 120);
        let table = &mut track.mdia.minf.stbl;
        let (kind, config, key, peer) = if external {
            (
                Av2SampleEntryKind::Av02,
                Bytes::from([&[0, 2][..], reset, &a[2..26], &b[2..27]].concat()),
                &a[26..],
                &b[27..],
            )
        } else {
            (
                Av2SampleEntryKind::Au02,
                Bytes::from_static(&[7, 255]),
                &a[2..],
                &b[2..],
            )
        };
        table.stsd.entries = vec![SampleEntry::Av2 {
            visual: VisualSampleEntryHeader::new(128, 96),
            config: Av2CodecConfiguration::decode_with_exact(config, kind).unwrap(),
            pixi: external.then(|| {
                Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0x20][..]).unwrap()
            }),
            visual_ext: Default::default(),
            additional_colr: Vec::new(),
            pasp: None,
            btrt: None,
        }];
        table.stsc.entries[0].samples_per_chunk = 1;
        table.stss = Some(SyncSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_numbers: [1, 2].map(|n| NonZeroU32::new(n).unwrap()).to_vec(),
        });
        let peer = [reset, peer].concat();
        for switched in [false, true] {
            let mut movie = movie.clone();
            if switched {
                let table = &mut movie.tracks[0].mdia.minf.stbl;
                table.stsd.entries.push(table.stsd.entries[0].clone());
                table.stsc.entries.push(StscEntry {
                    first_chunk: NonZeroU32::new(3).unwrap(),
                    samples_per_chunk: 1,
                    sample_description_index: NonZeroU32::new(2).unwrap(),
                });
            }
            let bytes = sample_bytes(input.clone(), movie, &[&[key, &peer, &p[2..]]]);
            let source = ByteSource::from_bytes("point.mp4", bytes.into());
            let session = InputOptions::default()
                .with_av2_complete_stream()
                .open_source(source.clone(), formats::MP4);
            if switched {
                assert!(
                    session.is_err(),
                    "stale X0 reference survived a slot change"
                );
                let inspection = InputOptions::default()
                    .open_source(source, formats::MP4)
                    .unwrap();
                let pictures = inspection.presentation().pictures();
                // av02 retains a usable SH in the new slot, but no X0 references.
                // au02 cannot even activate an SH for the third sample.
                assert_eq!(pictures.len(), if external { 3 } else { 2 });
                if external {
                    let record = inspection
                        .presentation()
                        .action(pictures[2].producer)
                        .unwrap()
                        .record;
                    // The earlier X1 key is the nearest physical restart.
                    // It belongs to another description and cannot seed X0.
                    assert_eq!(
                        inspection.nearest_restart_before(record),
                        Some(
                            inspection
                                .presentation()
                                .action(pictures[1].producer)
                                .unwrap()
                                .record
                        )
                    );
                    assert!(
                        playback()
                            .video()
                            .decode_selection(
                                &inspection,
                                record,
                                VideoSelection::Picture(pictures[2].id),
                                || false
                            )
                            .frame()
                            .is_none()
                    );
                }
                continue;
            }
            let session = session.unwrap();
            let graph = session.presentation();
            let picture = &graph.pictures()[2];
            let id = graph.action(picture.producer).unwrap().record;
            let mut cursor = playback().video();
            let image = ready(cursor.decode_selection(
                &session,
                id,
                VideoSelection::Picture(picture.id),
                || false,
            ));
            assert_eq!(image.planes.as_u8().unwrap()[0][0], 16);
            let uses = cursor
                .scan_pictures(&session, id, || false)
                .unwrap()
                .unwrap();
            assert_eq!(uses[0].references, [graph.pictures()[0].id]);
        }
    }
}

#[test]
fn av2_mp4_point_replays_across_an_excluded_sample_and_rebinds_on_slot_changes() {
    use mp4_formats::boxes::{Av2PixelInformationBox, TrackHeaderBox, VisualSampleEntryHeader};
    const SCALED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    const DUAL: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");

    let key = [&DUAL[58..102], &DUAL[135..180]].concat();
    let mut narrow = DUAL[2..180].to_vec();
    narrow[22..24].copy_from_slice(&[8, 0x80]);

    // AVM 1.0.0 --all-layers --rawvideo, concatenating independent
    // decodes at sample entry changes. Both descriptions use OPS id 1.
    for (point, samples, switch, count, sha) in [
        (
            "0:0:0",
            [&SCALED[2..168], &SCALED[170..278], &SCALED[280..]],
            false,
            2,
            "cd48bd0c77971288dbe7c5f5a06e41105e43a6845d02f6ccc2cc77d96c92bf97",
        ),
        (
            "31:1:0",
            [&key[..], &narrow, &key],
            true,
            8,
            "fca460e5455d726b180795f9305696058d4f6812442e5c0088dbc1048dd499da",
        ),
    ] {
        let (input, mut movie) = template();
        let track = &mut movie.tracks[0];
        track.tkhd = TrackHeaderBox::default_video(1, 64, 64, 120);
        let table = &mut track.mdia.minf.stbl;
        let entry = |kind, bytes| SampleEntry::Av2 {
            visual: VisualSampleEntryHeader::new(64, 64),
            config: Av2CodecConfiguration::decode_with_exact(bytes, kind).unwrap(),
            pixi: (kind == Av2SampleEntryKind::Av02).then(|| {
                Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0x20][..]).unwrap()
            }),
            visual_ext: Default::default(),
            additional_colr: Vec::new(),
            pasp: None,
            btrt: None,
        };
        table.stsd.entries = vec![entry(
            Av2SampleEntryKind::Au02,
            Bytes::from_static(&[7, 255]),
        )];
        table.stsc.entries[0].samples_per_chunk = 1;
        if switch {
            table.stsd.entries.insert(
                0,
                entry(
                    Av2SampleEntryKind::Av02,
                    Bytes::from([&[0, 5][..], &DUAL[2..58], &DUAL[102..135]].concat()),
                ),
            );
            table.stss = None;
            table
                .stsc
                .entries
                .extend([(2, 2), (3, 1)].map(|(chunk, slot)| StscEntry {
                    first_chunk: NonZeroU32::new(chunk).unwrap(),
                    samples_per_chunk: 1,
                    sample_description_index: NonZeroU32::new(slot).unwrap(),
                }));
        }
        let bytes = sample_bytes(input, movie, &[&samples]);
        let session = point_movie(bytes, point);
        super::verify_av2_point(&session, count, sha);
        if !switch {
            // T0 → T1 → T0. The second selected picture uses only the
            // first, including on a new analysis cursor.
            let graph = session.presentation();
            let target = &graph.pictures()[1];
            let record = graph.action(target.producer).unwrap().record;
            let key = graph.action(graph.pictures()[0].producer).unwrap().record;
            let excluded = session
                .frames
                .iter()
                .find(|f| key < f.id && f.id < record)
                .unwrap()
                .id;
            assert!(!graph.allows_record_preview(excluded));
            let mut warm = playback().video();
            assert_eq!(
                warm.scan_pictures(&session, key, || false)
                    .unwrap()
                    .unwrap()
                    .len(),
                1
            );
            for scan in [&mut warm, &mut playback().video()] {
                assert!(
                    scan.scan_pictures(&session, excluded, || false)
                        .unwrap()
                        .unwrap()
                        .is_empty()
                );
                let uses = scan
                    .scan_pictures(&session, record, || false)
                    .unwrap()
                    .unwrap();
                assert_eq!(uses.len(), 1);
                assert_eq!(uses[0].picture, target.id);
                assert!(
                    uses[0]
                        .references
                        .iter()
                        .copied()
                        .eq([graph.pictures()[0].id])
                );
            }
        }
    }
}

fn open_gop(
    external: bool,
    alpha: bool,
    edit: impl FnOnce(&mut MovieBox, &mut [Vec<&'static [u8]>]),
) -> AnalysisSession {
    use mp4_formats::boxes::{
        Av2PixelInformationBox, CompositionOffsetBox, CttsEntries, CttsEntryV1, HandlerType,
        TrackHeaderBox, TrackReferenceBox, TrackReferenceTypeBox, VisualSampleEntryHeader,
    };
    const DATA: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-fwd.obu");
    const MASK: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-fwd-mono.obu");
    let (input, mut movie) = template();
    movie.mvhd.duration = 440;
    let track = &mut movie.tracks[0];
    track.tkhd = TrackHeaderBox::default_video(1, 64, 64, 440);
    track.mdia.mdhd.duration = 440;
    let table = &mut track.mdia.minf.stbl;
    // AV2-ISOBMFF §3.3.5. No closed key in this track. Seven leading
    // samples have a CTS before the OLK. P19 is decoded before P17/18.
    let times = [280, 120, 40, 0, 80, 200, 160, 240, 400, 320, 360];
    table.stss = Some(SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: vec![],
    });
    table.stsc.entries[0].samples_per_chunk = 1;
    table.stts.entries[0].sample_count = times.len() as u32;
    table.ctts = Some(CompositionOffsetBox {
        full_header: FullBoxHeader::new(1, 0),
        entries: CttsEntries::V1(
            times
                .iter()
                .enumerate()
                .map(|(i, t)| CttsEntryV1 {
                    sample_count: 1,
                    sample_offset: t - 40 * i as i32,
                })
                .collect(),
        ),
    });
    if alpha {
        let mut mask = track.clone();
        mask.tkhd = TrackHeaderBox::default_video(2, 64, 64, 440);
        mask.mdia.hdlr.handler_type = HandlerType::AuxiliaryVideo;
        mask.tref = Some(TrackReferenceBox {
            references: vec![TrackReferenceTypeBox {
                reference_type: FourCC::CDSC,
                track_ids: vec![1],
            }],
        });
        movie.tracks.push(mask);
        movie.mvhd.next_track_id = 3;
    }
    let mut runs = vec![];
    for (track, (data, sh_end, starts)) in movie.tracks.iter_mut().zip([
        (
            DATA,
            326,
            [300, 463, 486, 506, 520, 536, 554, 569, 584, 626, 644, 651],
        ),
        (
            MASK,
            277,
            [252, 410, 428, 445, 461, 470, 483, 496, 510, 535, 549, 556],
        ),
    ]) {
        let SampleEntry::Av2 {
            config,
            visual,
            visual_ext,
            pixi,
            ..
        } = &mut track.mdia.minf.stbl.stsd.entries[0]
        else {
            unreachable!()
        };
        *visual = VisualSampleEntryHeader::new(64, 64);
        if track.tref.is_some() {
            *pixi =
                Some(Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0xa0][..]).unwrap());
            visual_ext.colr = None;
        } else {
            visual_ext.colr = Some(ColourInformationBox {
                colour_type: ColourType::Nclx {
                    colour_primaries: 2,
                    transfer_characteristics: 2,
                    matrix_coefficients: 2,
                    full_range_flag: false,
                },
            });
        }
        let mut samples: Vec<_> = starts.windows(2).map(|w| &data[w[0] + 2..w[1]]).collect();
        // Strip the TD for both entries and move the SH to av2C for av02.
        *config = if external {
            samples[0] = &data[sh_end..starts[1]];
            Av2CodecConfiguration::decode_with_exact(
                Bytes::from([&[0, 0][..], &data[starts[0] + 2..sh_end]].concat()),
                Av2SampleEntryKind::Av02,
            )
            .unwrap()
        } else {
            Av2CodecConfiguration::decode_with_exact(
                Bytes::from_static(&[7, 255]),
                Av2SampleEntryKind::Au02,
            )
            .unwrap()
        };
        runs.push(samples);
    }
    edit(&mut movie, &mut runs);
    sample_file(
        input,
        movie,
        &runs.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    )
}

#[test]
fn discarded_leading_samples_still_require_matching_planes_and_decode_times() {
    use analyzer_inputs::{MovieInventory, TrackId};
    use mp4_formats::boxes::{CttsEntries, SttsEntry};
    // The unmodified movie aligns again after these two durations. A decoder
    // checking only the visible suffix would associate the wrong samples.
    let gap = open_gop(true, true, |movie, _| {
        movie.tracks[1].mdia.minf.stbl.stts.entries = [(1, 40), (1, 41), (1, 39), (8, 40)]
            .into_iter()
            .map(|(sample_count, sample_delta)| SttsEntry {
                sample_count,
                sample_delta,
            })
            .collect();
    });
    let one_sided = open_gop(false, true, |_, runs| {
        // The alpha stream reaches a regular TU one sample earlier.
        runs[1][7] = runs[1][8];
    });
    let marker = open_gop(true, true, |movie, _| {
        let offsets = &mut movie.tracks[0]
            .mdia
            .minf
            .stbl
            .ctts
            .as_mut()
            .unwrap()
            .entries;
        let CttsEntries::V1(entries) = offsets else {
            unreachable!()
        };
        // A leading sample still signals output for sequential decoding.
        entries[3].sample_offset = i32::MIN;
    });
    for s in [gap, one_sided, marker] {
        let link = s.mp4_av2_alpha(TrackId(0)).unwrap();
        assert!(link.valid);
        for row in s.frames.iter().filter(|f| f.track_id == TrackId(0)) {
            assert!(link.auxiliary_sample(row.id).is_none());
            assert!(!analyzer_inputs::record_preview_compatible(&s, row));
        }
    }
}

#[test]
fn ras_entry_in_a_non_sync_mp4_sample_uses_local_or_external_headers() {
    use sha2::{Digest, Sha256};
    const DATA: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-ras-start.obu");
    for external in [false, true] {
        let s = open_gop(external, false, |movie, runs| {
            movie.mvhd.duration = 80;
            let track = &mut movie.tracks[0];
            track.tkhd.duration = 80;
            track.mdia.mdhd.duration = 80;
            let table = &mut track.mdia.minf.stbl;
            table.stts.entries[0].sample_count = 2;
            table.ctts = None;
            // The initial key stays outside this file. Strip both TDs.
            runs[0] = vec![&DATA[117..164], &DATA[166..]];
            if external {
                let SampleEntry::Av2 { config, .. } = &mut table.stsd.entries[0] else {
                    unreachable!()
                };
                *config = Av2CodecConfiguration::decode_with_exact(
                    Bytes::from([&[0, 0][..], &DATA[117..141]].concat()),
                    Av2SampleEntryKind::Av02,
                )
                .unwrap();
                runs[0][0] = &DATA[141..164];
            }
        });
        let graph = s.presentation();
        assert_eq!(
            graph.displays().len(),
            2,
            "external={external} {:?}",
            s.diagnostics
        );
        let first = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut hash = Sha256::new();
        for (display, pts) in graph.displays().iter().zip([0, 40]) {
            let trigger = graph.action(display.trigger).unwrap().record;
            assert_eq!(s.nearest_keyframe_before(trigger), None);
            assert_eq!(s.nearest_restart_before(trigger), Some(first));
            let pic = ready(playback().video().decode_selection(
                &s,
                trigger,
                VideoSelection::Display(display.id),
                || false,
            ));
            assert_eq!(pic.pts_ms, pts);
            for plane in pic.planes.as_u8().unwrap() {
                hash.update(plane);
            }
        }
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "96cd91f45f2a5aaee7624926f6dd506e307fd80a9bd6d72e186797c906457087"
        );
    }
}

#[test]
fn open_key_with_leading_samples_replays_with_both_parameter_sources() {
    use analyzer_inputs::{MovieInventory, TrackId};
    use sha2::{Digest, Sha256};
    for (external, paired) in [(false, false), (true, false), (true, true), (false, true)] {
        let s = open_gop(external, paired, |_, _| {});
        let records = s
            .frames
            .iter()
            .filter(|f| f.track_id == TrackId(0))
            .filter(|f| f.kind == analyzer_inputs::FrameKind::VideoDelta)
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 11);
        for row in &records[1..8] {
            assert!(!row.is_corrupted);
            assert!(!analyzer_inputs::record_preview_compatible(&s, row));
            assert!(s.mp4_av2_preview_alpha(row.id).is_none());
        }
        let graph = s.presentation();
        let events: Vec<_> = graph
            .displays()
            .iter()
            .filter(|e| graph.action(e.trigger).unwrap().track == TrackId(0))
            .collect();
        assert_eq!(events.len(), 4, "{external}/{paired} {:?}", s.diagnostics);
        let first = s.display_clock_record(events[0].id).unwrap();
        let mut hash = Sha256::new();
        let mut opacity = Sha256::new();
        for (display, pts) in events.iter().zip([280, 320, 360, 400]) {
            let record = graph.action(display.trigger).unwrap().record;
            assert_eq!(s.nearest_keyframe_before(record), None);
            assert_eq!(s.nearest_restart_before(record), Some(first));
            let owner = s.display_clock_record(display.id).unwrap();
            assert_eq!(
                s.mp4_av2_preview_alpha(owner).is_some(),
                paired,
                "owner={owner:?} ext={external} {:?}",
                s.diagnostics
            );
            let decoded = ready(playback().video().decode_selection(
                &s,
                record,
                VideoSelection::Display(display.id),
                || false,
            ));
            assert_eq!(decoded.pts_ms, pts);
            for plane in decoded.planes.as_u8().unwrap() {
                hash.update(plane);
            }
            if paired {
                let (depth, alpha) = decoded.planes.alpha().unwrap();
                assert_eq!(depth, 8);
                opacity.update(
                    alpha
                        .iter()
                        .copied()
                        .map(|v| u8::try_from(v).unwrap())
                        .collect::<Vec<_>>(),
                );
            }
        }
        // avmdec --rawvideo, cold starts at the OLK in each stream.
        assert_eq!(
            format!("{:x}", hash.finalize()),
            "cc7a266a812a4f02c5df8008680d5e23d72f374ffd9a4efdef76b46f5437adb6"
        );
        if paired {
            assert_eq!(
                format!("{:x}", opacity.finalize()),
                "b07245fb9dd948482a28547c9e17726179ec1aec74bdbd007a88ce453aea82be"
            );
        }
    }
}

// AVM 1.0.0 scalable_encoder with a replacement LCR. The Y planes of
// the second picture of each pair are the auxiliary reference, decoded
// independently with avmdec --all-layers --i420 --output-bit-depth=8.
fn auxiliary_movie(out_of_band: bool, omit_last_mask: bool, role: Auxiliary) -> AnalysisSession {
    use mp4_formats::boxes::{Av2PixelInformationBox, VisualSampleEntryHeader};
    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let aux = role.as_u8() << 4;
    let lcr: &[u8] = &[
        13, 0x40, 4, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, aux, 0x1c, 0x40,
    ];
    let tu = [lcr, &TIP[8..86]].concat();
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
                Bytes::from([&[0, 2][..], lcr, &TIP[8..42]].concat()),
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
fn av2_auxiliary_lcr_keeps_the_texture_as_the_default_without_applying_alpha() {
    use analyzer_playback::ChannelView;

    // AVM 1.0.0, pair 2 at (50,32). The top M-layer is a different picture.
    for out_of_band in [false, true] {
        for role in [Auxiliary::Depth, Auxiliary::Segmentation] {
            let session = auxiliary_movie(out_of_band, false, role);
            let graph = session.presentation();
            let events = graph.displays();
            assert_eq!(events.len(), 6, "{:?}", session.diagnostics);
            let record = graph.action(events[2].trigger).unwrap().record;
            let mut decoder = playback().video();
            for (selection, expected, texture) in [
                (VideoSelection::Default, 168, true),
                (VideoSelection::Display(events[3].id), 166, false),
                (
                    VideoSelection::Picture(events[3].target.unwrap()),
                    166,
                    false,
                ),
                (VideoSelection::Display(events[2].id), 168, true),
            ] {
                let image = ready(decoder.decode_selection(&session, record, selection, || false));
                let pixel = image.probe_pixel(50, 32).unwrap();
                assert_eq!(pixel.luma_y, expected);
                assert_eq!(pixel.rgb.is_some(), texture);
                assert_eq!(image.matrix().is_some(), texture);
                assert_eq!(image.to_rgba(ChannelView::Rgb).is_some(), texture);
                if !texture {
                    assert_eq!((pixel.chroma_u, pixel.chroma_v), (202, 78));
                    assert!(image.to_rgba(ChannelView::LumaY).is_some());
                    assert!(image.to_rgba(ChannelView::ChromaU).is_some());
                }
                assert!(image.planes.alpha().is_none());
            }
            let thumbnail = ready(
                playback()
                    .video()
                    .decode_thumbnail(&session, record, || false),
            );
            let pixel = thumbnail.probe_pixel(50, 32).unwrap();
            assert_eq!(pixel.luma_y, 168);
            assert!(pixel.rgb.is_some());
        }
    }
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
        let session = auxiliary_movie(external, false, Auxiliary::Alpha);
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

fn sparse_alpha_file(mask: Option<u8>, external: bool, copies: bool) -> Vec<u8> {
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
    // Global OPS 1, point 0. Only X varies, with T0/M0 in each stream.
    let x = mask.unwrap_or_default();
    let set = [12, 0xc8, 31, 9, 0, 0, 5, 0, 0, 0, x >> 1, x << 7, 0x40];
    let ops = if mask.is_some() { &set[..] } else { &[] };
    let samples = if external && !copies {
        out
    } else {
        [a, b, c].map(|s| [&s[..11], ops, &s[11..]].concat())
    };
    movie_bytes(samples.each_ref().map(Vec::as_slice), false, |entry| {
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
            // Store the MSDO, optional OPS and three LCR/SH pairs in av2C.
            *config = Av2CodecConfiguration::decode_with_exact(
                Bytes::from(
                    [
                        &[0, 6 + u8::from(mask.is_some())][..],
                        &a[..11],
                        ops,
                        &a[11..43],
                        &a[261..298],
                        &a[313..350],
                    ]
                    .concat(),
                ),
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
    })
}

#[test]
fn embedded_alpha_resolves_sparse_outputs_without_guessing_between_two_masks() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane, presentation::AuxiliaryPlane};
    use analyzer_playback::DecodeState;
    for external in [false, true] {
        let s = open("color.mp4", sparse_alpha_file(None, external, false));
        let g = s.presentation();
        let d = g.displays();
        assert_eq!(d.len(), 7, "{:?}", s.diagnostics);
        let first = g.action(d[0].trigger).unwrap().record;
        assert_eq!(
            s.mp4_av2_plane(d[0].id),
            Mp4Av2Plane::MissingOrAmbiguousOpacity
        );
        for mask in [&d[1], &d[2]] {
            assert_eq!(
                s.mp4_av2_plane(mask.id),
                Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Alpha)
            );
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
fn a_global_point_can_select_one_of_two_embedded_alpha_layers() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane};
    use analyzer_playback::DecodeState;
    const POINT: &str = "31:1:0";

    for (external, copies) in [(false, false), (true, false), (true, true)] {
        // AVM 1.0.0 --select-ops=1,0. Each point keeps X0 and exactly one
        // mask. The other mask is the only opacity in one later sample.
        for (x, kept, value, later, hole) in [(3, 0, 0, 2, 4), (5, 1, 191, 3, 2)] {
            let bytes = sparse_alpha_file(Some(x), external, copies);
            let original = open("color.mp4", bytes.clone());
            assert_eq!(
                original.mp4_av2_plane(original.presentation().displays()[0].id),
                Mp4Av2Plane::MissingOrAmbiguousOpacity
            );
            let s = point_movie(bytes, POINT);
            let g = s.presentation();
            let d = g.displays();
            assert_eq!(d.len(), 5, "{:?}", s.diagnostics);
            let record = |i: usize| g.action(d[i].trigger).unwrap().record;
            let binding = s.mp4_av2_embedded_alpha(record(0)).unwrap();
            assert_eq!((binding.pairs.len(), binding.opacity.len()), (2, 2));
            assert_eq!(
                g.action_for_unit(binding.opacity[kept]).unwrap().id,
                d[1].trigger
            );
            assert!(g.action_for_unit(binding.opacity[1 - kept]).is_none());
            let mut cursor = playback().video();
            assert_eq!(
                s.mp4_av2_plane(d[hole].id),
                Mp4Av2Plane::MissingOrAmbiguousOpacity
            );
            assert!(matches!(
                cursor.decode_thumbnail(&s, record(hole), || false),
                DecodeState::Undecodable { .. }
            ));
            for i in [0, later, 0] {
                assert!(analyzer_inputs::record_preview_compatible(
                    &s,
                    s.frame(record(i)).unwrap()
                ));
                assert_eq!(
                    s.mp4_av2_plane(d[i].id),
                    Mp4Av2Plane::Colour {
                        opacity: d[i + 1].id
                    }
                );
                for image in [
                    ready(cursor.decode_selection(
                        &s,
                        record(i),
                        VideoSelection::Display(d[i].id),
                        || false,
                    )),
                    ready(playback().video().decode_thumbnail(&s, record(i), || false)),
                ] {
                    let (depth, alpha) = image.planes.alpha().unwrap();
                    assert_eq!((depth, alpha.len()), (8, 128 * 96));
                    assert!(alpha.iter().all(|&v| v == value));
                }
            }
        }
    }
    // Zero or two retained masks still cannot identify one opacity.
    for x in [1, 7] {
        let s = point_movie(sparse_alpha_file(Some(x), true, false), POINT);
        assert_eq!(
            s.mp4_av2_plane(s.presentation().displays()[0].id),
            Mp4Av2Plane::MissingOrAmbiguousOpacity
        );
    }
}

#[test]
fn missing_embedded_alpha_does_not_reuse_a_mask_or_silently_turn_opaque() {
    use analyzer_inputs::MovieInventory;
    use analyzer_playback::DecodeState;
    for external in [false, true] {
        let session = auxiliary_movie(external, true, Auxiliary::Alpha);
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
                assert_eq!((p.luma_y, p.rgb.unwrap()), (191, [204; 3]));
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
fn a_special_channel_follows_its_direct_picture_across_a_description_switch() {
    use analyzer_inputs::{record_actions_compatible, record_preview_compatible};
    use analyzer_playback::{ChannelView, DecodeState};
    use mp4_formats::boxes::Av2PixelInformationBox;

    let key = &IVF[46..286];
    for (last, rgb) in [
        (0, false),
        (0x20, true),
        (0x80, true),
        (0xa0, false),
        (0xc0, false),
        (0xe0, false),
    ] {
        let session = movie_with([key, &IVF[300..530], key], true, |entry| {
            let SampleEntry::Av2 { pixi, .. } = entry else {
                unreachable!()
            };
            *pixi = Some(
                Av2PixelInformationBox::decode_exact(Bytes::from(vec![
                    0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, last,
                ]))
                .unwrap(),
            );
        });
        let graph = session.presentation();
        let events = graph.displays();
        assert_eq!(
            events.len(),
            3,
            "channel {last:x}: {:?}",
            session.diagnostics
        );
        assert_eq!(events[1].trigger, events[2].trigger);
        let mut cursor = playback().video();
        if last == 0xa0 {
            // A colour track claiming an alpha channel is already an
            // inconsistent track-level declaration. Component inspection
            // must not silently detach the track from its association.
            let event = &events[0];
            let id = graph.action(event.trigger).unwrap().record;
            assert!(!record_preview_compatible(
                &session,
                session.frame(id).unwrap()
            ));
            assert!(matches!(
                cursor.decode_selection(
                    &session,
                    id,
                    VideoSelection::Picture(event.target.unwrap()),
                    || false
                ),
                DecodeState::Undecodable { .. }
            ));
            continue;
        }
        for i in [1, 2, 0, 2, 1] {
            let event = &events[i];
            let id = graph.action(event.trigger).unwrap().record;
            let frame = session.frame(id).unwrap();
            let mapped = rgb || i == 2;
            let image = ready(cursor.decode_selection(
                &session,
                id,
                VideoSelection::Display(event.id),
                || false,
            ));
            assert_eq!(image.matrix().is_some(), mapped);
            assert_eq!(image.probe_pixel(0, 0).unwrap().rgb.is_some(), mapped);
            assert_eq!(image.to_rgba(ChannelView::Rgb).is_some(), mapped);
            assert!(image.to_bgra(ChannelView::ChromaV).is_some());
            assert!(record_actions_compatible(&session, frame));
            // The second display is released by a record whose own last
            // display already uses the new sample entry.
            let default_mapped = rgb || i != 0;
            assert_eq!(record_preview_compatible(&session, frame), default_mapped);
            assert_eq!(cursor.supports_thumbnail(&session, id), default_mapped);
            let thumb = cursor.decode_thumbnail(&session, id, || false);
            if default_mapped {
                assert!(ready(thumb).matrix().is_some());
            } else {
                assert!(matches!(thumb, DecodeState::Undecodable { .. }));
            }
        }
    }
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
            assert_eq!(p.rgb.unwrap(), [105, 70, 0]);
        }
        assert_eq!(image.color.container(), Some(expected));
    }
}
