//! AV2-ISOBMFF §§3.2.3.2, 3.5.1. A linked colour track cannot stand in
//! for the composition even if each sample can be read independently.

use super::*;
use analyzer_inputs::presentation::AuxiliaryPlane;
use analyzer_inputs::{ExportRange, Inputs, record_preview_compatible};
use mp4_adapter::{
    demux::{Mp4DemuxConfig, Mp4Demuxer},
    inventory::Mp4MoovTrackInventory,
    live::Fmp4StreamDemuxEngine,
};
use mp4_formats::boxes::{
    Av2AlphaIssue, Av2AlphaRole, Av2PixelInformationBox,
    Av2SampleEntryKind::{Au02, Av02},
    PixelChannelId, SyncSampleBox, TrackGroupBox, TrackGroupTypeBox, TrackReferenceBox,
    TrackReferenceTypeBox,
};
use std::io::Cursor;

const GRAY: &[u8] = include_bytes!("../../../../codec/av2/tests/data/gray.obu");

pub(super) fn alpha_movie(colour_id: u32, alpha_id: u32) -> MovieBox {
    let make = |id| {
        let entry = av2_entry(Av02, [&[0, 0][..], &GRAY[2..24]].concat());
        make_track(
            TrackHeaderBox::default_video(id, 64, 64, 40),
            HandlerType::Video,
            "Video",
            *b"und",
            1000,
            40,
            single_stbl(entry, vec![GRAY[24..].len() as u32], 40, 0),
        )
    };
    let mut alpha = make(alpha_id);
    alpha.mdia.hdlr.handler_type = HandlerType::AuxiliaryVideo;
    let SampleEntry::Av2 { pixi, .. } = &mut alpha.mdia.minf.stbl.stsd.entries[0] else {
        unreachable!()
    };
    *pixi = Some(Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0xa0][..]).unwrap());
    alpha.tref = Some(TrackReferenceBox {
        references: vec![TrackReferenceTypeBox {
            reference_type: FourCC::CDSC,
            track_ids: vec![colour_id],
        }],
    });
    MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: colour_id.max(alpha_id) + 1,
            ..Default::default()
        },
        tracks: vec![make(colour_id), alpha],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    }
}

pub(super) fn alpha_file(movie: &MovieBox) -> Bytes {
    let samples = vec![&GRAY[24..]; movie.tracks.len()];
    file_with_samples(movie, &samples)
}

pub(super) fn file_with_samples(movie: &MovieBox, samples: &[&[u8]]) -> Bytes {
    let chunks = samples.iter().map(std::slice::from_ref).collect::<Vec<_>>();
    file_with_chunks(movie, &chunks)
}

fn file_with_chunks(movie: &MovieBox, chunks: &[&[&[u8]]]) -> Bytes {
    assert_eq!(chunks.len(), movie.tracks.len());
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 0,
            compatible_brands: vec![FourCC::AV02],
        },
    )
    .unwrap();
    let mut movie = movie.clone();
    let payload = chunks.concat().concat();
    let mdat = encode_raw_box(FourCC::MDAT, &payload).unwrap();
    let mut offset = ftyp.len() + mdat.len() - payload.len();
    for (track, data) in movie.tracks.iter_mut().zip(chunks) {
        if !data.iter().all(|chunk| chunk.is_empty()) {
            track.mdia.minf.stbl.stco.offsets = data
                .iter()
                .map(|chunk| {
                    let start = offset;
                    offset += chunk.len();
                    start as u64
                })
                .collect();
        }
    }
    let moov = encode_box(FourCC::MOOV, &movie).unwrap();
    Bytes::from([ftyp, mdat, moov].concat())
}

#[test]
fn linked_tracks_keep_their_original_descriptions_and_both_real_samples() {
    use analyzer_inputs::ingest::elementary::assemblies;
    let wire = alpha_file(&alpha_movie(9, 4));
    let session = Inputs::from_bytes("pair.mp4", wire.clone(), None).unwrap();
    assert_eq!(session.tracks.len(), 2);
    let pictures = assemblies(&session).unwrap().frames();
    assert_eq!(pictures.len(), 2, "{:?}", session.diagnostics);
    assert!(
        !session
            .diagnostics
            .iter()
            .any(|d| d.code.starts_with("MP4_AV2_ALPHA"))
    );
    for (index, role, id, kind, handler, channel) in [
        (
            0,
            Av2AlphaRole::Colour,
            9,
            TrackKind::Video,
            "vide",
            PixelChannelId::Unspecified,
        ),
        (
            1,
            Av2AlphaRole::Auxiliary,
            4,
            TrackKind::Unknown,
            "auxv",
            PixelChannelId::Alpha,
        ),
    ] {
        let track = &session.tracks[index];
        assert_eq!(track.source_track_id, Some(id));
        assert_eq!(track.kind, kind);
        let info = track.container_info.as_ref().unwrap();
        assert_eq!(info.handler_fourcc, handler);
        let caps = &info.capabilities;
        assert!(
            caps.discovered && caps.indexed && caps.syntax_inspectable,
            "{caps:?}"
        );
        assert!(!caps.demux_supported && !caps.preview_compatible);
        assert!(analyzer_inputs::requires_separate_alpha(&session, track.id));
        let binding = session.mp4_av2_alpha(track.id).unwrap();
        assert!(binding.valid);
        assert_eq!(binding.role, role);
        assert_eq!(&*binding.related_tracks, &[TrackId(1 - index as u32)]);
        let sample = session.frame(pictures[index].record).unwrap();
        assert_eq!(sample.track_id, track.id);
        assert_eq!(&wire[sample.byte_range.clone()], &GRAY[24..]);
        assert_eq!(
            session
                .mp4_description(sample.id)
                .unwrap()
                .av2_pixels()
                .unwrap()
                .channels()[0]
                .channel_idc,
            channel
        );
    }
    assert_eq!(
        session
            .mp4_av2_tracks()
            .map(|track| track.id)
            .collect::<Vec<_>>(),
        vec![TrackId(0)]
    );
}

#[test]
fn linked_colour_never_plays_or_exports_without_alpha() {
    let wire = alpha_file(&alpha_movie(9, 4));
    let s = Inputs::from_bytes("alpha.mp4", wire.clone(), None).unwrap();
    let colour = s
        .frames
        .iter()
        .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
        .unwrap();
    let range = ExportRange {
        start_frame: colour.index,
        end_frame: colour.index,
        snap_to_gop_idr: false,
    };
    let preview = record_preview_compatible(&s, colour);
    let mp4 = s.export_plan(range).is_ok();
    let annex_b = s.export_plan(range.av2_annex_b(colour.track_id)).is_ok();
    let demux = Mp4Demuxer::open(Cursor::new(wire), Mp4DemuxConfig::default()).is_ok();
    let alpha = &s.mp4_descriptions(TrackId(1))[0];
    assert_eq!(
        (preview, mp4, annex_b, demux, alpha.status),
        (false, false, false, false, Mp4DescriptionStatus::Supported)
    );
}

fn references(movie: &mut MovieBox) -> &mut Vec<TrackReferenceTypeBox> {
    &mut movie.tracks[1].tref.as_mut().unwrap().references
}

fn record(movie: &mut MovieBox, entry: SampleEntry, sample: &[u8]) -> Bytes {
    movie.tracks[1].mdia.minf.stbl = single_stbl(entry, vec![sample.len() as u32], 40, 0);
    file_with_samples(movie, &[&GRAY[24..], sample])
}

fn has_issue(s: &analyzer_inputs::AnalysisSession, code: &str) -> bool {
    s.diagnostics.iter().any(|issue| issue.code == code)
}

#[test]
fn au02_needs_explicit_alpha_pixels_on_the_auxiliary_description() {
    for (channel, expected) in [
        (Some(0xa0), None),
        (None, Some("MP4_AV2_ALPHA_PIXI")),
        (Some(0x20), Some("MP4_AV2_ALPHA_CHANNEL")),
    ] {
        let mut entry = av2_entry(Au02, vec![0, 0]);
        let SampleEntry::Av2 { pixi, .. } = &mut entry else {
            unreachable!()
        };
        *pixi = channel.map(|code| {
            Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, code][..]).unwrap()
        });
        let wire = record(&mut alpha_movie(9, 4), entry, &GRAY[2..]);
        let s = Inputs::from_bytes("in-band.mp4", wire, None).unwrap();
        for id in [TrackId(0), TrackId(1)] {
            assert_eq!(s.mp4_av2_alpha(id).unwrap().valid, expected.is_none());
            assert!(!s.track_capabilities(id).unwrap().preview_compatible);
        }
        if let Some(expected) = expected {
            assert!(has_issue(&s, expected), "{:?}", s.diagnostics);
        }
    }
}

#[test]
fn an_auxiliary_depth_track_does_not_create_an_alpha_requirement() {
    let mut movie = alpha_movie(9, 4);
    let SampleEntry::Av2 { pixi, .. } = &mut movie.tracks[1].mdia.minf.stbl.stsd.entries[0] else {
        unreachable!()
    };
    *pixi = Some(Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0xc0][..]).unwrap());
    let wire = alpha_file(&movie);
    let s = Inputs::from_bytes("depth.mp4", wire.clone(), None).unwrap();
    assert!(s.mp4_av2_alpha(TrackId(0)).is_none());
    assert!(s.mp4_av2_alpha(TrackId(1)).is_none());
    assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
    assert!(!s.track_capabilities(TrackId(1)).unwrap().preview_compatible);
    let d = Mp4Demuxer::open(Cursor::new(wire), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(d.file_info().video_track_id, Some(9));
}

#[test]
fn indirect_and_direct_links_resolve_the_same_colour_only_once() {
    let mut movie = alpha_movie(9, 4);
    let mut other = movie.tracks[0].clone();
    other.tkhd.track_id = 7;
    movie.tracks.push(other);
    for track in [0, 2] {
        movie.tracks[track].trgr = Some(TrackGroupBox {
            groups: vec![TrackGroupTypeBox::multi_source(19, true)],
        });
    }
    references(&mut movie)[0].track_ids.push(19);
    let wire = alpha_file(&movie);
    let s = Inputs::from_bytes("groups.mp4", wire.clone(), None).unwrap();
    let binding = s.mp4_av2_alpha(TrackId(1)).unwrap();
    assert!(binding.valid);
    assert_eq!(&*binding.related_tracks, &[TrackId(0), TrackId(2)]);
    for id in [TrackId(0), TrackId(2)] {
        assert_eq!(&*s.mp4_av2_alpha(id).unwrap().related_tracks, &[TrackId(1)]);
    }
    for id in [4, 7, 9] {
        let config = Mp4DemuxConfig {
            video_track_id: Some(id),
            ..Default::default()
        };
        assert!(Mp4Demuxer::open(Cursor::new(wire.clone()), config).is_err());
    }
    references(&mut movie)[0].track_ids = vec![19];
    for index in [0, 2] {
        movie.tracks[index].trgr.as_mut().unwrap().groups[0].referenceable = false;
    }
    let graph = movie.av2_alpha();
    assert_eq!(
        graph.get(1).unwrap().issue,
        Some(Av2AlphaIssue::MissingTarget { id: 19 })
    );
    assert!(graph.get(0).is_none() && graph.get(2).is_none());
}

#[test]
fn duplicate_sources_wrong_handler_and_invalid_targets_stay_distinct() {
    let mut movie = alpha_movie(9, 4);
    let mut second = movie.tracks[1].clone();
    second.tkhd.track_id = 6;
    movie.tracks.push(second);
    let s = Inputs::from_bytes("multiple.mp4", alpha_file(&movie), None).unwrap();
    assert!(has_issue(&s, "MP4_AV2_ALPHA_DUPLICATE"));
    let colour = s.mp4_av2_alpha(TrackId(0)).unwrap();
    assert_eq!(&*colour.related_tracks, &[TrackId(1), TrackId(2)]);
    assert!(!colour.valid);
    for index in 0..3 {
        assert!(!s.mp4_av2_alpha(TrackId(index)).unwrap().valid);
    }
    movie.tracks.pop();
    movie.tracks[1].mdia.hdlr.handler_type = HandlerType::Video;
    let wire = alpha_file(&movie);
    let s = Inputs::from_bytes("handler.mp4", wire.clone(), None).unwrap();
    assert!(has_issue(&s, "MP4_AV2_ALPHA_HANDLER"));
    assert!(Mp4Demuxer::open(Cursor::new(wire), Default::default()).is_err());
    movie.tracks[1].mdia.hdlr.handler_type = HandlerType::AuxiliaryVideo;
    for (ids, expected) in [
        (vec![4], Av2AlphaIssue::InvalidTarget { id: 4 }),
        (vec![5], Av2AlphaIssue::MissingTarget { id: 5 }),
        (vec![], Av2AlphaIssue::MissingReference),
    ] {
        references(&mut movie)[0].track_ids = ids;
        let graph = movie.av2_alpha();
        assert_eq!(graph.get(1).unwrap().issue, Some(expected));
        assert!(graph.get(0).is_none());
    }
    movie.tracks[1].tref = None;
    let s = Inputs::from_bytes("missing.mp4", alpha_file(&movie), None).unwrap();
    assert!(has_issue(&s, "MP4_AV2_ALPHA_REFERENCE"));
    assert!(!s.mp4_av2_alpha(TrackId(1)).unwrap().valid);
}

#[test]
fn unrelated_audio_and_an_independent_avc_track_remain_selectable() {
    let mut movie = alpha_movie(9, 4);
    let audio = &[0x21u8, 0x10, 0x04, 0x60];
    movie.tracks.push(make_track(
        TrackHeaderBox::default_audio(3, 1024),
        HandlerType::Audio,
        "Stereo",
        *b"eng",
        48_000,
        1024,
        single_stbl(aac_entry(2, &[0x11, 0x90]), vec![4], 1024, 0),
    ));
    let mut samples: Vec<&[u8]> = vec![&GRAY[24..], &GRAY[24..], audio];
    let audio_wire = file_with_samples(&movie, &samples);
    let d = Mp4Demuxer::open(Cursor::new(audio_wire), Default::default()).unwrap();
    assert_eq!(d.file_info().audio_track_id, Some(3));
    assert_eq!(d.file_info().video_track_id, None);
    assert!(d.file_info().skipped_tracks.is_some());
    let idr = [&[0, 0, 0, 4][..], TEST_IDR_NALU].concat();
    movie.tracks.push(make_track(
        TrackHeaderBox::default_video(2, 640, 360, 40),
        HandlerType::Video,
        "AVC",
        *b"und",
        1000,
        40,
        single_stbl(avc_entry(), vec![idr.len() as u32], 40, 0),
    ));
    samples.push(&idr);
    for (target, selected) in [(9, 2), (2, 9)] {
        references(&mut movie)[0].track_ids = vec![target];
        let wire = file_with_samples(&movie, &samples);
        let d = Mp4Demuxer::open(Cursor::new(wire.clone()), Default::default()).unwrap();
        assert_eq!(d.file_info().video_track_id, Some(selected));
        assert_eq!(d.file_info().audio_track_id, Some(3));
        let s = Inputs::from_bytes("mixed.mp4", wire, None).unwrap();
        let linked = s
            .tracks
            .iter()
            .find(|t| t.source_track_id == Some(target))
            .unwrap();
        assert!(s.mp4_av2_alpha(linked.id).unwrap().valid);
        assert!(!s.track_capabilities(linked.id).unwrap().preview_compatible);
        assert!(s.mp4_av2_alpha(TrackId(2)).is_none());
    }
}

#[test]
fn stream_init_rejects_the_linked_pair_before_committing_a_track() {
    let mut movie = alpha_movie(9, 4);
    let mut trexs = Vec::new();
    for track in &mut movie.tracks {
        let entry = track.mdia.minf.stbl.stsd.entries.pop().unwrap();
        track.mdia.minf.stbl = single_stbl(entry, Vec::new(), 40, 0);
        trexs.push(TrackExtendsBox {
            full_header: FullBoxHeader::new(0, 0),
            track_id: track.tkhd.track_id,
            default_sample_description_index: 1,
            default_sample_duration: 40,
            default_sample_size: 0,
            default_sample_flags: SampleFlags::default(),
        });
    }
    movie.mvex = Some(MovieExtendsBox {
        mehd: None,
        trexs,
        leva: None,
        treps: Vec::new(),
    });
    let moov = encode_box(FourCC::MOOV, &movie).unwrap();
    let inv = Mp4MoovTrackInventory::from_moov_box(0, 0, moov.clone()).unwrap();
    assert!(!inv.demux_config().include_video);
    assert!(
        inv.tracks
            .iter()
            .all(|t| t.av2_alpha.is_some() && !t.capabilities.demux_supported)
    );
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 0,
            compatible_brands: vec![FourCC::AV02],
        },
    )
    .unwrap();
    let init = [&ftyp[..], &moov[..]].concat();
    let mut output = Vec::new();
    for mut engine in [
        Fmp4StreamDemuxEngine::new(Default::default()),
        Fmp4StreamDemuxEngine::new_http(Default::default()),
    ] {
        assert!(engine.push_bytes(&init, &mut output).is_err());
        assert!(output.is_empty() && engine.file_info().is_none());
    }
}

#[test]
fn the_active_lcr_must_identify_alpha_if_it_declares_an_embedded_layer() {
    use analyzer_inputs::ingest::elementary::assemblies;
    // Local record 1, no atlas. Embedded layer 0 covers temporal layer 0
    // and has the same dimensions as the sequence. AV2 §§5.8.8–9.
    const ALPHA: &[u8] = &[10, 0x40, 4, 0, 0x10, 1, 0x10, 0x10, 0, 8, 0x40];
    const DEPTH: &[u8] = &[10, 0x40, 4, 0, 0x10, 1, 0x10, 0x10, 0x10, 8, 0x40];
    const TEXTURE: &[u8] = &[9, 0x40, 4, 0, 0x10, 1, 0x10, 0, 8, 0x40];
    let mut sequence = GRAY[2..24].to_vec();
    sequence[4] = 0x20; // seq_lcr_id = 1
    for (lcr, valid) in [(ALPHA, true), (TEXTURE, false), (DEPTH, false)] {
        let mut entry = av2_entry(Au02, vec![0, 0]);
        let SampleEntry::Av2 { pixi, .. } = &mut entry else {
            unreachable!()
        };
        *pixi = Some(Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0xa0][..]).unwrap());
        let sample = [lcr, &sequence, &GRAY[24..]].concat();
        let wire = record(&mut alpha_movie(9, 4), entry, &sample);
        let s = Inputs::from_bytes("layers.mp4", wire, None).unwrap();
        let pictures = assemblies(&s).unwrap().frames();
        assert_eq!(pictures.len(), 2, "{:?}", s.diagnostics);
        assert_eq!(has_issue(&s, "MP4_AV2_PIXI"), !valid, "{:?}", s.diagnostics);
        assert_eq!(s.mp4_av2_alpha(TrackId(1)).unwrap().valid, valid);
        assert_eq!(s.mp4_av2_alpha(TrackId(0)).unwrap().valid, valid);
        let graph = s.presentation();
        let role = if valid {
            AuxiliaryPlane::Alpha
        } else {
            AuxiliaryPlane::Conflicting
        };
        assert_eq!(graph.auxiliary_plane(graph.displays()[1].id), Some(role));
        assert_eq!(
            graph.picture_plane(graph.displays()[1].target.unwrap()),
            Some(role)
        );
        let status = s.mp4_record(pictures[1].record).unwrap().status;
        assert_eq!(
            status,
            if valid {
                Mp4DescriptionStatus::Supported
            } else {
                Mp4DescriptionStatus::Invalid
            }
        );
    }
}

#[test]
fn malformed_references_keep_every_physical_colour_target_in_discovery() {
    use mp4_formats::boxes::moov::MovieInventory as Discovery;
    use wire_codec::WireInspect;
    let mut movie = alpha_movie(9, 4);
    let mut other = movie.tracks[0].clone();
    other.tkhd.track_id = 7;
    movie.tracks.push(other);
    references(&mut movie).push(TrackReferenceTypeBox {
        reference_type: FourCC::SYNC,
        track_ids: vec![7],
    });
    let original = alpha_file(&movie);
    let offset = |kind: FourCC| {
        original
            .windows(4)
            .position(|w| w == kind.as_bytes())
            .unwrap()
    };
    let moov = offset(FourCC::MOOV) + 4;
    let sync = offset(FourCC::SYNC);
    let cdsc = offset(FourCC::CDSC);
    for repeated_id in [false, true] {
        let mut wire = original.to_vec();
        if repeated_id {
            // Merge the two children and turn the second size/type into
            // another pair of IDs, with a duplicate before the last target.
            wire[cdsc - 4..cdsc].copy_from_slice(&24u32.to_be_bytes());
            wire[sync - 4..sync].copy_from_slice(&9u32.to_be_bytes());
            wire[sync..sync + 4].copy_from_slice(&7u32.to_be_bytes());
        } else {
            wire[sync..sync + 4].copy_from_slice(FourCC::CDSC.as_bytes());
        }
        let wire = Bytes::from(wire);
        let payload = wire.slice(moov..);
        assert!(MovieBox::decode_exact(payload.clone()).is_err());
        assert!(MovieBox::inspect_bytes(payload.clone()).parsed.is_err());
        let ordinary = Discovery::read(payload.clone()).unwrap();
        let traced = Discovery::inspect(payload).parsed.unwrap();
        assert_eq!(ordinary.movie, traced.movie);
        assert!(ordinary.tracks[1].reference_error.is_some());
        assert!(traced.tracks[1].reference_error.is_some());
        let s = Inputs::from_bytes("references.mp4", wire, None).unwrap();
        assert!(has_issue(&s, "MP4_INVALID_TRACK_REFERENCE"));
        for id in [TrackId(0), TrackId(1), TrackId(2)] {
            assert!(!s.mp4_av2_alpha(id).unwrap().valid);
            assert!(analyzer_inputs::requires_separate_alpha(&s, id));
            assert!(!s.track_capabilities(id).unwrap().preview_compatible);
        }
        assert_eq!(
            &*s.mp4_av2_alpha(TrackId(1)).unwrap().related_tracks,
            &[TrackId(0), TrackId(2)]
        );
    }
}

pub(super) const PAIRED: &[u8] = include_bytes!("../av2-alpha.mp4");

#[test]
fn synchronous_alpha_follows_the_colour_track_even_outside_the_selected_records() {
    assert_linked_copy(Bytes::from_static(PAIRED));
}

// AV2-ISOBMFF §§2.1 and 3.5.1.1. Each slot carries one closed key
// on each track. Change only the physical X of the AVM header and key.
fn linked_at_x(kind: mp4_formats::boxes::Av2SampleEntryKind, slots: &[[u8; 2]]) -> Bytes {
    use codec_av2::obu::{Av2Obu, Av2ObuHeader};
    use mp4_formats::boxes::{Av2CodecConfiguration, OutOfBandAv2CodecConfigurationBox};
    use wire_codec::WireDecodeWith;

    let mut movie = paired_movie();
    let duration = 40 * slots.len() as u64;
    movie.mvhd.duration = duration;
    let mut samples = [Vec::new(), Vec::new()];
    for (i, raw) in [&PAIRED[28..63], &PAIRED[63..89]].into_iter().enumerate() {
        let track = &mut movie.tracks[i];
        track.tkhd.duration = duration;
        track.mdia.mdhd.duration = duration;
        let table = &mut track.mdia.minf.stbl;
        let mut entries = Vec::new();
        for ids in slots {
            let mut entry = table.stsd.entries[0].clone();
            let SampleEntry::Av2 { config, .. } = &mut entry else {
                unreachable!()
            };
            let at_x = |obu: &Av2Obu| {
                let h = obu.header();
                let ext = (ids[i] != 0).then_some((h.mlayer_id(), ids[i]));
                let header = Av2ObuHeader::try_new(h.obu_type, h.tlayer_id(), ext).unwrap();
                Av2Obu::try_new(header, obu.payload().clone()).unwrap()
            };
            let sequence = at_x(&config.obus()[0]);
            let mut sample = Vec::new();
            *config = if kind == Av02 {
                OutOfBandAv2CodecConfigurationBox::try_new(vec![sequence])
                    .unwrap()
                    .try_into()
                    .unwrap()
            } else {
                sample = sequence.encode_to_vec().unwrap();
                Av2CodecConfiguration::decode_with_exact(&[1, 15][..], Au02).unwrap()
            };
            sample.extend(
                at_x(&Av2Obu::decode_exact(raw).unwrap())
                    .encode_to_vec()
                    .unwrap(),
            );
            samples[i].push(sample);
            entries.push(entry);
        }
        let sizes = samples[i].iter().map(|s| s.len() as u32).collect();
        *table = single_stbl(entries[0].clone(), sizes, 40, 0);
        table.stsd.entries = entries;
        table.stsc.entries = (1..=slots.len() as u32)
            .map(|n| {
                let slot = NonZeroU32::new(n).unwrap();
                StscEntry {
                    first_chunk: slot,
                    samples_per_chunk: 1,
                    sample_description_index: slot,
                }
            })
            .collect();
    }
    let chunks = samples
        .each_ref()
        .map(|c| c.iter().map(Vec::as_slice).collect::<Vec<_>>());
    file_with_chunks(&movie, &[&chunks[0], &chunks[1]])
}

#[test]
fn each_linked_track_can_use_its_own_nonzero_x_in_the_description_or_sample() {
    for kind in [Av02, Au02] {
        for ids in [[0, 0], [5, 0], [0, 6], [5, 6]] {
            assert_linked_copy(linked_at_x(kind, &[ids]));
        }
    }
}

#[test]
fn changing_a_description_cannot_reassign_either_linked_plane() {
    for kind in [Av02, Au02] {
        for ids in [[5, 6], [6, 6], [5, 5]] {
            let data = linked_at_x(kind, &[[5, 6], ids]);
            let s = Inputs::from_bytes("switch.mp4", data, None).unwrap();
            let expected = ids == [5, 6];
            let mut colours = 0;
            for key in s
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::VideoKey && f.track_id == TrackId(0))
            {
                colours += 1;
                assert_eq!(s.mp4_av2_preview_alpha(key.id).is_some(), expected);
                assert_eq!(record_preview_compatible(&s, key), expected);
            }
            assert_eq!(colours, 2);
            let range = ExportRange {
                start_frame: 0,
                end_frame: s.frames.len() - 1,
                snap_to_gop_idr: false,
            };
            assert_eq!(s.export_plan(range).is_ok(), expected);
        }
    }
}

fn assert_linked_copy(bytes: Bytes) {
    use analyzer_inputs::{ExportTracks, export_sample_bytes};
    let original = Inputs::from_bytes("colour.mp4", bytes, None).unwrap();
    let sample = original
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    let colour = sample.track_id;
    let mask = original
        .mp4_av2_alpha(colour)
        .unwrap()
        .auxiliary_sample(sample.id)
        .unwrap();
    let graph = original.presentation();
    assert_eq!(original.mp4_av2_preview_alpha(sample.id), Some(mask));
    let colour_display = graph.default_display(sample.id).unwrap();
    assert_eq!(graph.auxiliary_plane(colour_display.id), None);
    assert!(graph.default_display(mask).is_none());
    // Just as the compositor does, use the explicit mask instruction.
    let alpha = graph
        .actions_for_record(mask)
        .find_map(|a| graph.instruction_display(a.id))
        .unwrap();
    assert_eq!(original.display_clock_record(alpha.id), Some(mask));
    assert_eq!(graph.auxiliary_plane(alpha.id), Some(AuxiliaryPlane::Alpha));
    assert_eq!(
        graph.picture_plane(alpha.target.unwrap()),
        Some(AuxiliaryPlane::Alpha)
    );
    assert!(record_preview_compatible(&original, sample));
    assert!(!record_preview_compatible(
        &original,
        original.frame(mask).unwrap()
    ));
    let mut range = ExportRange {
        start_frame: sample.index,
        end_frame: sample.index,
        snap_to_gop_idr: false,
    };
    assert!(original.export_plan(range.av2_annex_b(colour)).is_err());
    assert!(
        original
            .export_plan(ExportRange {
                start_frame: mask.0 as usize,
                end_frame: mask.0 as usize,
                ..range
            })
            .is_err()
    );
    let selected = range.with_tracks(ExportTracks {
        video: Some(colour),
        audio: None,
    });
    range.start_frame = 0;
    range.end_frame = original.frames.len() - 1;
    for request in [selected, range.into()] {
        let plan = original.export_plan(request).unwrap();
        assert_eq!(plan.config_count, 2);
        assert_eq!(
            plan.total_bytes,
            sample.payload_range.len() + original.frame(mask).unwrap().payload_range.len()
        );
        let data = export_sample_bytes(&original, request).unwrap();
        let replay = Inputs::from_bytes("both.mp4", data, None).unwrap();
        let picture = replay
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let alpha = replay
            .mp4_av2_alpha(picture.track_id)
            .unwrap()
            .auxiliary_sample(picture.id)
            .unwrap();
        assert!(record_preview_compatible(&replay, picture));
        for (before, after) in [(sample.id, picture.id), (mask, alpha)] {
            let raw = |s: &analyzer_inputs::AnalysisSession, id| {
                s.source
                    .slice_bytes(s.frame(id).unwrap().payload_range.clone())
                    .unwrap()
            };
            assert_eq!(raw(&original, before), raw(&replay, after));
            let entry = |s: &analyzer_inputs::AnalysisSession, id| {
                s.source
                    .slice_bytes(s.mp4_description(id).unwrap().range.clone())
                    .unwrap()
            };
            assert_eq!(entry(&original, before), entry(&replay, after));
            assert_eq!(
                original.mp4_description(before).unwrap().av2_pixels(),
                replay.mp4_description(after).unwrap().av2_pixels()
            );
        }
    }
}

pub(super) fn paired_movie() -> MovieBox {
    let body = PAIRED.windows(4).position(|w| w == b"moov").unwrap() + 4;
    MovieBox::decode_exact(Bytes::from_static(&PAIRED[body..])).unwrap()
}

#[test]
fn an_operating_point_does_not_detach_a_linked_alpha_track() {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    use codec_av2::obu::Av2Obu;
    use mp4_formats::boxes::OutOfBandAv2CodecConfigurationBox;

    let mut movie = paired_movie();
    // Both tracks advertise the requested point. Opening the presentation
    // must succeed before testing the limits of a single Annex B stream.
    let ops = Av2Obu::decode_exact(&[8, 0x48, 1, 0, 0, 2, 0, 0x44, 0x40][..]).unwrap();
    for track in &mut movie.tracks {
        let SampleEntry::Av2 { config, .. } = &mut track.mdia.minf.stbl.stsd.entries[0] else {
            unreachable!()
        };
        let mut obus = config.obus().to_vec();
        obus.insert(0, ops.clone());
        *config = OutOfBandAv2CodecConfigurationBox::try_new(obus)
            .unwrap()
            .try_into()
            .unwrap();
    }
    let bytes = file_with_samples(&movie, &[&PAIRED[28..63], &PAIRED[63..89]]);
    let s = InputOptions::default()
        .with_av2_complete_stream()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap())
        .open_source(ByteSource::from_bytes("alpha.mp4", bytes), formats::MP4)
        .unwrap();
    assert!(s.is_paired_auxiliary(TrackId(1)));
    assert_eq!(s.presentation().displays().len(), 2);
    let range = ExportRange {
        start_frame: 0,
        end_frame: s.frames.len() - 1,
        snap_to_gop_idr: false,
    };
    s.export_plan(range).unwrap();
    assert!(matches!(
        s.export_plan(range.av2_annex_b(TrackId(0))),
        Err(analyzer_inputs::AnalyzerError::InvalidRange(reason)) if reason.contains("lose the linked alpha track")
    ));
    assert!(s.export_plan(range.av2_annex_b(TrackId(1))).is_err());
}

#[test]
fn paired_file_only_colour_preserves_both_entries_and_samples() {
    use analyzer_inputs::{AnalysisSession, export_sample_bytes};
    use mp4_formats::boxes::ColourInformationBox;

    let pair = |s: &AnalysisSession| {
        let c = s
            .frames
            .iter()
            .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
            .unwrap();
        let a = s
            .mp4_av2_alpha(c.track_id)
            .unwrap()
            .auxiliary_sample(c.id)
            .unwrap();
        assert!(s.mp4_config(c.id).is_none());
        [c.id, a]
    };
    for ids in [[0x40, 0x60, 0xe0], [0x40, 0, 0], [0; 3]] {
        let mut movie = paired_movie();
        let SampleEntry::Av2 {
            pixi, visual_ext, ..
        } = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
        else {
            unreachable!()
        };
        let pixels = [&[0, 0, 0, 1, 3, 8, 8, 8][..], &ids].concat();
        *pixi = Some(Av2PixelInformationBox::decode_exact(Bytes::from(pixels)).unwrap());
        visual_ext.colr =
            Some(ColourInformationBox::decode_exact(&b"nclx\0\x02\0\x02\0\x02\0"[..]).unwrap());
        let data = file_with_samples(&movie, &[&PAIRED[28..63], &PAIRED[63..89]]);
        let original = Inputs::from_bytes("paired.mp4", data, None).unwrap();
        let original_pair = pair(&original);
        let range = ExportRange {
            start_frame: original_pair[0].0 as usize,
            end_frame: original_pair[0].0 as usize,
            snap_to_gop_idr: false,
        };
        assert!(original.export_plan(range.av2_annex_b(TrackId(0))).is_err());
        if ids == [0; 3] {
            assert!(original.export_plan(range).is_err());
            assert!(export_sample_bytes(&original, range).is_err());
            continue;
        }
        assert_eq!(original.export_plan(range).unwrap().config_count, 2);
        let data = export_sample_bytes(&original, range).unwrap();
        let copy = Inputs::from_bytes("copy.mp4", data, None).unwrap();
        let raw = |s: &AnalysisSession, id| {
            let bytes = |range| s.source.slice_bytes(range).unwrap();
            (
                bytes(s.mp4_description(id).unwrap().range.clone()),
                bytes(s.frame(id).unwrap().payload_range.clone()),
            )
        };
        for (before, after) in original_pair.into_iter().zip(pair(&copy)) {
            assert_eq!(raw(&original, before), raw(&copy, after));
        }
    }
}

#[test]
fn alpha_pairing_compares_original_ticks_and_fixed_point_layout() {
    let mut movie = paired_movie();
    let scale = NonZeroU32::new(2_000_000_000).unwrap();
    let alpha = &mut movie.tracks[1].mdia;
    alpha.mdhd.timescale = scale;
    alpha.mdhd.duration = 80_000_000;
    alpha.minf.stbl.stts.entries[0].sample_delta = 80_000_000;
    let check = |m: &MovieBox, expected| {
        let data = file_with_samples(m, &[&PAIRED[28..63], &PAIRED[63..89]]);
        let s = Inputs::from_bytes("clock.mp4", data, None).unwrap();
        let c = s
            .frames
            .iter()
            .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
            .unwrap();
        let range = ExportRange {
            start_frame: c.index,
            end_frame: c.index,
            snap_to_gop_idr: false,
        };
        assert_eq!(
            s.mp4_av2_alpha(c.track_id)
                .unwrap()
                .auxiliary_sample(c.id)
                .is_some(),
            expected
        );
        assert_eq!(record_preview_compatible(&s, c), expected);
        assert_eq!(s.export_plan(range).is_ok(), expected);
    };
    check(&movie, true);
    // Half a nanosecond of drift is invisible in a millisecond timeline.
    let mut drift = movie.clone();
    drift.tracks[1].mdia.mdhd.duration += 1;
    drift.tracks[1].mdia.minf.stbl.stts.entries[0].sample_delta += 1;
    check(&drift, false);
    let mut extent = movie.clone();
    extent.tracks[1].tkhd.width_fixed += 1;
    check(&extent, false);
    movie.tracks[0].tkhd.matrix[6] += 1;
    check(&movie, false);
}

#[test]
fn an_intra_colour_sample_rewinds_to_the_auxiliary_reference_chain() {
    use analyzer_inputs::export_sample_bytes;
    // Three independent colour keys and a separate CLK / inter / inter
    // mask. Store the whole colour track physically before the masks.
    const MASK: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-alpha.obu");
    let alpha = [&MASK[2..52], &MASK[54..65], &MASK[67..77]];
    let mut movie = paired_movie();
    for t in &mut movie.tracks {
        t.tkhd.duration = 120;
        t.mdia.mdhd.duration = 120;
    }
    movie.mvhd.duration = 120;
    let colour = &mut movie.tracks[0].mdia.minf.stbl;
    *colour = single_stbl(colour.stsd.entries[0].clone(), vec![35; 3], 40, 0);
    let mut entry = av2_entry(Au02, vec![1, 15]);
    let SampleEntry::Av2 { pixi, .. } = &mut entry else {
        unreachable!()
    };
    *pixi = Some(Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0xa0][..]).unwrap());
    let mut table = single_stbl(entry, alpha.map(|a| a.len() as u32).to_vec(), 40, 0);
    table.stss = Some(SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: vec![NonZeroU32::MIN],
    });
    movie.tracks[1].mdia.minf.stbl = table;
    let data = file_with_samples(&movie, &[&PAIRED[28..63].repeat(3), &alpha.concat()]);
    let original = Inputs::from_bytes("chain.mp4", data, None).unwrap();
    let check = |s: &analyzer_inputs::AnalysisSession| {
        let colours: Vec<_> = s
            .frames
            .iter()
            .filter(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
            .collect();
        assert_eq!(colours.len(), 3);
        let link = s.mp4_av2_alpha(TrackId(0)).unwrap();
        for (i, c) in colours.iter().enumerate() {
            assert!(record_preview_compatible(s, c));
            let a = s.frame(link.auxiliary_sample(c.id).unwrap()).unwrap();
            assert_eq!(a.kind == FrameKind::VideoKey, i == 0);
            assert_eq!(
                &s.source.slice_bytes(a.payload_range.clone()).unwrap()[..],
                alpha[i]
            );
        }
        (colours[0].index, colours[2].index)
    };
    let (first, last) = check(&original);
    let mut range = ExportRange {
        start_frame: last,
        end_frame: last,
        snap_to_gop_idr: false,
    };
    assert!(original.export_plan(range).is_err());
    range.snap_to_gop_idr = true;
    let plan = original.export_plan(range).unwrap();
    assert_eq!(plan.output.start_frame, first);
    let data = export_sample_bytes(&original, range).unwrap();
    check(&Inputs::from_bytes("trim.mp4", data, None).unwrap());
}

#[test]
fn av2_time_cuts_wait_for_opacity_even_when_the_colour_was_released_immediately() {
    let s = Inputs::from_bytes(
        "late.mp4",
        Bytes::from_static(include_bytes!("../av2-alpha-late.mp4")),
        None,
    )
    .unwrap();
    let videos = s
        .frames
        .iter()
        .filter(|f| f.track_id == TrackId(0) && f.kind != FrameKind::Config)
        .collect::<Vec<_>>();
    assert_eq!(videos.len(), 12);
    assert!(s.is_paired_auxiliary(TrackId(1)));
    assert_eq!(s.presentation_clip_end(videos[0].id), videos[0].id);
    for f in &videos[1..] {
        assert_eq!(s.presentation_end_record(f.id), f.id);
        assert_eq!(s.presentation_clip_end(f.id), videos[11].id);
    }
    let range = ExportRange {
        start_frame: videos[0].index,
        end_frame: videos[1].index,
        snap_to_gop_idr: false,
    };
    // Explicit record cuts must not silently widen.
    assert!(s.export_plan(range).is_err());
    let expanded = ExportRange {
        end_frame: s.presentation_clip_end(videos[1].id).0 as usize,
        ..range
    };
    assert!(analyzer_inputs::export_sample_bytes(&s, expanded).is_ok());
}

#[test]
fn paired_alpha_uses_presentation_order_but_keeps_the_coded_sequences_on_export() {
    use analyzer_inputs::export_sample_bytes;
    // Colour is reordered, alpha has four show-existing instructions.
    let check = |data| {
        let s = Inputs::from_bytes("overlay.mp4", data, None).unwrap();
        let samples = |track| {
            s.frames
                .iter()
                .filter(move |f| {
                    f.track_id == track
                        && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                })
                .collect::<Vec<_>>()
        };
        let colour = samples(TrackId(0));
        let alpha = samples(TrackId(1));
        let association = s.mp4_av2_alpha(TrackId(0)).unwrap();
        assert_eq!((colour.len(), alpha.len()), (12, 12));
        for (&i, video) in [0, 11, 5, 2, 1, 3, 4, 8, 6, 7, 9, 10].iter().zip(&colour) {
            assert_eq!(
                association.auxiliary_sample(video.id),
                Some(alpha[i].id),
                "{:?}",
                s.diagnostics
            );
            assert_eq!(video.pts_ms, alpha[i].pts_ms);
        }
        let range = ExportRange {
            start_frame: colour[0].index,
            end_frame: colour[11].index,
            snap_to_gop_idr: false,
        };
        // A cut ending on an unreleased sample cannot stand alone.
        assert!(
            s.export_plan(ExportRange {
                end_frame: colour[1].index,
                ..range
            })
            .is_err()
        );
        let raw = colour
            .iter()
            .chain(&alpha)
            .map(|f| s.source.slice_bytes(f.payload_range.clone()).unwrap())
            .collect::<Vec<_>>();
        (s, range, raw)
    };
    let (s, range, original) = check(Bytes::from_static(include_bytes!(
        "../av2-alpha-overlay.mp4"
    )));
    let (_, _, remuxed) = check(export_sample_bytes(&s, range).unwrap());
    assert_eq!(remuxed, original);
}

#[test]
fn alpha_compares_unrounded_edits_and_preserves_the_display_transform() {
    use analyzer_inputs::export_sample_bytes;
    use mp4_formats::boxes::{EditBox, EditListBox, EditListEntry};
    let mut movie = paired_movie();
    let scale = NonZeroU32::new(2_000_000_000).unwrap();
    movie.mvhd.timescale = scale;
    let matrix = [0, 65536, 0, -65536, 0, 0, 4194304, 0, 1073741824];
    let edit = |segment_duration, media_time| EditListEntry {
        segment_duration,
        media_time,
        media_rate_integer: 1,
        media_rate_fraction: 0,
    };
    for track in &mut movie.tracks {
        track.tkhd.matrix = matrix;
        track.tkhd.width_fixed = 128 << 16;
        track.mdia.mdhd.timescale = scale;
        track.mdia.mdhd.duration = 80_000_000;
        track.mdia.minf.stbl.stts.entries[0].sample_delta = 80_000_000;
        track.edts = Some(EditBox {
            elst: Some(EditListBox {
                full_header: FullBoxHeader::new(1, 0),
                entries: vec![edit(40_000_000, 0)],
            }),
        });
    }
    let check = |m: &MovieBox, expected| {
        let data = file_with_samples(m, &[&PAIRED[28..63], &PAIRED[63..89]]);
        let s = Inputs::from_bytes("edited.mp4", data, None).unwrap();
        let c = s
            .frames
            .iter()
            .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
            .unwrap();
        assert_eq!(
            s.mp4_av2_alpha(c.track_id)
                .unwrap()
                .auxiliary_sample(c.id)
                .is_some(),
            expected,
            "{:?}",
            s.diagnostics
        );
        assert_eq!(s.mp4_av2_preview_alpha(c.id).is_some(), expected);
        let exported = export_sample_bytes(
            &s,
            ExportRange {
                start_frame: c.index,
                end_frame: c.index,
                snap_to_gop_idr: false,
            },
        );
        assert_eq!(exported.is_ok(), expected, "{:?}", exported.as_ref().err());
        if let Ok(file) = exported {
            let pos = file.windows(4).position(|w| w == b"moov").unwrap() + 4;
            let copy = MovieBox::decode_exact(file.slice(pos..)).unwrap();
            assert_eq!(copy.tracks.len(), 2);
            for track in &copy.tracks {
                assert_eq!(track.tkhd.matrix, matrix);
                assert_eq!(track.tkhd.width_fixed, 128 << 16);
            }
        }
        s
    };
    check(&movie, true);
    // The auxiliary track divides the same visible interval inside
    // its only sample. A gap or overlap of half a nanosecond is real.
    for next in [17_000_001, 17_000_000, 17_000_002] {
        let mut split = movie.clone();
        let list = split.tracks[1]
            .edts
            .as_mut()
            .unwrap()
            .elst
            .as_mut()
            .unwrap();
        list.entries = vec![edit(17_000_001, 0), edit(22_999_999, next)];
        let exact = next == 17_000_001;
        let session = check(&split, exact);
        let mut errors = session
            .diagnostics
            .iter()
            .filter(|d| d.code == "MP4_UNSUPPORTED_VIDEO_EDIT");
        if !exact {
            let error = errors.next().unwrap();
            let id = split.tracks[1].tkhd.track_id;
            assert!(error.detail.starts_with(&format!("Track {id}.")));
            let init = session.frames.iter().find_map(|f| session.mp4_record(f.id));
            assert_eq!(error.packet_id, Some(init.unwrap().init));
        }
        assert!(errors.next().is_none());
    }
    // A one-tick empty edit delays only the opacity by half a nanosecond.
    movie.tracks[1]
        .edts
        .as_mut()
        .unwrap()
        .elst
        .as_mut()
        .unwrap()
        .entries
        .insert(0, edit(1, -1));
    check(&movie, false);
}

#[test]
fn matching_clocks_cannot_override_a_monotonic_sequence() {
    use mp4_formats::boxes::{CompositionOffsetBox, CttsEntries, CttsEntryV1};
    let mut movie = paired_movie();
    for track in &mut movie.tracks {
        track.mdia.minf.stbl.ctts = Some(CompositionOffsetBox {
            full_header: FullBoxHeader::new(1, 0),
            entries: CttsEntries::V1(vec![CttsEntryV1 {
                sample_count: 1,
                sample_offset: 5,
            }]),
        });
    }
    let data = file_with_samples(&movie, &[&PAIRED[28..63], &PAIRED[63..89]]);
    let s = Inputs::from_bytes("shifted.mp4", data, None).unwrap();
    assert!(has_issue(&s, "MP4_AV2_SAMPLE_CLOCK"), "{:?}", s.diagnostics);
    let c = s
        .frames
        .iter()
        .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoDelta)
        .unwrap();
    assert!(c.is_corrupted);
    assert_eq!(
        s.mp4_record(c.id)
            .unwrap()
            .clock()
            .unwrap()
            .composition_offset,
        5
    );
    assert!(!record_preview_compatible(&s, c));
    assert!(
        s.export_plan(ExportRange {
            start_frame: c.index,
            end_frame: c.index,
            snap_to_gop_idr: false
        })
        .is_err()
    );
}

#[path = "../../src/demo/edited_pair.rs"]
mod pair;
use pair::edited_pair;
pub(super) use pair::pair_with_aspect_mismatch;

#[test]
fn complete_av2_pairs_final_colour_with_its_mask_before_applying_edits() {
    use analyzer_inputs::presentation::DisplayRelease;
    for (edit, expected) in [(Some(0), &[0][..]), (Some(3600), &[1]), (None, &[0, 1])] {
        let bytes = pair::pair_with_tail(edit);
        let cut = Inputs::from_bytes("pair.mp4", bytes.clone(), None).unwrap();
        assert!(!cut.is_paired_auxiliary(TrackId(1)));
        let whole = super::av2_export::complete_av2(bytes).unwrap();
        assert!(whole.is_paired_auxiliary(TrackId(1)), "{edit:?}");
        let planes = |track| {
            whole
                .frames
                .iter()
                .filter(|f| f.track_id == TrackId(track) && f.kind != FrameKind::Config)
                .map(|f| f.id)
                .collect::<Vec<_>>()
        };
        let (colour, alpha) = (planes(0), planes(1));
        let graph = whole.presentation();
        let mut displays = graph
            .displays()
            .iter()
            .filter(|e| graph.action(e.trigger).unwrap().track == TrackId(0));
        assert_eq!(
            whole
                .mp4_av2_alpha(TrackId(0))
                .unwrap()
                .auxiliary_sample(colour[1]),
            Some(alpha[1])
        );
        for &index in expected {
            let event = displays.next().unwrap();
            assert_eq!(whole.display_clock_record(event.id), Some(colour[index]));
            assert_eq!(
                whole.mp4_av2_preview_alpha(colour[index]),
                Some(alpha[index])
            );
            assert_eq!(event.release == DisplayRelease::EndOfBitstream, index == 1);
        }
        assert!(displays.next().is_none());
    }
}

#[test]
fn complete_av2_export_validates_both_tails_only_at_the_physical_end() {
    use analyzer_inputs::export_sample_bytes;
    let open = |data| super::av2_export::complete_av2(data).unwrap();
    let colour = |s: &analyzer_inputs::AnalysisSession| {
        s.frames
            .iter()
            .filter(|f| {
                f.track_id == TrackId(0)
                    && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
            })
            .map(|f| f.index)
            .collect::<Vec<_>>()
    };
    let range = |indices: &[usize]| ExportRange {
        start_frame: indices[0],
        end_frame: indices[1],
        snap_to_gop_idr: false,
    };
    let longer = open(Bytes::from_static(include_bytes!("../av2-alpha-svt.mp4")));
    let prefix = range(&colour(&longer));
    assert!(longer.export_plan(prefix).is_err());
    assert!(export_sample_bytes(&longer, prefix).is_err());
    for edit in [None, Some(3600)] {
        let s = open(pair::pair_with_tail(edit));
        let selected = range(&colour(&s));
        s.export_plan(selected).unwrap();
        let copied = open(export_sample_bytes(&s, selected).unwrap());
        assert!(copied.is_paired_auxiliary(TrackId(1)));
        for track in [TrackId(0), TrackId(1)] {
            let samples = |session: &analyzer_inputs::AnalysisSession| {
                session
                    .frames
                    .iter()
                    .filter(|f| f.track_id == track && f.kind != FrameKind::Config)
                    .map(|f| {
                        (
                            session.source.slice_bytes(f.payload_range.clone()).unwrap(),
                            session.frame_time(f.id).map(|t| t.elapsed_ticks),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(samples(&copied), samples(&s));
        }
    }
}

#[test]
fn a_paired_edit_keeps_excluded_preroll_and_trailing_samples_off_the_display_clock() {
    use analyzer_inputs::export_sample_bytes;
    let check = |data, shown: usize| {
        let s = Inputs::from_bytes("pair.mp4", data, None).unwrap();
        let samples = |track| {
            s.frames
                .iter()
                .filter(|f| {
                    f.track_id == TrackId(track)
                        && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                })
                .collect::<Vec<_>>()
        };
        let c = samples(0);
        let a = samples(1);
        let link = s.mp4_av2_alpha(TrackId(0)).unwrap();
        assert!(s.is_paired_auxiliary(TrackId(1)), "{:?}", s.diagnostics);
        assert_eq!((c.len(), a.len()), (3, 3));
        for (i, j) in [0, 2, 1].into_iter().enumerate() {
            let visible = i == shown;
            assert_eq!(link.auxiliary_sample(c[i].id), Some(a[j].id));
            assert_eq!(s.mp4_av2_preview_alpha(c[i].id), visible.then_some(a[j].id));
            assert_eq!(record_preview_compatible(&s, c[i]), visible);
            assert!(!record_preview_compatible(&s, a[j]));
            for f in [c[i], a[j]] {
                assert_eq!(
                    s.frame_time(f.id).map(|time| time.elapsed_ticks),
                    visible.then_some(0)
                );
                assert_eq!(f.duration_ms, visible.then_some(40));
                assert_eq!(
                    s.mp4_record(f.id).unwrap().clock().unwrap().pts(),
                    j as i128 * 3600
                );
            }
        }
        assert_eq!(s.presentation_clip_end(c[1].id), c[2].id);
        // In both cuts the final colour instruction triggers display.
        // Only the clock owner decides whether an output exists.
        let graph = s.presentation();
        let mut displays = graph
            .displays()
            .iter()
            .filter(|d| graph.action(d.trigger).unwrap().track == TrackId(0));
        let release = displays.next().unwrap();
        assert!(displays.next().is_none());
        assert_eq!(graph.action(release.trigger).unwrap().record, c[2].id);
        assert_eq!(s.display_clock_record(release.id), Some(c[shown].id));
        let trigger = c[2].id;
        assert_eq!(
            graph.sole_record_display(trigger).map(|d| d.id),
            (shown == 2).then_some(release.id)
        );
        if shown != 2 {
            assert!(analyzer_inputs::ingest::video_color(&s, trigger).is_none());
            assert!(analyzer_inputs::indexed_video_color(&s, trigger).is_none());
        }
        assert_eq!(s.display_time(release.id), s.frame_time(c[shown].id));
        assert!(
            s.export_plan(ExportRange {
                start_frame: c[0].index,
                end_frame: c[0].index,
                snap_to_gop_idr: true,
            })
            .is_err()
        );
        let selected = ExportRange {
            start_frame: c[shown].index,
            end_frame: s.presentation_clip_end(c[shown].id).0 as usize,
            snap_to_gop_idr: true,
        };
        assert_eq!(
            s.export_plan(selected).unwrap().output.start_frame,
            c[0].index
        );
        let bytes = c
            .iter()
            .chain(&a)
            .map(|f| s.source.slice_bytes(f.payload_range.clone()).unwrap())
            .collect::<Vec<_>>();
        (s, selected, bytes)
    };
    for (start, shown) in [(3600, 2), (7200, 1)] {
        let (s, selected, bytes) = check(edited_pair([(40, start); 2], 10_800), shown);
        let (_, _, copied) = check(export_sample_bytes(&s, selected).unwrap(), shown);
        assert_eq!(copied, bytes);
    }
}

#[test]
fn exclusions_require_the_same_finite_edit_and_the_same_source_interval() {
    for data in [
        edited_pair([(40, 3600), (40, 0)], 10_800),
        edited_pair([(40, 3600), (80, 3600)], 10_800),
        edited_pair([(40, 0); 2], 10_801),
        edited_pair([(40, 10_800); 2], 10_800),
    ] {
        let s = Inputs::from_bytes("unpaired.mp4", data, None).unwrap();
        assert!(!s.is_paired_auxiliary(TrackId(1)));
        let key = s
            .frames
            .iter()
            .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
            .unwrap();
        assert!(s.mp4_av2_preview_alpha(key.id).is_none());
        assert!(
            s.export_plan(ExportRange {
                start_frame: key.index,
                end_frame: s.frames.len() - 1,
                snap_to_gop_idr: true
            })
            .is_err()
        );
    }
}
