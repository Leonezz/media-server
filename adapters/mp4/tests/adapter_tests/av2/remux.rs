//! Copy genuine SVT media from a fragmented source to a local file.
//! Keep extended headers and valid, non-minimal OBU length fields.

#[path = "remux/file.rs"]
mod file;

use super::*;
use mp4_adapter::mux::Av2RemuxEntry;
use mp4_formats::boxes::{Av2SourceEntry, moov::MovieInventory};
use std::sync::Arc;

pub(super) fn source(kind: Av2SampleEntryKind, properties: bool) -> Bytes {
    let mut header = VisualSampleEntryHeader::new(128, 96);
    header.compressor_name[..6].copy_from_slice(b"\x05SVT-2");
    let mut body = header.encode_to_vec().unwrap();
    let mut child = |name, data: &[u8]| {
        body.extend(encode_raw_box(name, data).unwrap());
    };
    if properties {
        child(FourCC::COLR, b"prof\x01\x02ICC-private");
        child(FourCC::PASP, &[0, 0, 0, 4, 0, 0, 0, 3]);
        child(FourCC::BTRT, &[0, 0, 2, 0, 0, 2, 3, 4, 0, 1, 2, 3]);
        child(
            FourCC::PIXI,
            &[
                0, 0, 0, 1, 3, 8, 8, 8, 0x41, b'Y', 0, 0x62, 0x22, 0x82, 0x22,
            ],
        );
        child(FourCC::COLR, b"nclx\0\x09\0\x10\0\x09\x80");
    } else if kind == Av02 {
        child(FourCC::PIXI, &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80]);
        child(FourCC::COLR, b"nclx\0\x02\0\x02\0\x02\0");
    }
    match kind {
        Av02 => child(FourCC::AV2C, &[&[0, 0, 0x95, 0][..], &IVF[47..68]].concat()),
        Au02 => child(FourCC::AU2C, &[1, 15]), // Main 4:4:4 IP1, 5.1, High
    }
    let mut raw = vec![0, 0, 0, 1];
    raw.extend(kind.fourcc().as_bytes());
    raw.extend(((body.len() + 16) as u64).to_be_bytes());
    raw.extend(body);
    raw.into()
}

pub(super) fn extents(bytes: &[u8]) -> Vec<Bytes> {
    let (_, moov) = extract_top_level_boxes(bytes)
        .into_iter()
        .find(|(t, _)| *t == FourCC::MOOV)
        .unwrap();
    let inventory = MovieInventory::read(moov.clone()).unwrap();
    inventory.tracks[0]
        .entries
        .iter()
        .map(|e| {
            assert!(e.error.is_none());
            moov.slice(e.range.clone())
        })
        .collect()
}

fn read(bytes: &[u8]) -> Vec<MediaFrame> {
    let mut file = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
    std::iter::from_fn(|| file.next_frame().unwrap()).collect()
}

// The caller may reread the same stsd slot when it publishes a changed
// configuration. Decode each extent again to exercise that path too.
fn copy_samples(wire: &[u8]) -> Vec<u8> {
    let entries = extents(wire);
    let mut reader = Mp4Demuxer::open(Cursor::new(wire), Default::default()).unwrap();
    let mut target = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut target);
    let mut header = None;
    let mut count = 0;
    while let Some(item) = reader.next_frame_with_source().unwrap() {
        match item.frame {
            MediaFrame::VideoConfig { .. } => header = Some(item.frame),
            MediaFrame::Video {
                payload: VideoFrameUnit::Av2 { unit },
                ..
            } => {
                let source = item.source.unwrap();
                let index = source.description_index;
                let entry = Av2RemuxEntry::decode_exact(entries[index as usize - 1].clone(), index)
                    .unwrap();
                let SamplePayload::Data { span, .. } = source.payload else {
                    panic!()
                };
                let start = (reader.boxes()[item.media_box.unwrap()].start + span.offset) as usize;
                let sample = RemuxSample {
                    sap_groups: None,
                    visual_groups: None,
                    payload: Bytes::copy_from_slice(&wire[start..][..span.size as usize]),
                    ..raw(&[], count, unit.is_closed_random_access())
                };
                let header = header.as_ref().unwrap();
                mux.write_av2_remux_config(&entry, header).unwrap();
                mux.write_sample(header, sample).unwrap();
                count += 1;
            }
            MediaFrame::Metadata { .. } => {}
            _ => panic!(),
        }
    }
    assert_eq!(mux.finish().unwrap().video_frames, count);
    target.into_inner()
}

#[test]
fn one_slot_keeps_its_ops_history_across_in_band_colour_changes() {
    let wire = content::changing_ops_movie(None);
    let copied = copy_samples(&wire);
    assert_eq!(extents(&copied), extents(&wire));
    assert_eq!(annex_b::extract(&copied), annex_b::extract(&wire));
}

#[test]
fn equal_source_bytes_preserve_only_the_actual_slot_boundaries() {
    let key = &IVF[46..286];
    let first = [content::FULL_709, key].concat();
    for nclx in [false, true] {
        for (start, next) in [(1, 1), (1, 2), (2, 1)] {
            let switched = start != next;
            let wire = custom_stream(
                Au02,
                |_, movie| {
                    let entries = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries;
                    let SampleEntry::Av2 {
                        pixi, visual_ext, ..
                    } = &mut entries[0]
                    else {
                        panic!()
                    };
                    *pixi = None;
                    if nclx {
                        visual_ext.colr.as_mut().unwrap().colour_type = ColourType::Nclx {
                            colour_primaries: 1,
                            transfer_characteristics: 1,
                            matrix_coefficients: 1,
                            full_range_flag: true,
                        };
                    } else {
                        visual_ext.colr = None;
                    }
                    entries.push(entries[0].clone());
                },
                &[(start, &first), (next, key), (start, key)],
            );
            let [a, b] = extents(&wire).try_into().unwrap();
            assert_eq!(a, b);
            let one = Av2RemuxEntry::decode_exact(a.clone(), 1).unwrap();
            let two = Av2RemuxEntry::decode_exact(b, 2).unwrap();
            assert_ne!(one, two);
            let copied = copy_samples(&wire);
            assert_eq!(extents(&copied), vec![a; 1 + usize::from(switched)]);
            let movie = init(&copied).1;
            let runs = &movie.tracks[0].mdia.minf.stbl.stsc.entries;
            assert_eq!(
                runs.iter()
                    .map(|e| e.sample_description_index.get())
                    .collect::<Vec<_>>(),
                if switched { vec![1, 2, 1] } else { vec![1] }
            );
            for file in [&wire, &copied] {
                let mut selected = Vec::new();
                for frame in read(file) {
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::Av2 { unit },
                        ..
                    } = frame
                    {
                        let ops = unit.operating_point_colors();
                        selected.push(ops.len());
                        for point in ops {
                            let source = point.source.set;
                            assert_eq!(source.ops_id, 1);
                            assert!(!source.external);
                            assert_eq!(
                                &file[source.offset..][..content::FULL_709.len()],
                                content::FULL_709
                            );
                        }
                        // nclx can hide the loss or revival of OPS in the
                        // effective colour. Inspect the actual slot as well.
                        assert_eq!(
                            unit.config().unwrap().color().is_some(),
                            nclx || !ops.is_empty()
                        );
                    }
                }
                assert_eq!(selected, if switched { [1, 0, 0] } else { [1, 1, 1] });
            }
        }
    }
}

#[test]
fn output_must_fit_the_selected_entry_before_delivery_extraction_or_copy() {
    use mp4_adapter::demux::Av2AnnexBExtractor;
    let frames = av2_frames();
    let header = &frames[0];
    let MediaFrame::Video {
        payload: VideoFrameUnit::Av2 { unit },
        ..
    } = &frames[1]
    else {
        panic!()
    };
    for (kind, start, width, height) in
        [(Au02, 46, 64, 64), (Av02, 68, 127, 96), (Au02, 46, 128, 95)]
    {
        let key = &IVF[start..286];
        let wire = custom_stream(
            kind,
            |_, movie| {
                let entries = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries;
                entries.push(entries[0].clone());
                let SampleEntry::Av2 { visual, .. } = &mut entries[0] else {
                    panic!()
                };
                visual.width = width;
                visual.height = height;
            },
            &[(1, key), (2, key)],
        );
        let mismatch = |error: &Mp4AdapterError| {
            assert!(
                yams_diagnostics::typed_causes::<Mp4AdapterError>(error).any(|e| matches!(
                    e,
                    Mp4AdapterError::Av2SampleDimensions {
                        width: w,
                        height: h,
                        actual_width: 128,
                        actual_height: 96
                    } if (*w, *h) == (width, height)
                )),
                "{error:?}"
            );
        };
        let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
        assert!(matches!(
            file.next_frame().unwrap(),
            Some(MediaFrame::Metadata { .. })
        ));
        mismatch(&file.next_frame().unwrap_err());
        let valid = file.next_frame_with_source().unwrap().unwrap();
        assert!(matches!(valid.frame, MediaFrame::VideoConfig { .. }));
        assert_eq!(valid.source.unwrap().generation, 1);
        assert!(matches!(
            file.next_frame().unwrap(),
            Some(MediaFrame::Video { .. })
        ));
        let mut pipe =
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&wire)), Default::default()).unwrap();
        assert!(matches!(
            pipe.next_frame().unwrap(),
            Some(MediaFrame::Metadata { .. })
        ));
        mismatch(&pipe.next_frame().unwrap_err());
        assert!(matches!(
            pipe.next_frame().unwrap(),
            Some(MediaFrame::VideoConfig { .. })
        ));

        let [bad, good] = extents(&wire).try_into().unwrap();
        let mut extractor = Av2AnnexBExtractor::decode_exact(bad.clone()).unwrap();
        mismatch(
            &extractor
                .extract_sample(
                    header,
                    start as u64,
                    sample_clock(0),
                    Bytes::from_static(key),
                )
                .unwrap_err(),
        );
        let bad = Av2RemuxEntry::decode_exact(bad, 1).unwrap();
        let good = Av2RemuxEntry::decode_exact(good, 2).unwrap();
        bad.validate_config(header).unwrap();
        mismatch(&bad.validate_sample_dimensions(unit).unwrap_err());
        good.validate_sample_dimensions(unit).unwrap();
        let mut target = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut target);
        mux.write_av2_remux_config(&bad, header).unwrap();
        mismatch(&mux.write_sample(header, raw(key, 0, true)).unwrap_err());
        mux.write_av2_remux_config(&good, header).unwrap();
        mux.write_sample(header, raw(key, 0, true)).unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 1);
        assert_eq!(extents(target.get_ref()).len(), 1);
    }
}

#[test]
fn a_later_in_band_sequence_still_obeys_the_same_visual_limits() {
    let wire = custom_stream(
        Au02,
        |_, movie| {
            let SampleEntry::Av2 { visual, .. } =
                &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
            else {
                panic!()
            };
            visual.width = 127;
        },
        &[
            (1, &GRAY[2..]),
            (1, &IVF[46..286]),
            (1, &IVF[300..530]),
            (1, &GRAY[2..]),
        ],
    );
    let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
    assert!(matches!(
        reader.next_frame().unwrap(),
        Some(MediaFrame::Metadata { .. })
    ));
    assert!(matches!(
        reader.next_frame().unwrap(),
        Some(MediaFrame::VideoConfig { .. })
    ));
    assert!(matches!(
        reader.next_frame().unwrap(),
        Some(MediaFrame::Video { .. })
    ));
    let oversized = reader.next_frame().unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<Mp4AdapterError>(&oversized).any(|e| matches!(
            e,
            Mp4AdapterError::Av2SampleDimensions {
                width: 127,
                actual_width: 128,
                ..
            }
        ))
    );
    let dependent = reader.next_frame().unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<Av2CodecError>(&dependent),
        Some(Av2CodecError::Assembly {
            problem: Av2AssemblyError::MissingSequence(0),
            ..
        })
    ));
    let resumed = reader.next_frame_with_source().unwrap().unwrap();
    assert_eq!(resumed.source.unwrap().generation, 2);
    assert!(matches!(resumed.frame, MediaFrame::VideoConfig { .. }));
}

#[test]
fn copied_entries_keep_original_children_and_selected_media_in_both_bindings() {
    for (kind, properties, first) in [
        (Au02, false, 46),
        (Au02, true, 46),
        (Av02, true, 68),
        (Av02, false, 46),
    ] {
        let bytes = source(kind, properties);
        let key = &IVF[first..286];
        let original = custom_stream(
            kind,
            |_, movie| {
                let raw = Av2SourceEntry::decode_exact(bytes.clone()).unwrap();
                movie.tracks[0].mdia.minf.stbl.stsd.entries[0] =
                    SampleEntry::PreservedAv2(Arc::new(raw));
            },
            &[(1, key), (1, &IVF[300..530]), (1, &IVF[532..551])],
        );
        assert_eq!(extents(&original), std::slice::from_ref(&bytes));
        let frames = read(&original);
        let header = &frames[1];
        let entry = Av2RemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
        assert_eq!(entry, entry.clone());
        let debug = format!("{entry:?}");
        assert!(debug.contains("128") && !debug.contains("ICC-private"));
        entry.validate_config(header).unwrap();
        if properties {
            assert!(entry.validate_config(&av2_frames()[0]).is_err());
        }
        let mut target = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut target);
        mux.write_av2_remux_config(&entry, header).unwrap();
        assert!(mux.write_frame(header).is_err());
        assert!(mux.write_frame(&frames[2]).is_err());
        for (i, data) in [key, &IVF[300..530], &IVF[532..551]]
            .into_iter()
            .enumerate()
        {
            let new_read = Av2RemuxEntry::decode_exact(bytes.clone(), 1).unwrap();
            mux.write_av2_remux_config(&new_read, header).unwrap();
            mux.write_sample(header, raw(data, i as u64, i == 0))
                .unwrap();
        }
        assert_eq!(mux.finish().unwrap().video_frames, 3);
        let out = target.into_inner();
        assert_eq!(extents(&out), [bytes]);
        let (_, media) = extract_top_level_boxes(&out)
            .into_iter()
            .find(|(t, _)| *t == FourCC::MDAT)
            .unwrap();
        assert_eq!(media, [key, &IVF[300..530], &IVF[532..551]].concat());
        let (ftyp, movie) = init(&out);
        assert!(ftyp.has_compatible_brand(FourCC::AV02));
        let SampleEntry::Av2 {
            visual,
            pixi,
            config,
            additional_colr,
            ..
        } = &movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
        else {
            panic!()
        };
        assert_eq!(&visual.compressor_name[..6], b"\x05SVT-2");
        assert_eq!(config.kind(), kind);
        assert_eq!(additional_colr.len(), usize::from(properties));
        if properties {
            assert_eq!(
                pixi.as_ref().unwrap().channels()[0]
                    .channel_label
                    .as_deref(),
                Some("Y")
            );
        } else if kind == Au02 {
            assert!(pixi.is_none());
        }
        let extracted = read(&out);
        assert_eq!(extracted.len(), 5);
        entry.validate_config(&extracted[1]).unwrap();
        let MediaFrame::VideoConfig { config, .. } = &extracted[1] else {
            panic!()
        };
        let VideoConfig::Av2(active) = config.as_ref() else {
            panic!()
        };
        assert_eq!(active.sequence_is_external(), first == 68);
        assert_eq!(active.content_is_external(), properties);
    }
}

#[test]
fn rejected_switches_never_consume_a_sample_or_replace_the_committed_decoder() {
    let a = source(Av02, false);
    let b = source(Au02, false);
    let first = Av2RemuxEntry::decode_exact(a.clone(), 1).unwrap();
    let second = Av2RemuxEntry::decode_exact(b.clone(), 2).unwrap();
    let header = &av2_frames()[0];
    let other = configuration(&gray());
    let mut file = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut file);
    mux.write_av2_remux_config(&first, header).unwrap();
    assert!(mux.write_av2_remux_config(&first, &other).is_err());
    assert!(mux.write_av2_remux_config(&first, &aac_config()).is_err());
    assert!(
        mux.write_sample(header, raw(&IVF[68..286], 0, false))
            .is_err()
    );
    mux.write_sample(header, raw(&IVF[68..286], 0, true))
        .unwrap();
    // An already bound slot cannot be silently repurposed.
    let changed = Av2RemuxEntry::decode_exact(b.clone(), 1).unwrap();
    assert!(matches!(
        mux.write_av2_remux_config(&changed, header),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_av2_remux_config(&second, header).unwrap();
    assert!(
        mux.write_sample(header, raw(&IVF[300..530], 1, false))
            .is_err()
    );
    assert!(
        mux.write_sample(header, raw(&IVF[68..286], 1, true))
            .is_err()
    );
    assert!(matches!(
        mux.write_av2_remux_config(&changed, header),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    let reread = Av2RemuxEntry::decode_exact(a.clone(), 1).unwrap();
    mux.write_av2_remux_config(&reread, header).unwrap();
    mux.write_sample(header, raw(&IVF[300..530], 1, false))
        .unwrap();
    mux.write_av2_remux_config(&second, header).unwrap();
    mux.write_sample(header, raw(&IVF[46..286], 2, true))
        .unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 3);
    let out = file.into_inner();
    assert_eq!(extents(&out), [a, b]);
    let movie = init(&out).1;
    let runs = &movie.tracks[0].mdia.minf.stbl.stsc.entries;
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].first_chunk.get(), 3);
    assert_eq!(runs[1].sample_description_index.get(), 2);
}

#[test]
fn unselected_global_metadata_cannot_be_removed_or_added_by_a_matching_sequence() {
    let global = Av2Obu::decode_exact(&[7, 0xa0, 31, 0x11, 3, 0x41, 5, 0x80][..]).unwrap();
    let seq = Av2Obu::decode_exact(&IVF[46..68]).unwrap();
    let cancel = Av2Obu::decode_exact(&[4, 0x20, 0x28, 3, 0x80][..]).unwrap();
    let key = Av2Obu::decode_exact(&IVF[68..286]).unwrap();
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(4, &[global, seq]).unwrap();
    let unit = a.assemble_external_unit(100, vec![cancel, key]).unwrap();
    assert!(unit.frames()[0].metadata().is_empty());
    let frames = [configuration(&unit), video(unit, 0, 0)];
    let file = encoded(Av02, false, &frames);
    let original = extents(&file).pop().unwrap();
    let entry = Av2RemuxEntry::decode_exact(original.clone(), 1).unwrap();
    let plain = Av2RemuxEntry::decode_exact(source(Av02, false), 2).unwrap();
    let header = &frames[0];
    entry.validate_config(header).unwrap();
    assert!(entry.validate_config(&av2_frames()[0]).is_err());
    assert!(plain.validate_config(header).is_err());
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_av2_remux_config(&entry, header).unwrap();
    let media = extract_top_level_boxes(&file)
        .into_iter()
        .find(|(kind, _)| *kind == FourCC::MDAT)
        .unwrap()
        .1;
    // An earlier match must never authorize a later stripped declaration,
    // even when the cancelled value is absent from the selected picture.
    let mut extractor =
        mp4_adapter::demux::Av2AnnexBExtractor::decode_exact(original.clone()).unwrap();
    extractor
        .extract_sample(header, 100, sample_clock(0), media.clone())
        .unwrap();
    let delta = Bytes::from_static(&IVF[300..530]);
    assert!(matches!(
        extractor.extract_sample(&av2_frames()[0], 400, sample_clock(1), delta.clone()),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    assert_eq!(
        extractor
            .extract_sample(header, 400, sample_clock(1), delta)
            .unwrap(),
        &IVF[298..530]
    );
    mux.write_sample(
        header,
        RemuxSample {
            sap_groups: None,
            visual_groups: None,
            payload: media,
            ..raw(&[], 0, true)
        },
    )
    .unwrap();
    mux.finish().unwrap();
    assert_eq!(extents(out.get_ref()), [original]);
}

#[test]
fn remux_never_accepts_partial_protected_or_unaccounted_source_entries() {
    for (kind, length, ignored) in [(Av02, 25, 15), (Au02, 2, 9)] {
        let mut bytes = source(kind, true).to_vec();
        let offset = bytes.len() - length;
        bytes[offset] = ignored;
        let err = Av2RemuxEntry::decode_exact(bytes.into(), 1).unwrap_err();
        assert!(err.to_string().contains("unused"), "{err}");
    }
    let input = source(Au02, false);
    assert!(matches!(
        Av2RemuxEntry::decode_exact(input.clone(), 0),
        Err(Mp4AdapterError::InvalidSampleTable(_))
    ));
    for end in 0..input.len() {
        assert!(Av2RemuxEntry::decode_exact(input.slice(..end), 1).is_err());
    }
    for (offset, value) in [(4, &b"encv"[..]), (4, b"avc1"), (0, &[0; 4]), (22, &[0, 2])] {
        let mut changed = input.to_vec();
        changed[offset..offset + value.len()].copy_from_slice(value);
        assert!(Av2RemuxEntry::decode_exact(changed.into(), 1).is_err());
    }
    for extra in [b"sinf", b"free", b"au2C"] {
        let mut copy = input.to_vec();
        copy.extend([0, 0, 0, 8]);
        copy.extend(extra);
        assert!(Av2RemuxEntry::decode_exact(Bytes::copy_from_slice(&copy), 1).is_err());
        let size = copy.len() as u64;
        copy[8..16].copy_from_slice(&size.to_be_bytes());
        assert!(Av2RemuxEntry::decode_exact(copy.into(), 1).is_err());
    }
}
