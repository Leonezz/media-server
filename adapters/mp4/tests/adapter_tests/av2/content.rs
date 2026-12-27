//! AV2-ISOBMFF §§3.2.3, 3.3.3 and 3.4.1. Keep the original SVT
//! sequence and tile data and add independent §5.15 CI vectors.

use super::*;
use codec_av2::content::{Av2ChromaPosition, Av2MatrixCoefficients};
use mp4_formats::boxes::PixelAspectRatioBox;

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
    assert_eq!(colors[1].matrix, Av2MatrixCoefficients::YCgCoRo);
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
        &[0x04, 0, 0, 0, 1, 0, 0, 0, 30, 0x20], // display timing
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
