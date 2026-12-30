//! AV2-ISOBMFF §§3.2.3, 3.3.3 and 3.4.1. Keep the original SVT
//! sequence and tile data and add independent §5.15 CI vectors.

use super::*;
use codec_av2::content::{Av2ChromaPosition, Av2Color, Av2MatrixCoefficients};
use mp4_formats::boxes::{PixelAspectRatioBox, PixelChannelId};
use wire_codec::cicp::CicpMatrixCoefficientsV4 as CicpMatrixCoefficients;

pub(super) fn interpreted(payload: &'static [u8]) -> Av2TemporalUnit {
    let ci = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::ContentInterpretation),
        Bytes::from_static(payload),
    )
    .unwrap();
    Av2TemporalAssembler::default()
        .assemble_external_unit(
            46,
            vec![
                Av2Obu::decode_exact(&IVF[46..68]).unwrap(),
                ci,
                Av2Obu::decode_exact(&IVF[68..286]).unwrap(),
            ],
        )
        .unwrap()
}

#[test]
fn ci_projects_to_colr_pixi_and_pasp_without_fabricating_an_obu_or_offset() {
    // BT.2100 PQ preset, full range, both chroma positions top-left, SAR 4:3.
    let source = interpreted(&[0x38, 0x56, 0xc3, 0x90]);
    let original = source.config().unwrap().clone();
    assert!(!original.content_is_external());
    assert_eq!(original.content_offset(), Some(68));
    let input = [configuration(&source), video(source, 0, 0)];
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let wire = encoded(kind, fragmented, &input);
            let (_, movie) = init(&wire);
            let entry = &movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
            let SampleEntry::Av2 {
                config,
                pixi: Some(pixi),
                pasp,
                visual_ext,
                ..
            } = entry
            else {
                panic!()
            };
            assert!(config.obus().iter().all(|o| o.sequence_header().is_some()));
            assert!(matches!(
                visual_ext.colr.as_ref().unwrap().colour_type,
                ColourType::Nclx {
                    colour_primaries: 9,
                    transfer_characteristics: 16,
                    matrix_coefficients: 9,
                    full_range_flag: true
                }
            ));
            assert_eq!(
                *pasp,
                Some(PixelAspectRatioBox {
                    h_spacing: 4,
                    v_spacing: 3
                })
            );
            assert!(pixi.channels()[0].subsampling.is_none());
            for plane in &pixi.channels()[1..] {
                let grid = plane.subsampling.unwrap();
                assert_eq!((grid.subsampling_type, grid.subsampling_location), (2, 2));
            }
            let (_, mdat) = extract_top_level_boxes(&wire)
                .into_iter()
                .find(|(cc, _)| *cc == FourCC::MDAT)
                .unwrap();
            let first = if kind == Av02 { 68 } else { 46 };
            assert_eq!(mdat.as_ref(), &IVF[first..286]);

            let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
            let frames: Vec<_> = std::iter::from_fn(|| file.next_frame().unwrap()).collect();
            let [
                _,
                MediaFrame::VideoConfig { config, .. },
                MediaFrame::Video {
                    payload: VideoFrameUnit::Av2 { unit },
                    ..
                },
            ] = frames.as_slice()
            else {
                panic!()
            };
            let VideoConfig::Av2(active) = config.as_ref() else {
                panic!()
            };
            assert!(active.content_is_external());
            assert!(active.content_offset().is_none() && active.content_obu().is_none());
            assert!(active.same_coding_parameters(&original));
            assert!(active.same_decoder_config(unit.config().unwrap()));
            assert_eq!(active.color(), original.color());
            let ci = active.content_interpretation().unwrap();
            assert_eq!(ci.aspect_ratio.unwrap().ratio(), Some((4, 3)));
            let grid = ci.chroma_positions.unwrap();
            assert_eq!(
                grid.ci_chroma_sample_position_top,
                Av2ChromaPosition::TopLeft
            );
            assert_eq!(
                grid.ci_chroma_sample_position_bottom,
                Av2ChromaPosition::TopLeft
            );
            let remuxed = encoded(kind, !fragmented, &frames);
            assert_eq!(
                init(&remuxed).1.tracks[0].mdia.minf.stbl.stsd.entries[0],
                *entry
            );
        }
    }
}

#[test]
fn equivalent_presets_share_an_entry_but_colour_changes_require_a_new_one() {
    let preset = interpreted(&[0x20, 0x24]); // BT.709, studio range
    let explicit = interpreted(&[0x20, 0, 0x20, 0x20, 0x24]); // 1, 1, 1
    let other = interpreted(&[0x20, 0, 0x20, 0x22, 0x34]); // 1, 1, YCgCo-Ro, full
    assert_eq!(
        preset.config().unwrap().color(),
        explicit.config().unwrap().color()
    );
    let mut live = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    live.push_frame(&configuration(&preset)).unwrap();
    live.push_frame(&video(explicit.clone(), 0, 0)).unwrap();
    assert!(
        !live
            .push_frame_traced(&configuration(&explicit))
            .unwrap()
            .accepted
    );
    assert!(matches!(
        live.push_frame(&configuration(&other)),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    assert!(matches!(
        live.push_frame(&video(other.clone(), STEP, STEP)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    live.finish_eof().unwrap();
    assert_eq!(live.stats().video_frames, 1);

    let mut wire = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut wire);
    let config = configuration(&preset);
    mux.write_frame(&config).unwrap();
    assert!(
        mux.write_sample(&configuration(&other), raw(&IVF[68..286], 0, true))
            .is_err()
    );
    mux.write_sample(&config, raw(&IVF[68..286], 0, true))
        .unwrap();
    mux.write_frame(&configuration(&other)).unwrap();
    mux.write_frame(&video(other, STEP, STEP)).unwrap();
    mux.finish().unwrap();
    let (_, movie) = init(wire.get_ref());
    assert_eq!(movie.tracks[0].mdia.minf.stbl.stsd.entries.len(), 2);
    let mut reader = Mp4Demuxer::open(Cursor::new(wire.get_ref()), Default::default()).unwrap();
    let colors: Vec<_> = std::iter::from_fn(|| reader.next_frame().unwrap())
        .filter_map(|frame| match frame {
            MediaFrame::VideoConfig { config, .. } => match *config {
                VideoConfig::Av2(active) => active.color(),
                _ => panic!(),
            },
            _ => None,
        })
        .collect();
    assert_eq!(colors.len(), 2);
    assert_eq!(colors[0], preset.config().unwrap().color().unwrap());
    assert_eq!(
        colors[1].matrix,
        Av2MatrixCoefficients::Cicp(CicpMatrixCoefficients::YCgCoRo)
    );
    assert!(colors[1].full_range);
}

#[test]
fn unrepresentable_interpretations_cannot_replace_the_prepared_plan() {
    let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
    let initial = av2_frames();
    mux.write_frame(&initial[0]).unwrap();
    for payload in [
        &[0x20, 0xa2][..],                      // reserved colour preset 6
        &[0x20, 0, 0x21, 0xe0, 0x24],           // AV2 reserves transfer 15
        &[0x10, 0xa4],                          // different positions for the two fields
        &[0x80, 0x40],                          // interlaced field
        &[0x84, 0, 0, 0, 1, 0, 0, 0, 30, 0x20], // interlaced with a display clock
    ] {
        let unit = interpreted(payload);
        assert!(mux.write_frame(&configuration(&unit)).is_err());
    }
    mux.write_frame(&initial[1]).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 1);

    let (_, mut movie) = init(&encoded(Av02, true, &initial[..2]));
    let entry = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
    let SampleEntry::Av2 { visual_ext, .. } = entry else {
        panic!()
    };
    let ColourType::Nclx {
        colour_primaries, ..
    } = &mut visual_ext.colr.as_mut().unwrap().colour_type
    else {
        panic!()
    };
    *colour_primaries = 257; // not an eight-bit CICP code
    assert!(decode_sample_entry(entry).is_err());
}

// §§3.2.3.1, 3.3.4. Without nclx, the active point is the only colour
// declaration. Both encodings select embedded layer 0 at temporal layer 0.
pub(super) const FULL_709: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40];
const STUDIO_709: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x20, 4, 0x40, 0x40];
const CLEAR_1: &[u8] = &[3, 0x48, 8, 0x40];
const NO_COLOR: &[u8] = &[8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];

// The SVT sequence extended to T0 and T1, with the default dependencies.
pub(super) fn temporal_key(ops: &[u8]) -> Vec<u8> {
    let sequence: &[u8] = &[
        0x16, 4, 0x80, 0x0a, 4, 0x19, 0xbf, 0xdf, 0x54, 0x20, 0xf1, 0x77, 0x34, 0x98, 0xc5, 0x95,
        0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd0, 0x80,
    ];
    [ops, sequence, &IVF[68..286]].concat()
}

#[test]
fn au02_applies_inherited_point_colour_only_to_selected_temporal_layers() {
    let color = Some(Av2Color::try_new(1, 1, 1, true).unwrap());
    let mut t1 = IVF[300..530].to_vec();
    t1[2] |= 1;
    let mut both = FULL_709.to_vec();
    both[8] = 0xc0;
    for (point, expected) in [
        (FULL_709, vec![color, None, color]),
        (both.as_slice(), vec![color]),
    ] {
        let key = temporal_key(point);
        let later_key = temporal_key(&[]);
        let wire = custom_stream(
            Au02,
            |_, movie| {
                let SampleEntry::Av2 {
                    visual_ext, pixi, ..
                } = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
                else {
                    panic!()
                };
                visual_ext.colr = None;
                *pixi = None;
            },
            &[(1, &key), (1, &t1), (1, &later_key)],
        );
        assert_eq!(published_colors(&wire, 3), expected);
        // Excluding one picture must not cancel the point or synthesize CI.
        assert_eq!(
            annex_b::extract(&wire),
            [
                [&IVF[44..46], &key].concat(),
                [&IVF[298..300], &t1].concat(),
                [&IVF[44..46], &later_key].concat(),
            ]
        );
    }
}

#[test]
fn au02_checks_nclx_against_the_points_that_select_each_picture() {
    let key = temporal_key(&[]);
    let mut t1 = IVF[300..530].to_vec();
    t1[2] |= 1;
    // The default entry carries [2, 2, 2, studio]. A specified triplet
    // contradicts it even at matching range, but only when T0 recurs.
    for point in [FULL_709, STUDIO_709] {
        let update = [point, &t1].concat();
        let valid = custom_stream(Au02, |_, _| {}, &[(1, &key), (1, &update)]);
        assert_eq!(published_colors(&valid, 2), [None]);
        let conflict = custom_stream(Au02, |_, _| {}, &[(1, &key), (1, &update), (1, &key)]);
        let mut live = Fmp4StreamDemuxEngine::new(Default::default());
        let mut out = Vec::new();
        let failure = live.push_bytes(&conflict, &mut out).unwrap_err();
        assert!(
            yams_diagnostics::typed_causes::<Mp4AdapterError>(&failure)
                .any(|e| matches!(e, Mp4AdapterError::Av2ConfigurationMismatch))
        );
    }

    // §3.2.3.1 allows the opposite direction. nclx supplies the primaries
    // left unspecified by this explicit (2, 1, 1, full) point.
    let partial = temporal_key(&[12, 0x48, 9, 0, 4, 6, 0, 0x40, 0x20, 0x30, 4, 0x40, 0x40]);
    let valid = custom_stream(
        Au02,
        |_, movie| {
            let SampleEntry::Av2 { visual_ext, .. } =
                &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
            else {
                panic!()
            };
            visual_ext.colr.as_mut().unwrap().colour_type = ColourType::Nclx {
                colour_primaries: 1,
                transfer_characteristics: 1,
                matrix_coefficients: 1,
                full_range_flag: true,
            };
        },
        &[(1, &partial)],
    );
    assert_eq!(
        published_colors(&valid, 1),
        [Some(Av2Color::try_new(1, 1, 1, true).unwrap())]
    );
}

#[test]
fn au02_projection_compares_the_inherited_map_even_when_both_points_select_the_key() {
    let mut both = FULL_709.to_vec();
    both[8] = 0xc0;
    let unit = |source: &mut Av2TemporalAssembler, offset, point: &[u8]| {
        let records = Av2ObuStream::decode_exact(temporal_key(point).as_slice()).unwrap();
        source.assemble_external_unit(offset, records.obus).unwrap()
    };
    let mut one = Av2TemporalAssembler::default();
    let mut two = Av2TemporalAssembler::default();
    let first = unit(&mut one, 0, FULL_709);
    unit(&mut two, 0, &both);
    let inherited = unit(&mut one, 500, &[]);
    let other = unit(&mut two, 500, &[]);
    let mut wire = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut wire, Au02);
    mux.write_frame(&configuration(&first)).unwrap();
    mux.write_frame(&video(first, 0, 0)).unwrap();
    assert!(matches!(
        mux.write_frame(&video(other, STEP, STEP)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_frame(&video(inherited, STEP, STEP)).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
}

fn ops_movie(kind: Av2SampleEntryKind, ops: &[u8], later: &[&[u8]]) -> Vec<u8> {
    ops_movie_with_aspect(kind, ops, later, None)
}

fn ops_movie_with_aspect(
    kind: Av2SampleEntryKind,
    ops: &[u8],
    later: &[&[u8]],
    aspect: Option<PixelAspectRatioBox>,
) -> Vec<u8> {
    let headers = [ops, &IVF[46..68]].concat();
    let key = match kind {
        Au02 => [headers.as_slice(), &IVF[68..286]].concat(),
        Av02 => IVF[68..286].to_vec(),
    };
    let mut samples = vec![(1, key.as_slice())];
    samples.extend(later.iter().map(|&sample| (1, sample)));
    custom_stream(
        kind,
        |_, movie| {
            let SampleEntry::Av2 {
                config,
                pixi,
                visual_ext,
                pasp,
                ..
            } = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
            else {
                panic!()
            };
            visual_ext.colr = None;
            *pasp = aspect;
            if kind == Av02 {
                // av02 requires pixi. Unspecified channels do not require
                // the nclx box that would mask the OPS fallback (§3.2.3.2).
                let mut channels = pixi.as_ref().unwrap().channels().to_vec();
                for channel in &mut channels {
                    channel.channel_idc = PixelChannelId::Unspecified;
                }
                *pixi =
                    Some(Av2PixelInformationBox::try_new(Av2BitDepth::Eight, channels).unwrap());
                let records = Av2ObuStream::decode_exact(headers.as_slice()).unwrap();
                *config = OutOfBandAv2CodecConfigurationBox::try_new(records.obus)
                    .unwrap()
                    .try_into()
                    .unwrap();
            } else {
                *pixi = None;
            }
        },
        &samples,
    )
}

// An effective change must publish a new configuration before the sample.
// A repeated declaration at another physical offset must not republish it.
fn published_colors(file: &[u8], count: usize) -> Vec<Option<Av2Color>> {
    let mut reader = Mp4Demuxer::open(Cursor::new(file), Default::default()).unwrap();
    let mut colors = Vec::new();
    let mut last = None;
    let mut pictures = 0;
    while let Some(frame) = reader.next_frame().unwrap() {
        match frame {
            MediaFrame::VideoConfig { config, .. } => {
                let VideoConfig::Av2(active) = *config else {
                    panic!()
                };
                colors.push(active.color());
                last = Some(active);
            }
            MediaFrame::Video {
                payload: VideoFrameUnit::Av2 { unit },
                ..
            } => {
                let config = unit.config().unwrap();
                assert!(last.as_ref().unwrap().same_decoder_config(config));
                assert_eq!(config.color().is_some(), config.content_is_external());
                assert!(config.content_obu().is_none() && config.content_offset().is_none());
                pictures += 1;
            }
            MediaFrame::Metadata { .. } => {}
            _ => panic!(),
        }
    }
    assert_eq!(pictures, count);
    colors
}

// Inspect the reconstructed stream independently of MP4. A carried
// aspect ratio is fixed CI. The colour still belongs to its live OPS.
fn replay_ops(output: &[Bytes], aspect: Option<(u32, u32)>) -> Vec<Option<Av2Color>> {
    let mut replay = Av2TemporalAssembler::default();
    let mut offset = 0;
    let mut colors = Vec::new();
    for (i, bytes) in output.iter().enumerate() {
        let records = Av2ObuStream::decode_exact(bytes.clone()).unwrap();
        assert_eq!(
            records
                .obus
                .iter()
                .filter(|o| o.content_interpretation().is_some())
                .count(),
            usize::from(aspect.is_some() && i == 0)
        );
        for obu in records.obus {
            let len = obu.encoded_len();
            assert!(replay.push(offset, obu).unwrap().is_none());
            offset += len;
        }
        let unit = replay.finish().unwrap().unwrap();
        let config = unit.config().unwrap();
        assert_eq!(config.color(), None);
        assert_eq!(
            config
                .content_interpretation()
                .and_then(|ci| ci.aspect_ratio)
                .and_then(|sar| sar.ratio()),
            aspect
        );
        colors.push(match unit.operating_point_colors() {
            [] => None,
            [one] => Some(one.info.color().unwrap()),
            _ => panic!("unexpected OPS colour"),
        });
    }
    colors
}

#[test]
fn ops_colour_persists_without_republication_and_roundtrips_through_annex_b() {
    let color = Av2Color::try_new(1, 1, 1, true).unwrap();
    for kind in [Au02, Av02] {
        for repeated in [false, true] {
            let delta = [if repeated { FULL_709 } else { &[] }, &IVF[300..530]].concat();
            let wire = ops_movie(kind, FULL_709, &[&delta, &IVF[532..551]]);
            assert_eq!(published_colors(&wire, 3), [Some(color)]);
            let output = annex_b::extract(&wire);
            assert_eq!(output.len(), 3);
            assert_eq!(replay_ops(&output, None), [Some(color); 3]);
        }
    }
}

#[test]
fn ops_colour_uses_only_the_last_live_slot_in_the_sample_or_av2c() {
    let studio = Av2Color::try_new(1, 1, 1, false).unwrap();
    for kind in [Au02, Av02] {
        for (update, expected) in [
            (CLEAR_1, None),
            (NO_COLOR, None),
            (STUDIO_709, Some(studio)),
        ] {
            let ops = [FULL_709, update].concat();
            let wire = ops_movie(kind, &ops, &[&IVF[300..530]]);
            assert_eq!(published_colors(&wire, 2), [expected]);
            let output = annex_b::extract(&wire);
            assert_eq!(replay_ops(&output, None), [expected; 2]);
        }
    }
}

pub(super) fn changing_ops_movie(aspect: Option<PixelAspectRatioBox>) -> Vec<u8> {
    let replacement = [STUDIO_709, &IVF[300..530]].concat();
    let clear = [CLEAR_1, &IVF[532..551]].concat();
    ops_movie_with_aspect(Au02, FULL_709, &[&replacement, &clear], aspect)
}

#[test]
fn ops_colour_change_and_removal_take_effect_before_their_own_samples() {
    let full = Av2Color::try_new(1, 1, 1, true).unwrap();
    let studio = Av2Color::try_new(1, 1, 1, false).unwrap();
    let expected = [Some(full), Some(studio), None];
    let wire = changing_ops_movie(None);
    assert_eq!(published_colors(&wire, 3), expected);
    let output = annex_b::extract(&wire);
    assert_eq!(
        output,
        [
            [&IVF[44..46], FULL_709, &IVF[46..286]].concat(),
            [&IVF[298..300], STUDIO_709, &IVF[300..530]].concat(),
            [&IVF[530..532], CLEAR_1, &IVF[532..551]].concat(),
        ]
    );
    assert_eq!(replay_ops(&output, None), expected);
    let aspect = PixelAspectRatioBox {
        h_spacing: 4,
        v_spacing: 3,
    };
    let wire = changing_ops_movie(Some(aspect));
    assert_eq!(replay_ops(&annex_b::extract(&wire), Some((4, 3))), expected);
}

#[test]
fn a_later_closed_key_cannot_restore_an_inherited_ops_on_its_own() {
    use mp4_adapter::{demux::Av2AnnexBExtractor, mux::Av2RemuxEntry};
    let key = &IVF[46..286];
    let first = Bytes::from([FULL_709, key].concat());
    let wire = ops_movie(Au02, FULL_709, &[key]);
    let color = Av2Color::try_new(1, 1, 1, true).unwrap();
    assert_eq!(published_colors(&wire, 2), [Some(color)]);
    let [declared] = remux::extents(&wire).try_into().unwrap();
    let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
    let header = std::iter::from_fn(|| reader.next_frame().unwrap())
        .find(|frame| matches!(frame, MediaFrame::VideoConfig { .. }))
        .unwrap();
    let mut extractor = Av2AnnexBExtractor::decode_exact(declared.clone()).unwrap();
    let entry = Av2RemuxEntry::decode_exact(declared.clone(), 1).unwrap();
    let mut target = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut target);
    mux.write_av2_remux_config(&entry, &header).unwrap();
    assert!(matches!(
        extractor.extract_sample(&header, 500, sample_clock(1), Bytes::from_static(key)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    assert!(matches!(
        mux.write_sample(&header, raw(key, 0, true)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    let mut output = Vec::new();
    for (i, payload) in [first, Bytes::from_static(key)].into_iter().enumerate() {
        output.push(
            extractor
                .extract_sample(
                    &header,
                    100 + i as u64 * 400,
                    sample_clock(i as u64),
                    payload.clone(),
                )
                .unwrap(),
        );
        mux.write_sample(
            &header,
            RemuxSample {
                sap_groups: None,
                visual_groups: None,
                payload,
                ..raw(&[], i as u64, true)
            },
        )
        .unwrap();
    }
    assert_eq!(mux.finish().unwrap().video_frames, 2);
    assert_eq!(remux::extents(target.get_ref()), [declared]);
    assert_eq!(annex_b::extract(target.get_ref()), output);
    assert_eq!(replay_ops(&output, None), [Some(color); 2]);
}

#[test]
fn typed_mux_cannot_leak_another_streams_ops_colour_across_a_closed_access_point() {
    let key = |source: &mut Av2TemporalAssembler, offset, headers: &[u8]| {
        let bytes = [headers, &IVF[46..286]].concat();
        let records = Av2ObuStream::decode_exact(bytes.as_slice()).unwrap();
        source.assemble_external_unit(offset, records.obus).unwrap()
    };
    let mut source = Av2TemporalAssembler::default();
    let first = key(&mut source, 500, FULL_709);
    let inherited = key(&mut source, 1000, &[]);
    let unrelated = key(&mut Av2TemporalAssembler::default(), 1000, &[]);
    // These two access points have identical physical samples. Only the
    // first stream still carries ID 1 from the preceding coded sequence.
    assert_eq!(
        first.operating_point_colors(),
        inherited.operating_point_colors()
    );
    assert!(unrelated.operating_point_colors().is_empty());
    let mut wire = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new_with_av2_entry(&mut wire, Au02);
    mux.write_frame(&configuration(&first)).unwrap();
    mux.write_frame(&video(first, 0, 0)).unwrap();
    assert!(matches!(
        mux.write_frame(&video(unrelated, STEP, STEP)),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    mux.write_frame(&video(inherited, STEP, STEP)).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
    assert_eq!(
        published_colors(wire.get_ref(), 2),
        [Some(Av2Color::try_new(1, 1, 1, true).unwrap())]
    );
}

#[test]
fn independent_ops_colours_must_agree_until_the_conflicting_slot_is_cleared() {
    let mut second = STUDIO_709.to_vec();
    second[2] = 0x11; // ID 2, one point
    for kind in [Av02, Au02] {
        let active = [FULL_709, &second].concat();
        let mut live = Fmp4StreamDemuxEngine::new(Default::default());
        let mut out = Vec::new();
        let failure = live
            .push_bytes(&ops_movie(kind, &active, &[]), &mut out)
            .unwrap_err();
        assert!(
            yams_diagnostics::typed_causes::<Mp4AdapterError>(&failure)
                .any(|e| matches!(e, Mp4AdapterError::Av2ConfigurationMismatch))
        );
        assert!(!out.iter().any(MediaFrame::is_video));
        let cleared = [active.as_slice(), CLEAR_1].concat();
        assert_eq!(
            published_colors(&ops_movie(kind, &cleared, &[]), 1),
            [Some(Av2Color::try_new(1, 1, 1, false).unwrap())]
        );
    }
}

#[test]
fn raw_remux_keeps_inherited_colour_without_an_nclx_or_repeated_ops() {
    for kind in [Av02, Au02] {
        let wire = ops_movie(kind, FULL_709, &[&IVF[300..530], &IVF[532..551]]);
        let [declared] = remux::extents(&wire).try_into().unwrap();
        let entry = mp4_adapter::mux::Av2RemuxEntry::decode_exact(declared.clone(), 1).unwrap();
        let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
        let config = std::iter::from_fn(|| reader.next_frame().unwrap())
            .find(|frame| matches!(frame, MediaFrame::VideoConfig { .. }))
            .unwrap();
        let mut target = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut target);
        mux.write_av2_remux_config(&entry, &config).unwrap();
        for (i, (_, payload)) in extract_top_level_boxes(&wire)
            .into_iter()
            .filter(|(tag, _)| *tag == FourCC::MDAT)
            .enumerate()
        {
            let sample = RemuxSample {
                sap_groups: None,
                visual_groups: None,
                payload,
                ..raw(&[], i as u64, i == 0)
            };
            mux.write_sample(&config, sample).unwrap();
        }
        assert_eq!(mux.finish().unwrap().video_frames, 3);
        assert_eq!(remux::extents(target.get_ref()), [declared]);
        assert_eq!(
            published_colors(target.get_ref(), 3),
            [Some(Av2Color::try_new(1, 1, 1, true).unwrap())]
        );
    }
}
