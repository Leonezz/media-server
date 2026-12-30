//! AV2-ISOBMFF, 2026-12-21 working draft. Two independent SVT-AV2 IVF
//! records contain three temporal units, including a delayed display.
#[path = "av2/annex_b.rs"]
mod annex_b;
#[path = "av2/clock.rs"]
mod clock;
#[path = "av2/content.rs"]
mod content;
#[path = "av2/embedded_alpha.rs"]
mod embedded_alpha;
#[path = "av2/manifest.rs"]
mod manifest;
#[path = "av2/pair.rs"]
mod pair;
#[path = "av2/parameters.rs"]
mod parameters;
#[path = "av2/remux.rs"]
mod remux;
#[path = "av2/sap.rs"]
mod sap;
#[path = "av2/visual.rs"]
mod visual;

use super::*;
use codec_av2::{
    assembly::{Av2AssemblyError, Av2TemporalAssembler, Av2TemporalUnit},
    errors::Av2CodecError,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType},
    seq::Av2BitDepth,
};
use media_core::sample::{SampleClock, SamplePayload};
use mp4_adapter::{
    errors::Mp4AdapterError,
    mux::RemuxSample,
    track::{
        DecodedTrackConfig, ManifestCodecs, decode_sample_entry, supports_http_fmp4_video_codec,
        supports_video_codec,
    },
};
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2PixelInformationBox,
    Av2SampleEntryKind::{self, Au02, Av02},
    ColourType, OutOfBandAv2CodecConfigurationBox,
};

const IVF: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
const GRAY: &[u8] = include_bytes!("../../../../codec/av2/tests/data/gray.obu");
const STEP: u64 = 40_000_000;

fn av2_frames() -> Vec<MediaFrame> {
    let mut assembler = Av2TemporalAssembler::default();
    let mut frames = Vec::new();
    for (start, end, dts, pts) in [(44, 286, 0, 0), (298, 530, 1, 2), (530, 551, 2, 1)] {
        let mut offset = start;
        for obu in Av2ObuStream::decode_exact(&IVF[start..end]).unwrap().obus {
            let len = obu.encoded_len();
            assert!(assembler.push(offset, obu).unwrap().is_none());
            offset += len;
        }
        let unit = assembler.finish().unwrap().unwrap();
        if frames.is_empty() {
            frames.push(configuration(&unit));
        }
        frames.push(video(unit, dts * STEP, pts * STEP));
    }
    frames
}

fn configuration(unit: &Av2TemporalUnit) -> MediaFrame {
    MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
        layer_id: None,
    }
}

fn video(unit: Av2TemporalUnit, dts: u64, pts: u64) -> MediaFrame {
    let kind = if unit.is_closed_random_access() {
        FrameType::KeyFrame
    } else {
        FrameType::CodedFrames
    };
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AV2,
            kind,
            MediaFrameTimestamp::new(pts, dts),
        ),
        payload: VideoFrameUnit::Av2 {
            unit: Box::new(unit),
        },
    }
}

fn gray() -> Av2TemporalUnit {
    parse_gray(GRAY)
}

fn parse_gray(bytes: &[u8]) -> Av2TemporalUnit {
    let VideoFrameUnit::Av2 { unit } =
        codec_common::video::reader::parse_to_nal_units(bytes, VideoCodecCommon::AV2, None)
            .unwrap()
    else {
        panic!()
    };
    *unit
}

fn encoded(kind: Av2SampleEntryKind, fragmented: bool, frames: &[MediaFrame]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let stats = if fragmented {
        let mut mux = Fmp4Muxer::new_with_av2_entry(
            &mut out,
            Fmp4MuxConfig {
                max_fragment_duration_ns: STEP,
                ..Default::default()
            },
            kind,
        );
        for frame in frames {
            mux.write_frame(frame).unwrap();
        }
        mux.finish().unwrap()
    } else {
        let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, kind);
        for frame in frames {
            mux.write_frame(frame).unwrap();
        }
        mux.finish().unwrap()
    };
    assert_eq!(stats.bytes_written, out.get_ref().len() as u64);
    assert_eq!(
        stats.video_frames as usize,
        frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count()
    );
    out.into_inner()
}

fn init(bytes: &[u8]) -> (FileTypeBox, MovieBox) {
    let boxes = extract_top_level_boxes(bytes);
    let payload = |fourcc| {
        boxes
            .iter()
            .find(|(kind, _)| *kind == fourcc)
            .unwrap()
            .1
            .clone()
    };
    (
        FileTypeBox::decode_exact(payload(FourCC::FTYP)).unwrap(),
        MovieBox::decode_exact(payload(FourCC::MOOV)).unwrap(),
    )
}

fn verify_physical_samples(bytes: &[u8], kind: Av2SampleEntryKind, fragmented: bool) {
    let (ftyp, movie) = init(bytes);
    assert!(ftyp.has_compatible_brand(FourCC::AV02));
    assert!(!ftyp.has_compatible_brand(FourCC::AU02));
    assert!(!ftyp.has_compatible_brand(FourCC::CMFC));
    let stbl = &movie.tracks[0].mdia.minf.stbl;
    assert_eq!(stbl.stsd.entries.len(), 1);
    let entry = &stbl.stsd.entries[0];
    assert_eq!(entry.format(), kind.fourcc());
    assert!(matches!(
        decode_sample_entry(entry),
        Ok(DecodedTrackConfig::Av2 { .. })
    ));
    let SampleEntry::Av2 {
        config,
        pixi: Some(pixi),
        visual,
        visual_ext,
        ..
    } = entry
    else {
        panic!()
    };
    assert_eq!((visual.width, visual.height), (128, 96));
    assert_eq!((pixi.bits_per_channel(), pixi.channels().len()), (8, 3));
    assert!(matches!(
        visual_ext.colr.as_ref().unwrap().colour_type,
        ColourType::Nclx {
            colour_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
            full_range_flag: false
        }
    ));
    if kind == Av02 {
        assert_eq!(config.as_bytes()[..2], [0, 0]);
        assert_eq!(&config.as_bytes()[2..], &IVF[46..68]);
    } else {
        assert_eq!(config.as_bytes().len(), 2);
        assert!(config.obus().is_empty());
    }
    if !fragmented {
        assert_eq!(
            stbl.stss.as_ref().unwrap().sample_numbers,
            [NonZeroU32::MIN]
        );
    }
    let expected = [
        if kind == Av02 {
            &IVF[68..286]
        } else {
            &IVF[46..286]
        },
        &IVF[300..530],
        &IVF[532..551],
    ];
    let actual: Vec<_> = extract_top_level_boxes(bytes)
        .into_iter()
        .filter(|(k, _)| *k == FourCC::MDAT)
        .flat_map(|(_, data)| data)
        .collect();
    assert_eq!(actual, expected.concat());
    let mut file = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
    for pass in 0..2 {
        if pass == 1 {
            file.rewind().unwrap();
        }
        assert_eq!(file.file_info().video_codec, Some(VideoCodecCommon::AV2));
        assert_eq!(
            (file.file_info().width, file.file_info().height),
            (Some(128), Some(96))
        );
        assert!(matches!(
            file.next_frame().unwrap(),
            Some(MediaFrame::Metadata { .. })
        ));
        let activation = file.next_frame_with_source().unwrap().unwrap();
        let source = activation.source.unwrap();
        assert_eq!(source.generation, 1);
        let MediaFrame::VideoConfig { config, .. } = activation.frame else {
            panic!()
        };
        let VideoConfig::Av2(active) = *config else {
            panic!()
        };
        assert_eq!(active.sequence_is_external(), kind == Av02);
        assert_eq!(&bytes[active.sequence_offset()..][..22], &IVF[46..68]);
        match (kind, source.payload) {
            (Av02, SamplePayload::Description(span)) => {
                let position = file.boxes()[activation.init_box].start + span.offset;
                assert_eq!(span.size, 24);
                assert_eq!(active.sequence_offset(), position as usize + 2);
            }
            (Au02, SamplePayload::InBand) => {}
            other => panic!("{other:?}"),
        }
        for (i, sample) in expected.into_iter().enumerate() {
            let delivered = file.next_frame_with_source().unwrap().unwrap();
            let source = delivered.source.unwrap();
            assert_eq!((source.generation, source.description_index), (1, 1));
            let SamplePayload::Data { span, clock } = source.payload else {
                panic!()
            };
            let offset = (file.boxes()[delivered.media_box.unwrap()].start + span.offset) as usize;
            assert_eq!(&bytes[offset..][..span.size as usize], sample);
            assert_eq!(clock.composition_offset, [0, 3600, -3600][i]);
            let MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Av2 { unit },
            } = delivered.frame
            else {
                panic!()
            };
            assert_eq!(frame_info.timestamp.dts(), i as u64 * STEP);
            assert_eq!(frame_info.timestamp.pts(), [0, 2, 1][i] * STEP);
            assert_eq!(frame_info.frame_type == FrameType::KeyFrame, i == 0);
            assert_eq!(unit.obus()[0].offset, offset);
            assert!(!unit.has_explicit_delimiter());
            assert_eq!(unit.display_size(), Some((128, 96)));
            assert_eq!(
                unit.config().unwrap().sequence_offset(),
                active.sequence_offset()
            );
            assert_eq!(unit.encoded_len(), sample.len());
        }
        assert!(file.next_frame().unwrap().is_none());
    }
    if fragmented {
        let mut stream =
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(bytes)), Default::default()).unwrap();
        let frames: Vec<_> = std::iter::from_fn(|| stream.next_frame().unwrap()).collect();
        assert_eq!(frames.len(), 5);
        assert!(matches!(frames[1], MediaFrame::VideoConfig { .. }));
        assert_eq!(stream.file_info().total_video_samples, 3);
    }
}

#[test]
fn svt_three_units_roundtrip_with_selected_configuration_and_original_clocks() {
    let frames = av2_frames();
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let bytes = encoded(kind, fragmented, &frames);
            verify_physical_samples(&bytes, kind, fragmented);
            // A demuxed av02 sample has no copy of the sequence. Converting
            // it to au02 must insert the sequence in the first sample.
            let mut reader = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
            let extracted: Vec<_> = std::iter::from_fn(|| reader.next_frame().unwrap()).collect();
            let other = if kind == Av02 { Au02 } else { Av02 };
            let remuxed = encoded(other, !fragmented, &extracted);
            verify_physical_samples(&remuxed, other, !fragmented);
        }
    }
}

#[test]
fn external_multi_frame_header_stays_in_the_sample_and_supplies_display_size() {
    // Independent §5.18.2 prefixes. Sequence 0 allows 128×96, but MFH 1
    // fixes the display size at 64×48. The closed key selects MFH 1.
    let seq = Av2Obu::decode_exact(&IVF[46..68]).unwrap();
    let mfh = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::MultiFrameHeader),
        Bytes::from_static(&[0xee, 0xe7, 0xe5, 0xe2]),
    )
    .unwrap();
    let key = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::ClosedLoopKey),
        Bytes::from_static(&[0xa3, 0x04, 0x1f, 0, 0, 0, 0xb0]),
    )
    .unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    assembler
        .install_external_parameters(46, &[seq, mfh.clone()])
        .unwrap();
    let source = assembler
        .assemble_external_unit(100, vec![key.clone()])
        .unwrap();
    assert_eq!(source.display_size(), Some((64, 48)));
    assert!(source.config().unwrap().multi_frame_is_external());
    let frames = [configuration(&source), video(source, 0, 0)];
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let bytes = encoded(kind, fragmented, &frames);
            let (_, movie) = init(&bytes);
            let entry = &movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
            let SampleEntry::Av2 { config, visual, .. } = entry else {
                panic!()
            };
            assert_eq!((visual.width, visual.height), (64, 48));
            assert!(config.obus().iter().all(|o| o.sequence_header().is_some()));
            let mut reader = Mp4Demuxer::open(Cursor::new(&bytes), Default::default()).unwrap();
            reader.next_frame().unwrap().unwrap();
            let activated = reader.next_frame_with_source().unwrap().unwrap();
            assert!(matches!(
                activated.source.unwrap().payload,
                SamplePayload::InBand
            ));
            let MediaFrame::VideoConfig { config, .. } = activated.frame else {
                panic!()
            };
            let VideoConfig::Av2(config) = *config else {
                panic!()
            };
            assert_eq!(config.sequence_is_external(), kind == Av02);
            assert!(!config.multi_frame_is_external());
            let offset = config.multi_frame_offset().unwrap();
            assert_eq!(
                &bytes[offset..][..mfh.encoded_len()],
                mfh.encode_to_vec().unwrap()
            );
            let Some(MediaFrame::Video {
                payload: VideoFrameUnit::Av2 { unit },
                ..
            }) = reader.next_frame().unwrap()
            else {
                panic!()
            };
            assert!(unit.is_closed_random_access());
            assert_eq!(unit.display_size(), Some((64, 48)));
            assert_eq!(unit.obus().len(), if kind == Av02 { 2 } else { 3 });
            assert_eq!(unit.obus().last().unwrap().obu, key);
            let reconstructed = annex_b::extract(&bytes);
            let records = Av2ObuStream::decode_exact(reconstructed[0].clone()).unwrap();
            let [td, sh, inline, picture] = records.obus.as_slice() else {
                panic!()
            };
            assert_eq!(td.header().obu_type, Av2ObuType::TemporalDelimiter);
            assert_eq!(sh.encode_to_vec().unwrap(), &IVF[46..68]);
            assert_eq!(inline, &mfh);
            assert_eq!(picture, &key);
        }
    }
}

fn sample_clock(index: u64) -> SampleClock {
    SampleClock {
        timescale: NonZeroU32::new(1_000).unwrap(),
        dts: index * 40,
        composition_offset: 0,
        duration: 40,
    }
}

fn raw(payload: &'static [u8], index: u64, is_sync: bool) -> RemuxSample {
    let pts = [0, 2, 1][index as usize];
    RemuxSample {
        sap_groups: None,
        visual_groups: None,
        payload: Bytes::from_static(payload),
        clock: SampleClock {
            composition_offset: (pts as i64 - index as i64) * 40,
            ..sample_clock(index)
        },
        dts_ns: index * STEP,
        pts_ns: pts * STEP,
        is_sync,
        presentation: None,
    }
}

#[test]
fn raw_copy_validates_the_selected_plan_and_rolls_back_bad_candidates() {
    let frames = av2_frames();
    for kind in [Av02, Au02] {
        let mut file = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new_with_av2_entry(&mut file, kind);
        let config = &frames[0];
        mux.write_frame(config).unwrap();
        let key = if kind == Av02 {
            &IVF[68..286]
        } else {
            &IVF[46..286]
        };
        for bad in [&IVF[44..286], &IVF[46..68], &IVF[68..285], &GRAY[2..]] {
            assert!(mux.write_sample(config, raw(bad, 0, true)).is_err());
        }
        assert!(matches!(
            mux.write_sample(config, raw(key, 0, false)),
            Err(Mp4AdapterError::Av2SyncMismatch)
        ));
        assert!(matches!(
            mux.write_sample(&configuration(&gray()), raw(key, 0, true)),
            Err(Mp4AdapterError::Av2ConfigurationMismatch)
        ));
        mux.write_sample(config, raw(key, 0, true)).unwrap();
        // Tentative descriptions must not discard the raw sample's
        // committed parameter bank, even with no typed assembly position.
        mux.write_frame(&configuration(&gray())).unwrap();
        mux.write_frame(config).unwrap();
        assert!(
            mux.write_sample(config, raw(&IVF[300..530], 1, true))
                .is_err()
        );
        assert!(mux.write_sample(config, raw(&GRAY[2..], 1, true)).is_err());
        mux.write_sample(config, raw(&IVF[300..530], 1, false))
            .unwrap();
        mux.write_sample(config, raw(&IVF[532..551], 2, false))
            .unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 3);
        verify_physical_samples(file.get_ref(), kind, false);
    }
}

#[test]
fn an_unactivated_av2_track_cannot_silently_produce_an_audio_only_file() {
    let frames = av2_frames();
    let mut flat = Mp4Muxer::new(Cursor::new(Vec::new()));
    let mut file = Fmp4Muxer::new(Vec::new(), Default::default());
    let mut live = Fmp4StreamMuxEngine::new_cmaf(Default::default()).unwrap();
    for frame in [
        &frames[0],
        &aac_config(),
        &aac_frame(0, ChannelLayout::Stereo),
    ] {
        flat.write_frame(frame).unwrap();
        file.write_frame(frame).unwrap();
        assert!(live.push_frame(frame).unwrap().is_none());
    }
    assert!(flat.finish().is_err());
    assert!(file.finish().is_err());
    assert!(live.finish_eof().is_err());
    assert!(!live.init_emitted());
    assert_eq!(live.pending_samples(), 1);
    // A rejected flush has not committed an audio-only track plan.
    live.push_frame(&frames[1]).unwrap();
    live.finish_eof().unwrap();
    assert_eq!(
        (live.stats().audio_frames, live.stats().video_frames),
        (1, 1)
    );
}

#[test]
fn a_restricted_fragment_cannot_drop_or_substitute_a_negotiated_av2_track() {
    let frames = av2_frames();
    let wire = encoded(
        Av02,
        true,
        &[
            frames[0].clone(),
            aac_config(),
            frames[1].clone(),
            aac_frame(0, ChannelLayout::Stereo),
        ],
    );
    let (mut ftyp, original) = init(&wire);
    ftyp.compatible_brands.push(FourCC::CMFC);
    let (_, raw) = extract_top_level_boxes(&wire)
        .into_iter()
        .find(|(kind, _)| *kind == FourCC::MOOF)
        .unwrap();
    let mut moof = MovieFragmentBox::decode_exact(raw).unwrap();
    let unrestricted = encode_box(FourCC::MOOF, &moof).unwrap();
    let video = original.tracks[0].tkhd.track_id;
    moof.trafs
        .iter_mut()
        .find(|traf| traf.tfhd.track_id == video)
        .unwrap()
        .sgpd = super::descriptions::essential_groups(0x10001);
    let restricted = encode_box(FourCC::MOOF, &moof).unwrap();
    for alternate in [false, true] {
        let mut movie = original.clone();
        if alternate {
            // The explicitly checked track is AVC. AV2 is only an alternate
            // and has never been matched against the advertised profile.
            let (_, avc) = init(&encoded(Av02, true, &build_h264_and_opus_test_frames()));
            let mut extra = movie.tracks[0].clone();
            extra.tkhd.track_id = movie.mvhd.next_track_id;
            movie.mvhd.next_track_id += 1;
            let trexs = &mut movie.mvex.as_mut().unwrap().trexs;
            let mut trex = trexs[0];
            trex.track_id = extra.tkhd.track_id;
            trexs.push(trex);
            movie.tracks.push(extra);
            movie.tracks[0].mdia.minf.stbl.stsd = avc.tracks[0].mdia.minf.stbl.stsd.clone();
        }
        let init_bytes = [
            encode_box(FourCC::FTYP, &ftyp).unwrap(),
            encode_box(FourCC::MOOV, &movie).unwrap(),
        ]
        .concat();
        for mut reader in [
            Fmp4StreamDemuxEngine::new_http(Default::default()),
            Fmp4StreamDemuxEngine::new_cmaf(Default::default()),
        ] {
            let mut out = Vec::new();
            reader.push_bytes(&init_bytes, &mut out).unwrap();
            let startup = out.len();
            for fragment in [&restricted, &unrestricted] {
                assert!(matches!(reader.push_bytes(fragment, &mut out),
                    Err(Mp4AdapterError::UnsupportedEssentialGroup { track_id, .. }) if track_id == video));
                assert_eq!(out.len(), startup);
                assert_eq!(reader.file_info().unwrap().video_track_id, Some(video));
            }
        }
    }
}

#[test]
fn typed_mux_rejects_missing_and_unrelated_units_without_advancing_the_source() {
    let frames = av2_frames();
    let branch = av2_frames();
    for kind in [Av02, Au02] {
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new_with_av2_entry(&mut out, kind);
        for frame in &frames[..2] {
            mux.write_frame(frame).unwrap();
        }
        for invalid in [&frames[3], &branch[2]] {
            assert!(matches!(
                mux.write_frame(invalid),
                Err(Mp4AdapterError::Av2Discontinuity)
            ));
        }
        mux.write_frame(&frames[2]).unwrap();
        assert!(matches!(
            mux.write_frame(&frames[2]),
            Err(Mp4AdapterError::Av2Discontinuity)
        ));
        mux.write_frame(&frames[3]).unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 3);
        verify_physical_samples(out.get_ref(), kind, false);
    }
}

#[test]
fn uncommitted_description_does_not_replace_the_typed_decoder() {
    use mp4_adapter::mux::Av2VideoValidator;

    let frames = av2_frames();
    let branch = av2_frames();
    let alternative = gray();
    let other = configuration(&alternative);
    // Reject the new key after assembly, when its DTS rounds to zero.
    let bad = video(alternative, 1, 1);
    for kind in [Av02, Au02] {
        let mut file = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new_with_av2_entry(&mut file, kind);
        let mut check = Av2VideoValidator::new(kind);
        let mut submit = |frame: &MediaFrame| {
            let written = mux.write_frame(frame);
            let checked = match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let VideoConfig::Av2(config) = config.as_ref() else {
                        panic!()
                    };
                    check.configure(config)
                }
                MediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::Av2 { unit },
                } => check.sample(frame_info, unit),
                _ => panic!(),
            };
            [written, checked]
        };
        for frame in [&frames[0], &frames[1], &other] {
            for result in submit(frame) {
                result.unwrap();
            }
        }
        for result in submit(&frames[2]) {
            assert!(matches!(
                result,
                Err(Mp4AdapterError::Av2ConfigurationMismatch)
            ));
        }
        for result in submit(&bad) {
            assert!(matches!(
                result,
                Err(Mp4AdapterError::InvalidSampleTable(_))
            ));
        }
        for result in submit(&frames[0]) {
            result.unwrap();
        }
        for result in submit(&branch[2]) {
            assert!(matches!(result, Err(Mp4AdapterError::Av2Discontinuity)));
        }
        // A second announcement with no sample must also be reversible.
        for frame in [&frames[2], &other, &frames[0], &frames[3]] {
            for result in submit(frame) {
                result.unwrap();
            }
        }
        check.finish().unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 3);
        verify_physical_samples(file.get_ref(), kind, false);
    }
}

#[test]
fn flat_description_switches_reuse_slots_and_fragmented_files_freeze_the_init() {
    let frames = av2_frames();
    let gray = gray();
    let alternate = configuration(&gray);
    let mut repeated = frames[1].clone();
    let MediaFrame::Video { frame_info, .. } = &mut repeated else {
        panic!()
    };
    frame_info.timestamp = MediaFrameTimestamp::with_timestamp_nano(2 * STEP);
    for kind in [Av02, Au02] {
        let bytes = encoded(
            kind,
            false,
            &[
                frames[0].clone(),
                frames[1].clone(),
                alternate.clone(),
                video(gray.clone(), STEP, STEP),
                frames[0].clone(),
                repeated.clone(),
            ],
        );
        let (_, moov) = init(&bytes);
        assert_eq!(moov.tracks[0].mdia.minf.stbl.stsd.entries.len(), 2);
        let mut reader = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
        let configs: Vec<_> = std::iter::from_fn(|| reader.next_frame_with_source().unwrap())
            .filter_map(|item| {
                let MediaFrame::VideoConfig { .. } = item.frame else {
                    return None;
                };
                let source = item.source.unwrap();
                Some((source.description_index, source.generation))
            })
            .collect();
        assert_eq!(configs, [(1, 1), (2, 2), (1, 3)]);
    }
    let mut out = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut out, Default::default());
    mux.write_frame(&frames[0]).unwrap();
    assert!(mux.write_frame(&video(gray, 0, 0)).is_err());
    mux.write_frame(&frames[1]).unwrap();
    assert!(matches!(
        mux.write_frame(&alternate),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    for frame in &frames[2..] {
        mux.write_frame(frame).unwrap();
    }
    mux.finish().unwrap();
    verify_physical_samples(&out, Av02, true);
}

fn custom_stream(
    kind: Av2SampleEntryKind,
    change: impl FnOnce(&mut FileTypeBox, &mut MovieBox),
    samples: &[(u32, &[u8])],
) -> Vec<u8> {
    let original = encoded(kind, true, &av2_frames()[..2]);
    let (mut ftyp, mut movie) = init(&original);
    movie.mvex.as_mut().unwrap().trexs[0].default_sample_flags = SampleFlags::keyframe();
    change(&mut ftyp, &mut movie);
    let mut wire = [
        encode_box(FourCC::FTYP, &ftyp).unwrap(),
        encode_box(FourCC::MOOV, &movie).unwrap(),
    ]
    .concat();
    for (i, (slot, bytes)) in samples.iter().enumerate() {
        wire.extend(super::descriptions::fragment_with_payloads(
            i as u32 + 1,
            Some(*slot),
            bytes,
            &[],
            true,
        ));
    }
    wire
}

#[test]
fn lost_or_switched_samples_drop_old_parameter_sets_before_any_further_delivery() {
    for switch in [false, true] {
        let slot = if switch { 2 } else { 1 };
        let wire = custom_stream(
            Au02,
            |_, movie| {
                let table = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries;
                table.push(table[0].clone());
            },
            &[
                (1, &IVF[46..286]),
                (
                    slot,
                    if switch {
                        &IVF[300..530]
                    } else {
                        &IVF[44..286]
                    },
                ),
                (1, &IVF[300..530]),
                (1, &IVF[46..286]),
            ],
        );
        let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
        assert!(matches!(
            file.next_frame().unwrap(),
            Some(MediaFrame::Metadata { .. })
        ));
        assert!(matches!(
            file.next_frame().unwrap(),
            Some(MediaFrame::VideoConfig { .. })
        ));
        assert!(matches!(
            file.next_frame().unwrap(),
            Some(MediaFrame::Video { .. })
        ));
        assert!(file.next_frame().is_err());
        let missing = file.next_frame().unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<Av2CodecError>(&missing),
            Some(Av2CodecError::Assembly {
                problem: Av2AssemblyError::MissingSequence(0),
                ..
            })
        ));
        let activated = file.next_frame_with_source().unwrap().unwrap();
        assert_eq!(activated.source.unwrap().generation, 2);
        assert!(matches!(activated.frame, MediaFrame::VideoConfig { .. }));
        let mut pipe =
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&wire)), Default::default()).unwrap();
        for _ in 0..3 {
            assert!(pipe.next_frame().unwrap().is_some());
        }
        assert!(pipe.next_frame().is_err());
        assert!(pipe.next_frame().is_err());
        assert!(matches!(
            pipe.next_frame().unwrap(),
            Some(MediaFrame::VideoConfig { .. })
        ));
    }
}

#[test]
fn pixel_depth_is_checked_on_activation_and_a_missing_brand_never_passes_file_admission() {
    let samples = [(1, &IVF[46..286])];
    let wire = custom_stream(
        Au02,
        |_, movie| {
            let SampleEntry::Av2 { pixi, .. } = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
            else {
                panic!()
            };
            let channels = pixi.as_ref().unwrap().channels().to_vec();
            *pixi = Some(Av2PixelInformationBox::try_new(Av2BitDepth::Ten, channels).unwrap());
        },
        &samples,
    );
    let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
    assert!(matches!(
        file.next_frame().unwrap(),
        Some(MediaFrame::Metadata { .. })
    ));
    let error = file.next_frame().unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<mp4_formats::errors::Mp4FormatError>(&error),
        Some(mp4_formats::errors::Mp4FormatError::InvalidField {
            box_type: FourCC::PIXI,
            ..
        })
    ));
    let unbranded = custom_stream(
        Au02,
        |brand, _| {
            brand.compatible_brands.retain(|&cc| cc != FourCC::AV02);
        },
        &samples,
    );
    let error = Mp4Demuxer::open(Cursor::new(&unbranded), Default::default())
        .err()
        .unwrap();
    assert!(
        yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
            .any(|cause| matches!(cause, Mp4AdapterError::MissingAv2Brand))
    );
    assert!(Fmp4StreamDemuxer::open(Cursor::new(&unbranded), Default::default()).is_err());
}

#[test]
fn continuous_and_manifest_delivery_bind_audio_before_av2_without_dropping_video() {
    assert!(!supports_video_codec(VideoCodecCommon::AV2));
    assert!(supports_http_fmp4_video_codec(VideoCodecCommon::AV2));
    assert!(!supports_http_fmp4_video_codec(VideoCodecCommon::VVC));
    let mut frames = vec![aac_config(), aac_frame(0, ChannelLayout::Stereo)];
    frames.extend(av2_frames());
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let bytes = encoded(kind, fragmented, &frames);
            let file = Mp4Demuxer::open(Cursor::new(&bytes), Default::default()).unwrap();
            assert_eq!(file.file_info().audio_codec, Some(AudioCodecCommon::AAC));
            assert_eq!(file.file_info().video_codec, Some(VideoCodecCommon::AV2));
            if fragmented {
                let mut strict = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
                assert!(matches!(
                    strict.push_bytes(&bytes, &mut Vec::new()),
                    Err(Mp4AdapterError::UnsupportedCodec(_))
                ));
                let mut live = Fmp4StreamDemuxEngine::new(Default::default());
                live.push_bytes(&bytes, &mut Vec::new()).unwrap();
                assert_eq!(
                    live.file_info().unwrap().video_codec,
                    Some(VideoCodecCommon::AV2)
                );
                assert_eq!(live.file_info().unwrap().total_video_samples, 3);
                assert_eq!(
                    live.file_info().unwrap().audio_codec,
                    Some(AudioCodecCommon::AAC)
                );
            }
        }
        verify_av2_manifest_with_audio(&frames, kind);
    }
}

fn verify_av2_manifest_with_audio(frames: &[MediaFrame], kind: Av2SampleEntryKind) {
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        av2_entry: kind,
        ..Default::default()
    })
    .unwrap();
    let mut manifest = Fmp4StreamDemuxEngine::new_manifest(Default::default());
    let mut events = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        events.extend(cmaf.push_frame(frame).unwrap());
        if index < 3 {
            assert!(events.is_empty() && !cmaf.init_emitted());
        }
    }
    events.extend(cmaf.finish().unwrap());
    let mut out = Vec::new();
    let mut inits = 0;
    for event in events {
        match event {
            CmafEvent::Init(segment) => {
                inits += 1;
                assert_eq!(segment.video_dimensions, Some((128, 96)));
                let declared = segment.codecs_attr().unwrap();
                assert_eq!(
                    declared,
                    match kind {
                        Av02 => "av02.0000M,mp4a.40.2",
                        Au02 => "au02.0000M,mp4a.40.2",
                    }
                );
                let (ftyp, movie) = init(&segment.bytes);
                assert!(ftyp.has_compatible_brand(FourCC::CMFC));
                assert!(ftyp.has_compatible_brand(FourCC::AV02));
                assert!(!ftyp.has_compatible_brand(FourCC::AU02));
                let entry = movie
                    .tracks
                    .iter()
                    .flat_map(|t| &t.mdia.minf.stbl.stsd.entries)
                    .find(|entry| entry.format() == kind.fourcc())
                    .unwrap();
                let SampleEntry::Av2 { config, .. } = entry else {
                    panic!()
                };
                assert_eq!(config.kind(), kind);
                assert_eq!(config.obus().is_empty(), kind == Au02);
                assert_eq!(rfc6381_codec_string(entry), segment.video_codec_rfc6381);
                manifest.set_manifest_codecs(ManifestCodecs::parse(Some(&declared)).unwrap());
                manifest.push_bytes(&segment.bytes, &mut out).unwrap();
                assert!(!out.iter().any(MediaFrame::is_video));
            }
            CmafEvent::Segment(segment) => {
                manifest.push_bytes(&segment.bytes, &mut out).unwrap();
            }
            CmafEvent::Part(_) => {}
        }
    }
    manifest.finish_eof().unwrap();
    assert_eq!(inits, 1);
    assert_eq!(manifest.file_info().unwrap().total_audio_samples, 1);
    let clocks: Vec<_> = out
        .iter()
        .filter_map(|frame| match frame {
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Av2 { unit },
            } => {
                assert_eq!(unit.display_size(), Some((128, 96)));
                assert_eq!(unit.config().unwrap().sequence_is_external(), kind == Av02);
                assert_eq!(
                    unit.obus()
                        .iter()
                        .any(|r| r.obu.sequence_header().is_some()),
                    kind == Au02 && frame_info.timestamp.dts() == 0
                );
                Some((frame_info.timestamp.dts(), frame_info.timestamp.pts()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(clocks, [(0, 0), (STEP, 2 * STEP), (2 * STEP, STEP)]);
}

#[test]
fn av2_manifest_rejects_cenc_in_either_configuration_order_before_any_sample() {
    use mp4_adapter::cenc::{CencKey, CencProtectionConfig};

    let protection = CencProtectionConfig::cenc(CencKey::new([0x55; 16], [0x66; 16]));
    let config = configuration(&gray());
    for av2_entry in [Av02, Au02] {
        let segmenter = || {
            CmafSegmenter::new(CmafSegmenterConfig {
                av2_entry,
                expect_audio: false,
                ..Default::default()
            })
            .unwrap()
        };
        let mut protected = segmenter().with_cenc(protection.clone()).unwrap();
        assert!(matches!(
            protected.push_frame(&config),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        assert!(!protected.init_emitted());

        let mut pending = segmenter();
        assert!(pending.push_frame(&config).unwrap().is_empty());
        assert!(matches!(
            pending.with_cenc(protection.clone()),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
    }
}

#[test]
fn cmaf_au02_freezes_sequence_properties_only_on_the_first_accepted_sample() {
    let mut delayed = GRAY.to_vec();
    // seq_initial_display_delay_minus_1 is not stored in au2C or pixi.
    delayed[10] ^= 0x10;
    let other = parse_gray(&delayed);
    let first = gray();
    let delay = |unit: &Av2TemporalUnit| {
        unit.config()
            .unwrap()
            .syntax()
            .prefix
            .seq_initial_display_delay_minus_1
    };
    assert_eq!((delay(&first), delay(&other)), (Some(5), Some(4)));
    let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
        av2_entry: Au02,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();

    let incompatible = configuration(&other);
    mux.push_frame(&incompatible).unwrap();
    let mut rejected = video(other.clone(), 0, 0);
    let MediaFrame::Video { frame_info, .. } = &mut rejected else {
        panic!()
    };
    frame_info.frame_type = FrameType::CodedFrames;
    assert!(matches!(
        mux.push_frame(&rejected),
        Err(Mp4AdapterError::Av2SyncMismatch)
    ));
    assert!(!mux.init_emitted() && mux.pending_samples() == 0);
    mux.push_frame(&configuration(&first)).unwrap();
    assert!(
        mux.push_frame(&video(first.clone(), 0, 0))
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        mux.push_frame(&incompatible),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    let init_and_sample = mux.flush().unwrap().unwrap();
    let mut reader = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    let mut out = Vec::new();
    reader.push_bytes(&init_and_sample, &mut out).unwrap();
    assert!(matches!(
        mux.push_frame(&video(other, STEP, STEP)),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    assert!(matches!(
        mux.push_frame(&incompatible),
        Err(Mp4AdapterError::VideoConfigurationChanged)
    ));
    assert_eq!(mux.pending_samples(), 0);
    assert!(mux.push_frame(&video(first, STEP, STEP)).unwrap().is_none());
    let tail = mux.finish_eof().unwrap().unwrap();
    reader.push_bytes(&tail, &mut out).unwrap();
    reader.finish_eof().unwrap();
    assert_eq!(reader.file_info().unwrap().total_video_samples, 2);
    assert_eq!(mux.stats().video_frames, 2);
}

#[test]
fn av2_manifest_does_not_commit_a_candidate_without_an_accepted_sample() {
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let frames = av2_frames();
    assert!(cmaf.push_frame(&configuration(&gray())).unwrap().is_empty());
    assert!(matches!(
        cmaf.push_frame(&frames[1]),
        Err(Mp4AdapterError::Av2ConfigurationMismatch)
    ));
    assert!(matches!(
        cmaf.finish(),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(!cmaf.init_emitted());
    assert!(cmaf.push_frame(&frames[0]).unwrap().is_empty());
    let events = cmaf.push_frame(&frames[1]).unwrap();
    assert!(matches!(events.as_slice(), [CmafEvent::Init(segment)]
        if segment.video_dimensions == Some((128, 96))
            && segment.codecs_attr().as_deref() == Some("av02.0000M")));
}

#[test]
fn av2_manifest_matches_au2c_bounds_but_delivers_only_the_actual_sequence() {
    use codec_av2::seq::{Av2Level, Av2Profile};
    use mp4_formats::boxes::InBandAv2CodecConfigurationBox;

    let wire = custom_stream(
        Au02,
        |brand, movie| {
            brand.compatible_brands.push(FourCC::CMFC);
            let entry = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0];
            let SampleEntry::Av2 { config, .. } = entry else {
                panic!()
            };
            *config = InBandAv2CodecConfigurationBox {
                max_profile_idc: Av2Profile::Main444Ip1,
                max_level_idx: Av2Level::Level60,
                max_tier: true,
            }
            .into();
            assert_eq!(rfc6381_codec_string(entry).as_deref(), Some("au02.004AH"));
        },
        &[(1, &IVF[46..286])],
    );
    let mut demux = Fmp4StreamDemuxEngine::new_manifest(Default::default());
    demux.set_manifest_codecs(ManifestCodecs::parse(Some("au02.004AH")).unwrap());
    let mut out = Vec::new();
    demux.push_bytes(&wire, &mut out).unwrap();
    demux.finish_eof().unwrap();
    let [_, MediaFrame::VideoConfig { config, .. }, key] = out.as_slice() else {
        panic!()
    };
    let VideoConfig::Av2(actual) = config.as_ref() else {
        panic!()
    };
    assert!(!actual.sequence_is_external() && key.is_video_key_frame());
    let seq = &actual.syntax().prefix;
    assert_eq!(seq.seq_profile_idc, Av2Profile::Main420Ip0);
    assert_eq!(seq.seq_level_idx, Av2Level::Level20);
    assert!(!seq.seq_tier);
}

#[test]
fn av2_manifest_rejects_unassigned_in_band_profile_before_committing_the_fragment() {
    let mut sample = IVF[46..286].to_vec();
    assert_eq!(sample[2], 0x80);
    sample[2] = 0x94; // seq_header_id = 0, seq_profile_idc = 5 (reserved).
    let wire = custom_stream(
        Au02,
        |brand, _| brand.compatible_brands.push(FourCC::CMFC),
        &[(1, &sample)],
    );
    let mut reader = Fmp4StreamDemuxEngine::new_manifest(Default::default());
    reader.set_manifest_codecs(ManifestCodecs::parse(Some("au02.0000M")).unwrap());
    let mut out = Vec::new();
    let error = reader.push_bytes(&wire, &mut out).unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
            .any(|cause| matches!(cause, Mp4AdapterError::UnsupportedCodec(_))),
        "{error}"
    );
    assert_eq!(reader.file_info().unwrap().total_video_samples, 0);
    assert!(!out.iter().any(MediaFrame::is_video));
}

#[test]
fn av2_manifest_cannot_borrow_a_matching_description_from_an_unselected_track() {
    let (_, avc) = init(&encoded(Av02, true, &build_h264_and_opus_test_frames()));
    let wire = custom_stream(
        Av02,
        |brand, movie| {
            brand.compatible_brands.push(FourCC::CMFC);
            let mut extra = movie.tracks[0].clone();
            extra.tkhd.track_id = movie.mvhd.next_track_id;
            movie.mvhd.next_track_id += 1;
            let trexs = &mut movie.mvex.as_mut().unwrap().trexs;
            let mut trex = trexs[0];
            trex.track_id = extra.tkhd.track_id;
            trexs.push(trex);
            movie.tracks.push(extra);
            movie.tracks[0].mdia.minf.stbl.stsd = avc.tracks[0].mdia.minf.stbl.stsd.clone();
        },
        &[],
    );
    let (_, movie) = init(&wire);
    let selected_id = movie.tracks[0].tkhd.track_id;
    let cfg = Fmp4StreamDemuxConfig {
        demux: Mp4DemuxConfig {
            video_track_id: Some(selected_id),
            ..Default::default()
        },
        ..Default::default()
    };
    for legacy in [None, Some("avc1.42c01e,mp4a.40.2")] {
        let mut demux = Fmp4StreamDemuxEngine::new_manifest(cfg.clone());
        demux.set_manifest_codecs(ManifestCodecs::parse(legacy).unwrap());
        demux.push_bytes(&wire, &mut Vec::new()).unwrap();
        assert_eq!(
            demux.file_info().unwrap().video_codec,
            Some(VideoCodecCommon::AVC)
        );
    }
    let mut demux = Fmp4StreamDemuxEngine::new_manifest(cfg);
    demux.set_manifest_codecs(ManifestCodecs::parse(Some("av02.0000M")).unwrap());
    assert!(matches!(demux.push_bytes(&wire, &mut Vec::new()),
        Err(Mp4AdapterError::Av2ManifestMismatch { track_id: Some(id) }) if id == selected_id));
    assert!(demux.file_info().is_none());
}

#[test]
fn av2_manifest_requires_unambiguous_non_reserved_limits_and_reinitializes_on_change() {
    for invalid in [
        "av02",
        "av02.0050M",
        "au02.000MM",
        "AV02.0000M",
        "av02.0000M,",
        "av02/0000M",
        "desc.codec=av02.0000M+colr=1.13.1+usecase=valpha",
        "av02.0000M,au02.0000M",
        "av02.0000M,av02.0000M",
    ] {
        assert!(ManifestCodecs::parse(Some(invalid)).is_err(), "{invalid}");
    }
    for legacy in [None, Some("av01.0.01M.08,mp4a.40.2"), Some("avc1.640020")] {
        assert_eq!(
            ManifestCodecs::parse(legacy).unwrap(),
            ManifestCodecs::default()
        );
    }
    let declared = ManifestCodecs::parse(Some("mp4a.40.2, au02.0F00M")).unwrap();
    let wire = custom_stream(
        Au02,
        |ftyp, _| ftyp.compatible_brands.push(FourCC::CMFC),
        &[(1, &IVF[46..286])],
    );
    let mut demux = Fmp4StreamDemuxEngine::new_manifest(Default::default());
    demux.set_manifest_codecs(declared);
    let mut out = Vec::new();
    demux.push_bytes(&wire, &mut out).unwrap();
    demux.finish_eof().unwrap();
    assert!(
        matches!(out.as_slice(), [_, MediaFrame::VideoConfig { .. }, key] if key.is_video_key_frame())
    );
    demux.set_manifest_codecs(ManifestCodecs::parse(Some("au02.0000M")).unwrap());
    demux.finish_eof().unwrap();
    demux.set_manifest_codecs(ManifestCodecs::parse(Some("av02.0000M")).unwrap());
    assert!(matches!(
        demux.finish_eof(),
        Err(Mp4AdapterError::MissingMoov)
    ));
    let fragment =
        super::descriptions::fragment_with_payloads(2, Some(1), &IVF[46..286], &[], true);
    out.clear();
    assert!(matches!(
        demux.push_bytes(&fragment, &mut out),
        Err(Mp4AdapterError::MissingMoov)
    ));
    assert!(out.is_empty());
}

#[test]
fn repeated_av2c_copy_preserves_actual_sample_origin_and_sync_cannot_promote_inter_frames() {
    let wire = custom_stream(
        Av02,
        |_, _| {},
        &[(1, &IVF[46..286]), (1, &IVF[300..530]), (1, &IVF[68..286])],
    );
    let mut live = Fmp4StreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    let mut sources = Vec::new();
    for bytes in wire.chunks(17) {
        live.push_bytes_with_sources(bytes, &mut out, Some(&mut sources), |_, _, _| {})
            .unwrap();
    }
    live.finish_eof().unwrap();
    assert_eq!(out.len(), 5);
    assert_eq!(sources.len(), out.len());
    assert!(matches!(
        sources[1].as_ref().unwrap().payload,
        SamplePayload::InBand
    ));
    for (i, frame) in out[2..].iter().enumerate() {
        let MediaFrame::Video {
            payload: VideoFrameUnit::Av2 { unit },
            ..
        } = frame
        else {
            panic!()
        };
        assert_eq!(unit.config().unwrap().sequence_is_external(), i == 2);
        assert_eq!(frame.is_video_key_frame(), i != 1);
        assert_eq!(sources[i + 2].as_ref().unwrap().generation, 1);
    }
}

#[test]
fn continuous_and_cmaf_muxers_commit_only_accepted_video_and_require_a_manifest_binding() {
    let frames = av2_frames();
    for cmaf in [false, true] {
        let cfg = Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        };
        let mut mux = if cmaf {
            Fmp4StreamMuxEngine::new_cmaf(cfg)
        } else {
            Fmp4StreamMuxEngine::new(cfg)
        }
        .unwrap();
        let mut bytes = Vec::new();
        assert!(mux.push_frame_traced(&frames[0]).unwrap().accepted);
        assert!(!mux.push_frame_traced(&frames[0]).unwrap().accepted);
        assert!(mux.push_frame(&frames[2]).is_err());
        assert_eq!(mux.pending_samples(), 0);
        for (i, frame) in frames[1..].iter().enumerate() {
            if let Some(chunk) = mux.push_frame(frame).unwrap() {
                bytes.extend(chunk);
            }
            if i == 0 {
                assert!(matches!(
                    mux.push_frame(&frames[3]),
                    Err(Mp4AdapterError::Av2Discontinuity)
                ));
                assert!(matches!(
                    mux.push_frame(&configuration(&gray())),
                    Err(Mp4AdapterError::VideoConfigurationChanged)
                ));
            }
        }
        bytes.extend(mux.finish_eof().unwrap().unwrap());
        assert_eq!(mux.stats().video_frames, 3);
        let (ftyp, _) = init(&bytes);
        assert_eq!(ftyp.has_compatible_brand(FourCC::CMFC), cmaf);
        assert!(ftyp.has_compatible_brand(FourCC::AV02));
        let mut demux = if cmaf {
            Fmp4StreamDemuxEngine::new_cmaf(Default::default())
        } else {
            Fmp4StreamDemuxEngine::new(Default::default())
        };
        let mut out = Vec::new();
        for chunk in bytes.chunks(13) {
            demux.push_bytes(chunk, &mut out).unwrap();
        }
        demux.finish_eof().unwrap();
        assert_eq!(out.len(), 5);
        let MediaFrame::VideoConfig { config, .. } = &out[1] else {
            panic!()
        };
        let VideoConfig::Av2(active) = config.as_ref() else {
            panic!()
        };
        assert_eq!(&bytes[active.sequence_offset()..][..22], &IVF[46..68]);
        let mut manifest = Fmp4StreamDemuxEngine::new_manifest(Default::default());
        assert!(matches!(
            manifest.push_bytes(&bytes, &mut Vec::new()),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        assert!(manifest.file_info().is_none());
        let mut selected = Fmp4StreamDemuxEngine::new_manifest(Default::default());
        selected.set_manifest_codecs(ManifestCodecs::parse(Some("av02.0000M")).unwrap());
        let result = selected.push_bytes(&bytes, &mut Vec::new());
        if cmaf {
            result.unwrap();
            selected.finish_eof().unwrap();
        } else {
            assert!(matches!(result, Err(Mp4AdapterError::UnsupportedCodec(_))));
        }
    }
}

#[test]
fn each_reinitialization_binds_its_own_description_and_resets_adjacency() {
    let frames = av2_frames();
    let wire = [encoded(Av02, true, &frames), encoded(Au02, true, &frames)].concat();
    let check = |out: Vec<MediaFrame>| {
        let units: Vec<_> = out
            .iter()
            .filter_map(|frame| match frame {
                MediaFrame::Video {
                    payload: VideoFrameUnit::Av2 { unit },
                    ..
                } => Some(unit),
                _ => None,
            })
            .collect();
        assert_eq!(units.len(), 6);
        for (index, unit) in units.iter().enumerate() {
            let config = unit.config().unwrap();
            assert_eq!(config.sequence_is_external(), index < 3);
            assert_eq!(&wire[config.sequence_offset()..][..22], &IVF[46..68]);
            if index > 0 {
                assert_eq!(unit.follows(&units[index - 1].position()), index != 3);
            }
        }
    };
    let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
    check(std::iter::from_fn(|| file.next_frame().unwrap()).collect());
    file.rewind().unwrap();
    check(std::iter::from_fn(|| file.next_frame().unwrap()).collect());
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&wire)), Default::default()).unwrap();
    check(std::iter::from_fn(|| pipe.next_frame().unwrap()).collect());
    let mut live = Fmp4StreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    live.push_bytes(&wire, &mut out).unwrap();
    live.finish_eof().unwrap();
    check(out);
}

#[test]
fn cmaf_zero_default_flags_still_declare_sync_for_dependent_samples() {
    let wire = custom_stream(
        Av02,
        |ftyp, movie| {
            ftyp.compatible_brands.push(FourCC::CMFC);
            movie.mvex.as_mut().unwrap().trexs[0].default_sample_flags = SampleFlags::default();
        },
        &[(1, &IVF[68..286]), (1, &IVF[300..530])],
    );
    let mut reader = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    let mut frames = Vec::new();
    let error = reader.push_bytes(&wire, &mut frames).unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
            .any(|cause| matches!(cause, Mp4AdapterError::Av2SyncMismatch))
    );
    assert_eq!(reader.file_info().unwrap().total_video_samples, 1);
    assert!(frames.last().unwrap().is_video_key_frame());
}

#[test]
fn cmaf_requires_defined_au2c_limits_and_cannot_announce_reserved_sequences() {
    use codec_av2::seq::{Av2Level, Av2Profile};
    use mp4_formats::boxes::InBandAv2CodecConfigurationBox;

    for (profile, level) in [(5, 0), (0, 22)] {
        let wire = custom_stream(
            Au02,
            |ftyp, movie| {
                ftyp.compatible_brands.push(FourCC::CMF2);
                let SampleEntry::Av2 { config, .. } =
                    &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
                else {
                    panic!()
                };
                *config = InBandAv2CodecConfigurationBox {
                    max_profile_idc: Av2Profile::try_from(profile).unwrap(),
                    max_level_idx: Av2Level::try_from(level).unwrap(),
                    max_tier: false,
                }
                .into();
            },
            &[(1, &IVF[46..286])],
        );
        let mut reader = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
        let mut out = Vec::new();
        let error = reader.push_bytes(&wire, &mut out).unwrap_err();
        assert!(
            yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
                .any(|cause| matches!(cause, Mp4AdapterError::UnsupportedCodec(_)))
        );
        assert!(out.is_empty() && reader.file_info().is_none());
    }
    let mut key = IVF[44..286].to_vec();
    key[4] = 0x94; // seq_header_id = 0 and reserved profile 5.
    let VideoFrameUnit::Av2 { unit } =
        codec_common::video::reader::parse_to_nal_units(&key, VideoCodecCommon::AV2, None).unwrap()
    else {
        panic!()
    };
    let mut writer = Fmp4StreamMuxEngine::new_cmaf(Default::default()).unwrap();
    assert!(matches!(
        writer.push_frame(&configuration(&unit)),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    assert!(!writer.init_emitted() && writer.pending_samples() == 0);
    writer.push_frame(&av2_frames()[0]).unwrap();
}

#[test]
fn cmaf_inband_sequence_is_checked_at_activation_not_from_capability_maxima() {
    use codec_av2::seq::Av2Level;
    use mp4_formats::boxes::InBandAv2CodecConfigurationBox;
    let mut changed = GRAY[2..].to_vec();
    changed[3] = 0x1a;
    let wire = custom_stream(
        Au02,
        |ftyp, movie| {
            ftyp.compatible_brands.push(FourCC::CMFC);
            let SampleEntry::Av2 { config, .. } =
                &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[0]
            else {
                panic!()
            };
            *config = InBandAv2CodecConfigurationBox {
                max_level_idx: Av2Level::Level21,
                ..*config.in_band().unwrap()
            }
            .into();
        },
        &[(1, &IVF[46..286]), (1, &changed)],
    );
    let mut demux = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    let mut out = Vec::new();
    let mut sources = Vec::new();
    let error = demux
        .push_bytes_with_sources(&wire, &mut out, Some(&mut sources), |_, _, _| {})
        .unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
            .any(|e| matches!(e, Mp4AdapterError::VideoConfigurationChanged))
    );
    assert_eq!((out.len(), sources.len()), (3, 3));
    assert_eq!(demux.file_info().unwrap().total_video_samples, 1);
}

#[test]
fn cmaf_rejects_sequence_property_changes_and_requires_a_real_sample() {
    let alternate = gray();
    let gray_wire = encoded(
        Av02,
        true,
        &[configuration(&alternate), video(alternate, 0, 0)],
    );
    let (_, movie) = init(&gray_wire);
    let entry = movie.tracks[0].mdia.minf.stbl.stsd.entries[0].clone();
    let mut incompatible = entry.clone();
    let SampleEntry::Av2 { config, .. } = &mut incompatible else {
        panic!()
    };
    // §5.9 sequence_header: change the level from 2.0 to 2.1. The
    // smaller display dimensions of the original gray sequence are legal.
    let mut sequence = GRAY[2..24].to_vec();
    sequence[3] = 0x1a;
    *config = Av2CodecConfiguration::try_from(
        OutOfBandAv2CodecConfigurationBox::try_new(vec![
            Av2Obu::decode_exact(&sequence[..]).unwrap(),
        ])
        .unwrap(),
    )
    .unwrap();
    for brand in [FourCC::CMFC, FourCC::CMF2] {
        let switched = custom_stream(
            Av02,
            |ftyp, movie| {
                ftyp.compatible_brands.push(brand);
                movie.tracks[0]
                    .mdia
                    .minf
                    .stbl
                    .stsd
                    .entries
                    .push(incompatible.clone());
            },
            &[],
        );
        let mut strict = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
        let mut out = Vec::new();
        let error = strict.push_bytes(&switched, &mut out).unwrap_err();
        assert!(
            yams_diagnostics::typed_causes::<Mp4AdapterError>(&error)
                .any(|e| matches!(e, Mp4AdapterError::VideoConfigurationChanged))
        );
        assert!(out.is_empty() && strict.file_info().is_none());
        let init_only = custom_stream(Au02, |ftyp, _| ftyp.compatible_brands.push(brand), &[]);
        strict.push_bytes(&init_only, &mut out).unwrap();
        assert!(strict.finish_eof().is_err());
        let dimensions_only = custom_stream(
            Av02,
            |ftyp, movie| {
                ftyp.compatible_brands.push(brand);
                movie.tracks[0]
                    .mdia
                    .minf
                    .stbl
                    .stsd
                    .entries
                    .push(entry.clone());
            },
            &[(1, &IVF[68..286]), (2, &GRAY[24..])],
        );
        let mut valid = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
        valid.push_bytes(&dimensions_only, &mut Vec::new()).unwrap();
        valid.finish_eof().unwrap();
        assert_eq!(valid.file_info().unwrap().total_video_samples, 2);
    }
}
