//! Colour and opacity have separate ISO BMFF sample tables. Resolve local
//! visual properties per pair and retain conflicts that apply to a whole track.

use super::*;
use analyzer_inputs::{AnalysisSession, ExportRange, Inputs, record_preview_compatible};
use av2_alpha::{PAIRED, file_with_samples, paired_movie};
use av2_groups::{description, runs};

fn samples() -> [&'static [u8]; 2] {
    [&PAIRED[28..63], &PAIRED[63..89]]
}

fn movie(count: usize) -> MovieBox {
    let mut movie = paired_movie();
    movie.mvhd.duration = count as u64 * 40;
    for (track, bytes) in movie.tracks.iter_mut().zip(samples()) {
        track.tkhd.duration = movie.mvhd.duration;
        track.mdia.mdhd.duration = movie.mvhd.duration;
        let table = &mut track.mdia.minf.stbl;
        *table = single_stbl(
            table.stsd.entries[0].clone(),
            vec![bytes.len() as u32; count],
            40,
            0,
        );
    }
    movie
}

fn check(s: &AnalysisSession, grouped: TrackId, expected: &[Option<FourCC>]) {
    let colour = TrackId(0);
    let alpha = TrackId(1);
    assert!(!s.is_paired_auxiliary(colour));
    assert!(s.is_paired_auxiliary(alpha), "{:?}", s.diagnostics);
    let link = s.mp4_av2_alpha(colour).unwrap();
    let frames: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.track_id == colour && f.kind == FrameKind::VideoKey)
        .collect();
    assert_eq!(frames.len(), expected.len());
    for (frame, &kind) in frames.into_iter().zip(expected) {
        let mask = link.auxiliary_sample(frame.id).unwrap();
        let id = if grouped == alpha { mask } else { frame.id };
        assert_eq!(
            s.mp4_required_visual_group(grouped, id, id),
            kind.map(|k| (id, k))
        );
        assert_eq!(
            s.mp4_av2_preview_alpha(frame.id),
            kind.is_none().then_some(mask)
        );
        assert_eq!(record_preview_compatible(s, frame), kind.is_none());
        // The mask lies outside this one-record selection.
        let range = ExportRange {
            start_frame: frame.index,
            end_frame: frame.index,
            snap_to_gop_idr: false,
        };
        if let Some(kind) = kind {
            let error = s.export_plan(range).unwrap_err().to_string();
            assert!(
                error.contains(&kind.to_string()) && error.contains(&format!("#{}", id.0)),
                "{error}"
            );
        } else {
            assert_eq!(s.export_plan(range).unwrap().config_count, 2);
        }
    }
}

#[test]
fn visual_properties_follow_each_member_of_a_pair_and_its_sample_number() {
    let [colour, alpha] = samples().map(|s| s.repeat(3));
    for kind in [FourCC::CASG, FourCC::PASR, FourCC::ILCE] {
        for slot in [0, 1] {
            let mut movie = movie(3);
            let table = &mut movie.tracks[slot].mdia.minf.stbl;
            table.sgpd.push(description(kind, 0));
            table.sbgp.push(runs(kind, &[(1, 0), (1, 1), (1, 0)]));
            let bytes = file_with_samples(&movie, &[&colour, &alpha]);
            let s = Inputs::from_bytes("paired.mp4", bytes, None).unwrap();
            check(&s, TrackId(slot as u32), &[None, Some(kind), None]);
        }
    }
}

#[test]
fn reordered_pair_preview_checks_the_last_display_instead_of_the_trigger() {
    for delayed in [false, true] {
        let bytes = av2_alpha::pair_with_aspect_mismatch(delayed);
        let s = Inputs::from_bytes("paired.mp4", bytes, None).unwrap();
        let graph = s.presentation();
        let trigger = graph
            .displays()
            .iter()
            .filter_map(|e| graph.action(e.trigger))
            .rfind(|a| a.track == TrackId(0))
            .unwrap()
            .record;
        let events: Vec<_> = graph.displays_for_record(trigger).collect();
        assert_eq!(events.len(), 2);
        let owner = s.display_clock_record(events[1].id).unwrap();
        assert_ne!(trigger, owner);
        assert_eq!(s.display_clock_record(events[0].id), Some(trigger));
        assert_eq!(s.mp4_av2_preview_alpha(trigger).is_some(), delayed);
        assert_eq!(s.mp4_av2_preview_alpha(owner).is_some(), !delayed);
        assert_eq!(
            record_preview_compatible(&s, s.frame(trigger).unwrap()),
            !delayed
        );
    }
}

#[test]
fn grouped_overlay_preserves_equivalent_fractions_on_the_displayed_mask_after_clipping() {
    use mp4_formats::boxes::{CleanApertureBox, PixelAspectRatioBox, SampleGroupDescriptionEntry};

    // The second colour sample displays at CTS 11, the last alpha sample.
    // Extend only the trailing moov, leaving all offsets and media untouched.
    let original = include_bytes!("../av2-alpha-overlay.mp4");
    let (media, tail) = original.split_at(1678);
    assert_eq!(&tail[4..8], b"moov");
    let make = |offset: i32| {
        let mut movie = MovieBox::decode_exact(Bytes::copy_from_slice(&tail[8..])).unwrap();
        for (index, track) in movie.tracks.iter_mut().enumerate() {
            let table = &mut track.mdia.minf.stbl;
            let mut ratio = description(FourCC::PASR, 0);
            let mut aperture = description(FourCC::CASG, 0);
            let scale = (index + 1) as i32;
            ratio.entries[0] = SampleGroupDescriptionEntry::try_from(PixelAspectRatioBox {
                h_spacing: 4 * scale as u32,
                v_spacing: 3 * scale as u32,
            })
            .unwrap();
            aperture.entries[0] = SampleGroupDescriptionEntry::try_from(CleanApertureBox {
                clean_aperture_width_n: 120 * scale,
                clean_aperture_width_d: scale,
                clean_aperture_height_n: 90 * scale,
                clean_aperture_height_d: scale,
                horiz_off_n: if index == 0 { -1 } else { offset },
                horiz_off_d: 2 * scale,
                vert_off_n: 0,
                vert_off_d: scale,
            })
            .unwrap();
            table.sgpd.extend([ratio, aperture]);
            for kind in [FourCC::PASR, FourCC::CASG] {
                let map: &[(u32, u32)] = if index == 0 {
                    &[(1, 0), (1, 1), (10, 0)]
                } else {
                    &[(11, 0), (1, 1)]
                };
                table.sbgp.push(runs(kind, map));
            }
        }
        let moov = encode_box(FourCC::MOOV, &movie).unwrap();
        Bytes::from([media, &moov].concat())
    };
    let check = |bytes, aligned| {
        let s = Inputs::from_bytes("overlay-groups.mp4", bytes, None).unwrap();
        let planes = |track| {
            s.frames
                .iter()
                .filter(|f| {
                    f.track_id == TrackId(track)
                        && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                })
                .map(|f| f.id)
                .collect::<Vec<_>>()
        };
        let (colour, masks) = (planes(0), planes(1));
        assert_eq!((colour.len(), masks.len()), (12, 12));
        let binding = s.mp4_av2_alpha(TrackId(0)).unwrap();
        assert_eq!(binding.auxiliary_sample(colour[1]), Some(masks[11]));
        for (i, &id) in colour.iter().enumerate() {
            let mask = binding.auxiliary_sample(id).unwrap();
            assert_eq!(
                s.mp4_av2_preview_alpha(id),
                (i != 1 || aligned).then_some(mask)
            );
            // Both the second producer and the last record preview the
            // second picture, whose matching mask is the final sample.
            assert_eq!(
                record_preview_compatible(&s, s.frame(id).unwrap()),
                !matches!(i, 1 | 11) || aligned
            );
        }
        for (id, scale) in [(colour[1], 1), (masks[11], 2)] {
            let groups = s.mp4_visual_groups(id).unwrap();
            assert_eq!(
                groups.pixel_aspect_ratio.unwrap().entry.h_spacing,
                4 * scale
            );
            assert_eq!(
                groups.clean_aperture.unwrap().entry.horiz_off_d,
                2 * scale as i32
            );
        }
        let range = ExportRange {
            start_frame: colour[0].0 as usize,
            end_frame: colour[11].0 as usize,
            snap_to_gop_idr: false,
        };
        if !aligned {
            let err = s.export_plan(range).unwrap_err().to_string();
            assert!(
                err.contains("casg") && err.contains(&format!("#{}", colour[1].0)),
                "{err}"
            );
            assert!(
                s.export_plan(ExportRange {
                    end_frame: range.start_frame,
                    ..range
                })
                .is_ok()
            );
        }
        (s, range)
    };
    check(make(-1), false);
    let (session, range) = check(make(-2), true);
    let copy = analyzer_inputs::export_sample_bytes(&session, range).unwrap();
    check(copy, true);
}

#[test]
fn an_auxiliary_pasp_conflicts_even_outside_the_active_pasr_run() {
    use mp4_formats::boxes::PixelAspectRatioBox;

    let mut movie = movie(2);
    let table = &mut movie.tracks[1].mdia.minf.stbl;
    let SampleEntry::Av2 { pasp, .. } = &mut table.stsd.entries[0] else {
        unreachable!()
    };
    *pasp = Some(PixelAspectRatioBox {
        h_spacing: 1,
        v_spacing: 1,
    });
    table.sgpd.push(description(FourCC::PASR, 0));
    table.sbgp.push(runs(FourCC::PASR, &[(1, 0), (1, 1)]));
    let [colour, alpha] = samples().map(|s| s.repeat(2));
    let bytes = file_with_samples(&movie, &[&colour, &alpha]);
    let s = Inputs::from_bytes("conflict.mp4", bytes, None).unwrap();
    check(&s, TrackId(1), &[Some(FourCC::PASR); 2]);
}

#[test]
fn an_unmapped_auxiliary_sample_uses_its_declared_default() {
    let kind = FourCC::CASG;
    for default in [0, 1] {
        let mut movie = movie(1);
        movie.tracks[1]
            .mdia
            .minf
            .stbl
            .sgpd
            .push(description(kind, default));
        let bytes = file_with_samples(&movie, &samples());
        let s = Inputs::from_bytes("default.mp4", bytes, None).unwrap();
        check(&s, TrackId(1), &[(default == 1).then_some(kind)]);
    }
}

fn fragment_init() -> MovieBox {
    let mut movie = movie(0);
    movie.mvex = Some(MovieExtendsBox {
        mehd: None,
        trexs: movie
            .tracks
            .iter()
            .map(|t| TrackExtendsBox {
                full_header: FullBoxHeader::new(0, 0),
                track_id: t.tkhd.track_id,
                default_sample_description_index: 1,
                default_sample_duration: 40,
                default_sample_size: 0,
                default_sample_flags: SampleFlags::keyframe(),
            })
            .collect(),
        leva: None,
        treps: Vec::new(),
    });
    movie
}

fn fragment_header(movie: &MovieBox) -> Vec<u8> {
    let mut wire = build_mp4(movie, &[]).to_vec();
    wire[16..20].copy_from_slice(b"av02");
    wire
}

fn append_pair(
    wire: &mut Vec<u8>,
    movie: &MovieBox,
    seq: u32,
    edit: impl FnOnce(&mut mp4_formats::boxes::TrackFragmentBox),
) {
    let [colour, alpha] = samples();
    let fragment = |sample| av2_fragments::fragment(seq, 1, None, &[(sample, 40)]);
    let mut moof = fragment(colour);
    let mut mask = fragment(alpha).trafs.pop().unwrap();
    moof.trafs[0].tfhd.track_id = movie.tracks[0].tkhd.track_id;
    mask.tfhd.track_id = movie.tracks[1].tkhd.track_id;
    edit(&mut mask);
    moof.trafs.push(mask);
    let first = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
    moof.trafs[0].truns[0].data_offset = Some(first as i32);
    moof.trafs[1].truns[0].data_offset = Some((first + colour.len()) as i32);
    wire.extend(encode_box(FourCC::MOOF, &moof).unwrap());
    wire.extend(encode_raw_box(FourCC::MDAT, &[colour, alpha].concat()).unwrap());
}

#[test]
fn adjacent_video_edits_allow_an_open_fragment_tail_on_either_member() {
    use mp4_formats::boxes::{EditBox, EditListBox, EditListEntry};

    for split in [0, 1] {
        let mut movie = fragment_init();
        for (i, track) in movie.tracks.iter_mut().enumerate() {
            assert_eq!(movie.mvhd.timescale, track.mdia.mdhd.timescale);
            let entries = if i == split {
                &[(40, 0), (0, 40)][..]
            } else {
                &[(0, 0)][..]
            };
            track.edts = Some(EditBox {
                elst: Some(EditListBox {
                    full_header: FullBoxHeader::new(0, 0),
                    entries: entries
                        .iter()
                        .map(|&(segment_duration, media_time)| EditListEntry {
                            segment_duration,
                            media_time,
                            media_rate_integer: 1,
                            media_rate_fraction: 0,
                        })
                        .collect(),
                }),
            });
        }
        let mut wire = fragment_header(&movie);
        for seq in 1..=3 {
            append_pair(&mut wire, &movie, seq, |_| {});
        }
        let s = Inputs::from_bytes("open.mp4", wire.into(), None).unwrap();
        check(&s, TrackId(1), &[None; 3]);
        let times: Vec<_> = s
            .presentation()
            .displays()
            .iter()
            .filter(|e| s.presentation().action(e.trigger).unwrap().track == TrackId(0))
            .map(|e| s.display_time(e.id).unwrap().checked_micros().unwrap())
            .collect();
        assert_eq!(times, [0, 40_000, 80_000]);
    }
}

#[test]
fn sap_sample_groups_keep_fragment_indices_local_to_each_paired_track() {
    use av2_groups::{clip_movie, sap_map};

    let mut movie = fragment_init();
    movie.tracks[0]
        .mdia
        .minf
        .stbl
        .sgpd
        .push(description(FourCC::SAP, 1));
    let mut wire = fragment_header(&movie);
    for seq in 1..=3 {
        append_pair(&mut wire, &movie, seq, |mask| {
            if seq == 1 {
                mask.sgpd.push(description(FourCC::SAP, 0));
                // The unknown method has no members. There is nothing
                // to retarget or to write into the selected track.
                mask.sbgp.push(sap_map(3, &[(1, 0)]));
            } else {
                let mut local = description(FourCC::SAP, 0);
                local.entries[0].payload = Bytes::from(vec![seq as u8]);
                mask.sgpd.push(local);
                mask.sbgp.push(sap_map(1, &[(1, 0x10001)]));
            }
        });
    }
    let s = Inputs::from_bytes("alpha-sap.mp4", wire.into(), None).unwrap();
    check(&s, TrackId(1), &[None; 3]);
    let first = s
        .frames
        .iter()
        .find(|f| f.track_id == TrackId(0) && f.kind == FrameKind::VideoKey)
        .unwrap()
        .index;
    for end_frame in [first, s.frames.len() - 1] {
        let out = clip_movie(
            &s,
            ExportRange {
                start_frame: first,
                end_frame,
                snap_to_gop_idr: false,
            },
        );
        let colour = &out.tracks[0].mdia.minf.stbl;
        let alpha = &out.tracks[1].mdia.minf.stbl;
        let count = if end_frame == first { 1 } else { 3 };
        assert_eq!(colour.sbgp, [runs(FourCC::SAP, &[(count, 1)])]);
        assert_eq!(colour.sgpd[0].entries[0].payload[0], 1);
        if count == 1 {
            assert!(alpha.sbgp.is_empty() && alpha.sgpd.is_empty());
        } else {
            assert_eq!(alpha.sbgp, [sap_map(1, &[(1, 0), (1, 1), (1, 2)])]);
            assert_eq!(
                alpha.sgpd[0]
                    .entries
                    .iter()
                    .map(|e| e.payload[0])
                    .collect::<Vec<_>>(),
                [2, 3]
            );
        }
    }
}

#[test]
fn an_auxiliary_fragment_can_override_the_track_default_for_one_mask() {
    let kind = FourCC::PASR;
    let mut movie = fragment_init();
    movie.tracks[1]
        .mdia
        .minf
        .stbl
        .sgpd
        .push(description(kind, 1));
    let mut wire = build_mp4(&movie, &[]).to_vec();
    for seq in 1..=3 {
        append_pair(&mut wire, &movie, seq, |mask| {
            if seq == 1 {
                mask.sgpd.push(description(kind, 0x10000));
            } else if seq == 2 {
                mask.sgpd.push(description(kind, 0));
                mask.sbgp.push(runs(kind, &[(1, 0x10001)]));
            }
        });
    }
    let s = Inputs::from_bytes("fragments.mp4", wire.into(), None).unwrap();
    check(&s, TrackId(1), &[None, Some(kind), Some(kind)]);
}

#[test]
fn an_unresolved_auxiliary_track_is_not_counted_as_paired() {
    let mut movie = movie(1);
    movie.tracks[1].tkhd.width_fixed += 1;
    let bytes = file_with_samples(&movie, &samples());
    let s = Inputs::from_bytes("unmatched.mp4", bytes, None).unwrap();
    assert!(s.mp4_av2_alpha(TrackId(1)).unwrap().valid);
    assert!(!s.is_paired_auxiliary(TrackId(1)));
    movie.tracks[1].tkhd.width_fixed -= 1;
    movie.tracks[1].tref = None;
    let bytes = file_with_samples(&movie, &samples());
    let s = Inputs::from_bytes("unresolved.mp4", bytes, None).unwrap();
    assert!(!s.is_paired_auxiliary(TrackId(1)));
}

#[test]
fn late_essential_groups_cannot_pair_matching_prefixes() {
    use mp4_formats::boxes::SampleGroupDescriptionBox;
    let movie = fragment_init();
    let mut prefix = build_mp4(&movie, &[]).to_vec();
    append_pair(&mut prefix, &movie, 1, |_| {});
    let complete = Inputs::from_bytes("pair.mp4", Bytes::copy_from_slice(&prefix), None).unwrap();
    check(&complete, TrackId(1), &[None]);
    for slot in [1, 0] {
        // The second moof contains a single traf. Its sample is declared
        // but not indexed, leaving an apparently matching one-row prefix.
        let mut wire = prefix.clone();
        let sample = samples()[slot];
        let mut moof = av2_fragments::fragment(2, 1, Some(40), &[(sample, 40)]);
        moof.trafs[0].tfhd.track_id = movie.tracks[slot].tkhd.track_id;
        let mut group = SampleGroupDescriptionBox::decode_exact(
            &b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd"[..],
        )
        .unwrap();
        group.default_sample_description_index = Some(0x10001);
        moof.trafs[0].sgpd.push(group);
        let offset = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
        moof.trafs[0].truns[0].data_offset = Some(offset as i32);
        wire.extend(encode_box(FourCC::MOOF, &moof).unwrap());
        wire.extend(encode_raw_box(FourCC::MDAT, sample).unwrap());
        let s = Inputs::from_bytes("late.mp4", wire.into(), None).unwrap();
        let track = TrackId(slot as u32);
        let info = s.tracks[slot].container_info.as_ref().unwrap();
        assert_eq!(info.declared_sample_count, Some(2));
        assert_eq!(
            info.capabilities.reason,
            Some(TrackCapabilityReason::UnsupportedEssentialGroup {
                grouping_type: "esgh".into()
            })
        );
        assert!(info.capabilities.syntax_inspectable);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "MP4_UNSUPPORTED_ESSENTIAL_GROUP")
        );
        for id in [TrackId(0), TrackId(1)] {
            assert_eq!(s.indexed_samples(id), 1);
            assert!(s.mp4_av2_alpha(id).unwrap().valid);
            assert_eq!(
                s.mp4_descriptions(id)[0].status,
                Mp4DescriptionStatus::Supported
            );
        }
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
        let error = s.export_plan(range).unwrap_err().to_string();
        assert_eq!(
            (
                s.is_paired_auxiliary(TrackId(1)),
                s.mp4_av2_alpha(TrackId(0))
                    .unwrap()
                    .auxiliary_sample(colour.id),
                s.mp4_av2_preview_alpha(colour.id),
                record_preview_compatible(&s, colour)
            ),
            (false, None, None, false),
            "blocked track {track:?}, export: {error}",
        );
        assert!(
            error.contains("esgh") && error.contains(&format!("#{}", track.0)),
            "{error}"
        );
    }
}
