//! AV2-ISOBMFF §6.1 and MPEG w25931 K.2.3 track declarations.

use super::*;
use mp4_formats::boxes::ColourInformationBox;

fn declare(codecs: &str) -> ManifestCodecs {
    assert!(ManifestCodecs::mentions_av2(Some(codecs)));
    let result = ManifestCodecs::parse(Some(codecs)).unwrap();
    assert!(result.declares_av2());
    result
}

fn srgb(entry: &mut SampleEntry, full_range_flag: bool) {
    let SampleEntry::Av2 { visual_ext, .. } = entry else {
        panic!()
    };
    visual_ext.colr = Some(ColourInformationBox {
        colour_type: ColourType::Nclx {
            colour_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 1,
            full_range_flag,
        },
    });
}

#[test]
fn unmapped_channels_cannot_be_projected_to_ordinary_video() {
    use mp4_adapter::{demux::SampleInterpreter, track::av2_unmapped_channels};
    use mp4_formats::boxes::PixelChannelId;

    for (kind, codec, start, channel) in [
        (Av02, "av02.0000M", 68, PixelChannelId::FourthColour),
        (Au02, "au02.0000M", 46, PixelChannelId::FourthColour),
        (Av02, "av02.0000M", 68, PixelChannelId::Unused),
        (Au02, "au02.0000M", 46, PixelChannelId::Unused),
    ] {
        let wire = custom_stream(
            kind,
            |ftyp, movie| {
                ftyp.compatible_brands.push(FourCC::CMFC);
                let entry = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
                let SampleEntry::Av2 {
                    pixi: Some(pixi), ..
                } = entry
                else {
                    panic!()
                };
                assert!(av2_unmapped_channels(Some(pixi)).next().is_none());
                let mut channels = pixi.channels().to_vec();
                channels[2].channel_idc = channel;
                *pixi = Av2PixelInformationBox::try_new(Av2BitDepth::Eight, channels).unwrap();
                assert!(av2_unmapped_channels(Some(pixi)).eq([channel]));
            },
            &[(1, &IVF[start..286])],
        );
        let (_, movie) = init(&wire);
        let entry = &movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
        assert!(matches!(
            decode_sample_entry(entry),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        assert!(Mp4Demuxer::open(Cursor::new(&wire), Default::default()).is_err());
        let (_, moov) = extract_top_level_boxes(&wire)
            .into_iter()
            .find(|(kind, _)| *kind == FourCC::MOOV)
            .unwrap();
        let (reader, _) = SampleInterpreter::new(&movie, &movie.tracks[0], &moov, 8, 0);
        assert!(reader.description(1).is_none());

        let mut manifest = Fmp4StreamDemuxEngine::new_manifest(Default::default());
        manifest.set_manifest_codecs(declare(codec));
        for mut reader in [
            Fmp4StreamDemuxEngine::new_http(Default::default()),
            Fmp4StreamDemuxEngine::new_cmaf(Default::default()),
            manifest,
        ] {
            let mut out = Vec::new();
            let error = reader.push_bytes(&wire, &mut out).unwrap_err();
            assert!(
                yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
                    .any(|e| matches!(e, Mp4AdapterError::UnsupportedCodec(_))),
                "{error:?}"
            );
            assert!(out.is_empty());
        }
    }
}

#[test]
fn av2_descriptor_binds_nclx_for_every_selected_slot_and_reinitializes_on_colour_change() {
    for (kind, codec, start) in [(Av02, "av02", 68), (Au02, "au02", 46)] {
        let wire = custom_stream(
            kind,
            |ftyp, movie| {
                ftyp.compatible_brands.push(FourCC::CMFC);
                let table = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries;
                srgb(&mut table[0], false);
                table.push(table[0].clone());
                srgb(&mut table[1], true);
            },
            &[(1, &IVF[start..286]), (2, &IVF[start..286])],
        );
        let mut demux = Fmp4StreamDemuxEngine::new_manifest(Default::default());
        demux.set_manifest_codecs(declare(&format!(
            "mp4a.40.2, desc.codec={codec}.0000M+colr=1.13.1"
        )));
        let mut out = Vec::new();
        for chunk in wire.chunks(21) {
            demux.push_bytes(chunk, &mut out).unwrap();
        }
        demux.finish_eof().unwrap();
        let ranges = out
            .iter()
            .filter_map(|frame| {
                let MediaFrame::Video {
                    payload: VideoFrameUnit::Av2 { unit },
                    ..
                } = frame
                else {
                    return None;
                };
                let config = unit.config().unwrap();
                assert_eq!(config.sequence_is_external(), kind == Av02);
                let color = config.color().unwrap();
                assert_eq!(
                    (
                        color.primaries.as_u8(),
                        color.transfer.as_u8(),
                        color.matrix.as_u8()
                    ),
                    (1, 13, 1)
                );
                Some(color.full_range)
            })
            .collect::<Vec<_>>();
        assert_eq!(ranges, [false, true]);

        // Attribute order and unused nibble have no effect on the declaration.
        demux.set_manifest_codecs(declare(&format!("desc.colr=1.13.1+codec={codec}.0F00M")));
        demux.finish_eof().unwrap();
        demux.set_manifest_codecs(declare(&format!("desc.colr=1.1.1+codec={codec}.0000M")));
        assert!(matches!(
            demux.finish_eof(),
            Err(Mp4AdapterError::MissingMoov)
        ));
        out.clear();
        assert!(matches!(
            demux.push_bytes(&wire, &mut out),
            Err(Mp4AdapterError::Av2ManifestMismatch { .. })
        ));
        assert!(out.is_empty());
    }
}

#[test]
fn av2_descriptor_rejects_unverifiable_or_ambiguous_requirements_before_initialization() {
    for token in [
        "desc.codec=av02.0000M+colr=1.13.1+usecase=valpha",
        "desc.usecase=valphastereo+codec=av02.0000M",
        "desc.codec=au02.0000M+usecase=vstereo",
        "desc.codec=au02.0000M+subsample=420+colr=1.13.1",
        "desc.colr=255.13.1+codec=av02.0000M",
        "desc.colr=1.255.1+codec=av02.0000M",
        "desc.colr=1.15.1+codec=av02.0000M",
        "desc.colr=1.13.255+codec=av02.0000M",
        "desc.colr=1.13.1+codec=av02.0050M",
        "desc.codec=au02.000MM+colr=1.13.1",
        "desc.codec=av02.0000M+unknown=1",
        "desc.codec=av02.0000M+colr=1.13.1+colr=1.13.1",
        "desc.codec=av02.0000M+codec=av02.0000M+colr=1.13.1",
        "desc.codec=hvc1+codec=av02.0000M+colr=1.13.1",
        "desc.codec=av02.0000M+colr=1.13.1,av02.0000M",
        "av02.0000M,desc.colr=1.13.1",
        "desc.usecase=valpha,av02.0000M",
        "desc.codec=hvc1+colr=1.13.1,desc.codec=av02.0000M+colr=1.13.1",
        "desc.codec=av02.0000M+colr=1.13.1,desc.codec=au02.0000M+colr=1.13.1",
        "desc.codec=av02.0000M+colr=1.13.1,",
        "DESC.CODEC=av02.0000M+colr=1.13.1",
        "desc.codec= av02.0000M+colr=1.13.1",
        "desc.codec=AV02.0000M+colr=1.13.1",
    ] {
        assert!(ManifestCodecs::mentions_av2(Some(token)), "{token}");
        assert!(ManifestCodecs::parse(Some(token)).is_err(), "{token}");
    }
    let bad = "mp4a.40.2, desc.codec=au02.004aH+colr=1.13.1";
    assert!(matches!(ManifestCodecs::parse(Some(bad)),
        Err(Mp4AdapterError::InvalidAv2Codec { index: 1, source }) if source.byte_offset == Some(19) && source.bytes == 1));
    assert!(!ManifestCodecs::mentions_av2(Some(
        "desc.codec=hvc1+colr=1.13.1"
    )));
}

#[test]
fn av2_descriptor_cannot_borrow_another_slot_or_track_or_guess_an_absent_colour() {
    let declared = declare("desc.codec=au02.0000M+colr=1.13.1");
    for case in ["absent", "slot", "track", "entry", "limits"] {
        let wire = custom_stream(
            Au02,
            |ftyp, movie| {
                ftyp.compatible_brands.push(FourCC::CMFC);
                let table = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries;
                match case {
                    "absent" => {
                        let SampleEntry::Av2 {
                            visual_ext, pixi, ..
                        } = &mut table[0]
                        else {
                            panic!()
                        };
                        visual_ext.colr = None;
                        *pixi = None;
                    }
                    "slot" => {
                        table.push(table[0].clone());
                        srgb(&mut table[0], false);
                    }
                    "track" => {
                        srgb(&mut table[0], true);
                        let mut extra = movie.tracks[0].clone();
                        extra.tkhd.track_id = movie.mvhd.next_track_id;
                        movie.mvhd.next_track_id += 1;
                        let trexs = &mut movie.mvex.as_mut().unwrap().trexs;
                        let mut trex = trexs[0];
                        trex.track_id = extra.tkhd.track_id;
                        trexs.push(trex);
                        movie.tracks.push(extra);
                    }
                    _ => srgb(&mut table[0], true),
                }
            },
            &[],
        );
        let binding = match case {
            "entry" => declare("desc.codec=av02.0000M+colr=1.13.1"),
            "limits" => declare("desc.codec=au02.004AH+colr=1.13.1"),
            _ => declared,
        };
        let (_, movie) = init(&wire);
        let selected = movie.tracks[0].tkhd.track_id;
        let mut demux = Fmp4StreamDemuxEngine::new_manifest(Fmp4StreamDemuxConfig {
            demux: Mp4DemuxConfig {
                video_track_id: Some(selected),
                ..Default::default()
            },
            ..Default::default()
        });
        demux.set_manifest_codecs(binding);
        let mut out = Vec::new();
        let result = demux.push_bytes(&wire, &mut out);
        assert!(
            matches!(result, Err(Mp4AdapterError::Av2ManifestMismatch { track_id: Some(id) }) if id == selected),
            "{case}: {result:?}"
        );
        assert!(demux.file_info().is_none() && out.is_empty());
    }
}

#[test]
fn av2_descriptor_cannot_override_an_in_band_operating_point_colour_conflict() {
    // The track and manifest agree on sRGB but the active OPS signals BT.709.
    let ops = [9, 0x48, 9, 0, 4, 3, 0x20, 4, 0x40, 0x40];
    let sample = [ops.as_slice(), &IVF[46..286]].concat();
    let wire = custom_stream(
        Au02,
        |ftyp, movie| {
            ftyp.compatible_brands.push(FourCC::CMFC);
            srgb(&mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0], false);
        },
        &[(1, &sample)],
    );
    let mut demux = Fmp4StreamDemuxEngine::new_manifest(Default::default());
    demux.set_manifest_codecs(declare("desc.codec=au02.0000M+colr=1.13.1"));
    let mut out = Vec::new();
    let error = demux.push_bytes(&wire, &mut out).unwrap_err();
    assert!(matches!(error, Mp4AdapterError::DecodeVideoSample(_)));
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "mp4.av2_config_mismatch");
    let detail = report.to_string();
    assert!(detail.contains("track_id=1 description_index=1"));
    assert!(detail.contains(&format!("file_offset={}", wire.len() - sample.len())));
    assert!(out.iter().all(|frame| !frame.is_video()));
}
