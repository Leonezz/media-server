//! Integration tests verifying Analyzer lists and inspects every MP4 track (issue #158).

use std::num::NonZeroU32;

use analyzer_inputs::{
    CodecKind, EntityAnchor, FrameId, FrameKind, Movie, MovieInventory, TrackCapabilityReason,
    TrackId, TrackKind, export_doctor_json, export_doctor_markdown,
    ingest::mp4::Mp4DescriptionStatus, inspect_lineage_node,
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use mp4_formats::{
    boxes::{
        AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, FileTypeBox, HandlerBox,
        HandlerType, MediaBox, MediaHeaderBox, MediaInformationBox, MovieBox, MovieExtendsBox,
        MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleFlags, SampleSizeBox,
        SampleSizeMode, SampleTableBox, SampleToChunkBox, StscEntry, SttsEntry, TimeToSampleBox,
        TrackBox, TrackExtendsBox, TrackHeaderBox, VisualSampleEntryHeader, VisualSampleExtensions,
    },
    descriptors::{
        DecoderConfigDescriptor, EsDescriptor, EsdsBox, ObjectTypeIndication, StreamType,
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box, encode_raw_box},
};
use tokio_util::bytes::Bytes;
use wire_codec::{SyntaxValue, WireDecode, WireEncode};

const TEST_SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const TEST_PPS_NALU: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

fn avcc_bytes() -> Bytes {
    let sps = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    AvcDecoderConfigurationRecord::try_from((&sps, &pps))
        .unwrap()
        .encode_to_bytes()
        .unwrap()
}

fn len_prefixed_idr() -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + TEST_IDR_NALU.len());
    out.extend_from_slice(&(TEST_IDR_NALU.len() as u32).to_be_bytes());
    out.extend_from_slice(TEST_IDR_NALU);
    out
}

fn avc_entry() -> SampleEntry {
    SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        avcc: avcc_bytes(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    }
}

fn aac_entry(channels: u16, asc: &'static [u8]) -> SampleEntry {
    SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(channels, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(asc), 96_000),
        btrt: None,
        chnl: None,
    }
}

fn private_audio_entry() -> SampleEntry {
    SampleEntry::Mp4a {
        // v0 placeholder channel_count=2 must never be reported as a trustworthy channel layout.
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox {
            full_header: FullBoxHeader::new(0, 0),
            es_descriptor: EsDescriptor {
                es_id: 2,
                stream_dependence_flag: false,
                url_flag: false,
                ocr_stream_flag: false,
                stream_priority: 0,
                depends_on_es_id: None,
                url: None,
                ocr_es_id: None,
                decoder_config: Some(DecoderConfigDescriptor {
                    object_type_indication: ObjectTypeIndication::Other(0xC0),
                    stream_type: StreamType::AudioStream,
                    up_stream: false,
                    buffer_size_db: 0,
                    max_bitrate: 192_000,
                    avg_bitrate: 192_000,
                    decoder_specific_info: None,
                }),
                sl_config_predefined: Some(2),
            },
        },
        btrt: None,
        chnl: None,
    }
}

fn opaque_entry() -> SampleEntry {
    let mut payload = vec![0; 28];
    payload[7] = 1;
    SampleEntry::Unknown {
        format: FourCC::new(*b"xaud"),
        data_reference_index: 1,
        payload: Bytes::from(payload),
    }
}

fn eac3_entry() -> SampleEntry {
    let mut payload = vec![0u8; 6];
    payload.extend_from_slice(&1u16.to_be_bytes());
    payload.extend_from_slice(&[0u8; 8]);
    payload.extend_from_slice(&6u16.to_be_bytes());
    payload.extend_from_slice(&16u16.to_be_bytes());
    payload.extend_from_slice(&[0u8; 4]);
    payload.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
    payload.extend_from_slice(
        &encode_raw_box(FourCC::new(*b"dec3"), &[0x0c, 0x00, 0x20, 0x0f, 0x00]).unwrap(),
    );
    SampleEntry::Unknown {
        format: FourCC::new(*b"ec-3"),
        data_reference_index: 1,
        payload: Bytes::from(payload),
    }
}

fn single_stbl(
    entry: SampleEntry,
    sample_sizes: Vec<u32>,
    delta: u32,
    offset: u64,
) -> SampleTableBox {
    if sample_sizes.is_empty() {
        return SampleTableBox {
            stsd: SampleDescriptionBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![entry],
            },
            stts: TimeToSampleBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: Vec::new(),
            },
            ctts: None,
            stsc: SampleToChunkBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: Vec::new(),
            },
            stsz: SampleSizeBox {
                full_header: FullBoxHeader::new(0, 0),
                mode: SampleSizeMode::Variable(Vec::new()),
            },
            stco: ChunkOffsetBox {
                full_header: FullBoxHeader::new(0, 0),
                offsets: Vec::new(),
            },
            stss: None,
            sdtp: None,
            sbgp: Vec::new(),
            sgpd: Vec::new(),
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        };
    }
    SampleTableBox {
        stsd: SampleDescriptionBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![entry],
        },
        stts: TimeToSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![SttsEntry {
                sample_count: sample_sizes.len() as u32,
                sample_delta: delta,
            }],
        },
        ctts: None,
        stsc: SampleToChunkBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![StscEntry {
                first_chunk: NonZeroU32::new(1).unwrap(),
                samples_per_chunk: sample_sizes.len() as u32,
                sample_description_index: NonZeroU32::new(1).unwrap(),
            }],
        },
        stsz: SampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            mode: SampleSizeMode::Variable(sample_sizes),
        },
        stco: ChunkOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            offsets: vec![offset],
        },
        stss: None,
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: None,
    }
}

fn make_track(
    tkhd: TrackHeaderBox,
    handler: HandlerType,
    handler_name: &str,
    language: [u8; 3],
    timescale: u32,
    duration: u64,
    stbl: SampleTableBox,
) -> TrackBox {
    TrackBox {
        tkhd,
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(timescale).unwrap(),
                duration,
                language,
                ..Default::default()
            },
            hdlr: HandlerBox {
                full_header: FullBoxHeader::new(0, 0),
                handler_type: handler,
                name: handler_name.to_owned(),
            },
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl,
            },
        },
        udta: None,
        meta: None,
    }
}

fn build_mp4(moov: &MovieBox, mdat_payload: &[u8]) -> Bytes {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM],
        },
    )
    .unwrap();
    let moov_bytes = encode_box(FourCC::MOOV, moov).unwrap();
    if mdat_payload.is_empty() {
        return Bytes::from([ftyp, moov_bytes].concat());
    }
    let mdat = encode_raw_box(FourCC::MDAT, mdat_payload).unwrap();
    Bytes::from([ftyp, moov_bytes, mdat].concat())
}

fn single_video_file(entry: SampleEntry, samples: &[&[u8]]) -> analyzer_inputs::AnalysisSession {
    video_file(entry, samples, |_| {})
}

fn video_file(
    entry: SampleEntry,
    samples: &[&[u8]],
    edit: impl FnOnce(&mut SampleTableBox),
) -> analyzer_inputs::AnalysisSession {
    let duration = samples.len() as u64 * 40;
    let payload = samples.concat();
    let mut movie = MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_video(1, 64, 64, duration),
            HandlerType::Video,
            "Video",
            *b"und",
            1000,
            duration,
            single_stbl(
                entry,
                samples.iter().map(|s| s.len() as u32).collect(),
                40,
                0,
            ),
        )],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    edit(&mut movie.tracks[0].mdia.minf.stbl);
    let offset = build_mp4(&movie, &payload).len() - payload.len();
    for pos in &mut movie.tracks[0].mdia.minf.stbl.stco.offsets {
        *pos += offset as u64;
    }
    analyzer_inputs::Inputs::from_bytes("video.mp4", build_mp4(&movie, &payload), None).unwrap()
}

#[test]
fn mixed_video_descriptions_keep_the_avc_samples_inspectable_in_both_orders() {
    use mp4_formats::boxes::VvcSampleEntryKind;
    for vvc_first in [true, false] {
        let vvc = SampleEntry::Vvc {
            kind: VvcSampleEntryKind::Vvc1,
            visual: VisualSampleEntryHeader::new(64, 64),
            vvcc: Bytes::from_static(b"opaque"),
            pasp: None,
            btrt: None,
            visual_ext: Default::default(),
        };
        let idr = len_prefixed_idr();
        let opaque = &b"not a decoded VVC picture"[..];
        let (a, b, first, second) = if vvc_first {
            (vvc, avc_entry(), opaque, idr.as_slice())
        } else {
            (avc_entry(), vvc, idr.as_slice(), opaque)
        };
        let s = video_file(a, &[first, second, first], |stbl| {
            stbl.stsd.entries.push(b);
            stbl.stsc.entries = [1, 2, 1]
                .into_iter()
                .enumerate()
                .map(|(i, slot)| StscEntry {
                    first_chunk: NonZeroU32::new(i as u32 + 1).unwrap(),
                    samples_per_chunk: 1,
                    sample_description_index: NonZeroU32::new(slot).unwrap(),
                })
                .collect();
            stbl.stco.offsets = vec![0, first.len() as u64, (first.len() + second.len()) as u64];
        });
        let track = s.tracks[0].id;
        let caps = s.track_capabilities(track).unwrap();
        assert!(
            caps.indexed && caps.demux_supported && caps.syntax_inspectable,
            "{caps:?}"
        );
        let desc = s.mp4_descriptions(track);
        assert_eq!(
            desc[usize::from(!vvc_first)].status,
            Mp4DescriptionStatus::Unsupported
        );
        assert_eq!(
            desc[usize::from(vvc_first)].status,
            Mp4DescriptionStatus::Supported
        );
        let mut pictures = 0;
        for f in s.frames.iter().filter(|f| f.kind != FrameKind::Config) {
            if f.codec == analyzer_inputs::codecs::VVC {
                assert_eq!(f.kind, FrameKind::Unit);
                assert!(f.sub_units.is_empty());
            } else {
                assert_eq!(f.kind, FrameKind::VideoKey);
                assert!(!f.sub_units.is_empty());
                pictures += 1;
            }
        }
        assert_eq!(pictures, if vvc_first { 1 } else { 2 });
    }
}

#[test]
fn registered_vvc_entries_keep_raw_records_without_guessing_nal_width() {
    use mp4_formats::boxes::VvcSampleEntryKind::{Vvc1, Vvi1};
    for kind in [Vvc1, Vvi1] {
        let entry = SampleEntry::Vvc {
            kind,
            visual: VisualSampleEntryHeader::new(64, 64),
            vvcc: Bytes::from_static(b"\x00\x00\x00\x00\xff"),
            pasp: None,
            btrt: None,
            visual_ext: Default::default(),
        };
        let sample = b"\0\0\0\x03\0\xa1\x80";
        let s = single_video_file(entry, &[sample, sample]);
        let track = &s.tracks[0];
        assert_eq!(track.codec, analyzer_inputs::codecs::VVC);
        assert_eq!(s.indexed_samples(track.id), 0);
        assert_eq!(s.frames.len(), 2);
        let caps = s.track_capabilities(track.id).unwrap();
        assert!(caps.discovered && !caps.demux_supported && !caps.preview_compatible);
        assert!(!caps.syntax_inspectable);
        let desc = &s.mp4_descriptions(track.id)[0];
        assert_eq!(desc.status, Mp4DescriptionStatus::Unsupported);
        assert_eq!(
            s.source.slice(desc.record.clone().unwrap()).unwrap(),
            b"\x00\x00\x00\x00\xff"
        );
        for (i, f) in s.frames.iter().enumerate() {
            assert_eq!(f.codec, analyzer_inputs::codecs::VVC);
            assert_eq!(f.kind, FrameKind::Unit);
            assert_eq!(f.pts_ms, 40 * i as i64);
            assert!(f.sub_units.is_empty() && !f.is_corrupted);
            assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), sample);
        }
    }
}

fn av2_entry(kind: mp4_formats::boxes::Av2SampleEntryKind, record: Vec<u8>) -> SampleEntry {
    use mp4_formats::boxes::{
        Av2CodecConfiguration, Av2PixelInformationBox, Av2SampleEntryKind::Av02,
    };
    use wire_codec::WireDecodeWith;
    SampleEntry::Av2 {
        visual: VisualSampleEntryHeader::new(64, 64),
        config: Av2CodecConfiguration::decode_with_exact(Bytes::from(record), kind).unwrap(),
        pixi: (kind == Av02).then(|| {
            Av2PixelInformationBox::decode_exact(Bytes::from_static(&[0, 0, 0, 1, 1, 8, 0x20]))
                .unwrap()
        }),
        additional_colr: Vec::new(),
        pasp: None,
        btrt: None,
        visual_ext: Default::default(),
    }
}

#[test]
fn av2_delayed_display_keeps_its_coded_samples_composition_time() {
    use analyzer_inputs::presentation::PictureId;
    use mp4_formats::boxes::{
        Av2SampleEntryKind::Av02, CompositionOffsetBox, CttsEntries, CttsEntryV1,
    };

    let ivf = include_bytes!("svt-av2.ivf");
    let mut entry = av2_entry(Av02, [&[0, 0][..], &ivf[46..68]].concat());
    let SampleEntry::Av2 { visual, .. } = &mut entry else {
        unreachable!()
    };
    *visual = VisualSampleEntryHeader::new(128, 96);
    // Reuse only coded OBUs. Each sample supplies its own TU boundary.
    let s = video_file(
        entry,
        &[&ivf[68..286], &ivf[300..530], &ivf[532..551]],
        |stbl| {
            stbl.ctts = Some(CompositionOffsetBox {
                full_header: FullBoxHeader::new(1, 0),
                entries: CttsEntries::V1(
                    [0, 40, -40]
                        .map(|sample_offset| CttsEntryV1 {
                            sample_count: 1,
                            sample_offset,
                        })
                        .into(),
                ),
            });
        },
    );
    let graph = s.presentation();
    assert!(graph.displays().iter().map(|event| event.target).eq([
        Ok(PictureId(0)),
        Ok(PictureId(2)),
        Ok(PictureId(1))
    ]));
    let delayed = &graph.displays()[2];
    let coded = graph.action(graph.pictures()[1].producer).unwrap().record;
    let trigger = graph.action(delayed.trigger).unwrap().record;
    assert_ne!(coded, trigger);
    assert_eq!(s.display_time(delayed.id), s.frame_time(coded));
    let times: Vec<_> = graph
        .displays()
        .iter()
        .map(|event| s.display_time(event.id).unwrap().checked_micros().unwrap())
        .collect();
    assert_eq!(times, [0, 40_000, 80_000]);
}

#[test]
fn av2_external_parameter_offsets_follow_cancelled_global_metadata() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
    use mp4_formats::boxes::Av2SampleEntryKind::Av02;
    let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
    let cancel = [5, 0xa0, 0x1f, 8, 1, 0x80];
    let record = [&[0, 1][..], &cancel, &gray[2..24]].concat();
    let s = single_video_file(av2_entry(Av02, record), &[&gray[24..], &gray[24..]]);
    let config = &s.frames[0];
    assert_eq!(config.kind, FrameKind::Config);
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 2);
    for frame in index.frames().iter() {
        let FrameSyntax::Av2 { sequence, .. } = frame.syntax else {
            panic!()
        };
        let header = s.sub_unit(sequence).unwrap();
        assert_eq!(header.frame_id, config.id);
        assert_eq!(
            header.byte_range.start,
            config.payload_range.start + 2 + cancel.len()
        );
    }
    assert!(!s.diagnostics.iter().any(|d| d.code == "MP4_AV2_UNRESOLVED"));
}

#[test]
fn av2_conflicting_external_sequences_never_select_the_last_copy() {
    use mp4_formats::boxes::Av2SampleEntryKind::Av02;
    let data = include_bytes!("svt-av2.ivf");
    let seq = &data[46..68];
    let mut alt = seq.to_vec();
    *alt.last_mut().unwrap() = 0xa5;
    for (first, second) in [(seq, alt.as_slice()), (alt.as_slice(), seq)] {
        let record = [&[0, 1][..], first, second].concat();
        let media = &data[68..286];
        let prefixed = [first, media].concat();
        let s = single_video_file(av2_entry(Av02, record), &[media, &prefixed]);
        assert!(
            s.frames
                .iter()
                .all(|f| matches!(f.kind, FrameKind::Unit | FrameKind::Config))
        );
        assert!(s.diagnostics.iter().any(|d| d.code == "MP4_AV2_INVALID"));
    }
}

#[test]
fn av2_unknown_access_does_not_contradict_an_implicit_sync_declaration() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
    use codec_av2::assembly::Av2RandomAccess;
    use mp4_formats::boxes::{Av2SampleEntryKind::Au02, SyncSampleBox};
    let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
    let sample = [&gray[2..24], &[5, 0x20, 0, 3, 0x41, 0x80], &gray[24..]].concat();
    let s = single_video_file(av2_entry(Au02, vec![0, 0]), &[&sample]);
    let index = assemblies(&s).unwrap();
    assert!(matches!(
        index.frames()[0].syntax,
        FrameSyntax::Av2 {
            access: Av2RandomAccess::RequiresContext,
            ..
        }
    ));
    assert!(!s.diagnostics.iter().any(|d| d.code == "MP4_SYNC_CONFLICT"));
    assert!(!s.frames.iter().any(|f| f.kind == FrameKind::VideoKey));

    // stss is present and identifies only the second of two proven CLK samples.
    let s = video_file(
        av2_entry(Au02, vec![0, 0]),
        &[&gray[2..], &gray[2..]],
        |t| {
            t.stss = Some(SyncSampleBox {
                full_header: FullBoxHeader::new(0, 0),
                sample_numbers: vec![NonZeroU32::new(2).unwrap()],
            });
        },
    );
    let conflicts: Vec<_> = s
        .diagnostics
        .iter()
        .filter(|d| d.code == "MP4_SYNC_CONFLICT")
        .collect();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].frame_id, Some(s.frames[1].id));
}

#[test]
fn av2_samples_use_the_selected_description_and_keep_real_obu_spans() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
    use mp4_formats::boxes::Av2SampleEntryKind::{Au02, Av02};
    let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
    for kind in [Av02, Au02] {
        let (record, media) = match kind {
            Av02 => ([&[0, 0][..], &gray[2..24]].concat(), &gray[24..]),
            Au02 => (vec![0, 0], &gray[2..]),
        };
        let entry = av2_entry(kind, record.clone());
        // Stored samples forbid the explicit TD, even though it is legal in
        // the corresponding elementary stream. Recovery must rebind the slot.
        let s = single_video_file(entry, &[media, gray, media]);
        let track = &s.tracks[0];
        assert_eq!(track.codec, analyzer_inputs::codecs::AV2);
        let caps = s.track_capabilities(track.id).unwrap();
        assert!(
            caps.indexed
                && caps.demux_supported
                && caps.syntax_inspectable
                && !caps.preview_compatible,
            "{caps:?}"
        );
        assert_eq!(
            s.mp4_descriptions(track.id)[0].status,
            Mp4DescriptionStatus::Supported
        );
        assert_eq!(
            caps.reason,
            Some(TrackCapabilityReason::NoPreviewDecoder {
                codec: analyzer_inputs::codecs::AV2,
            })
        );
        assert_eq!(s.frames.len(), 5);
        assert_eq!(s.frames[2].kind, FrameKind::Unit);
        assert!(s.frames[2].is_corrupted);
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 2);
        for i in [1, 4] {
            let f = &s.frames[i];
            assert_eq!(f.kind, FrameKind::VideoKey);
            assert!(!f.is_corrupted);
            assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), media);
            let config = &s.frames[i - 1];
            assert_eq!(config.kind, FrameKind::Config);
            let node = s.resolve_lineage(EntityAnchor::Frame(config.id));
            let view = inspect_lineage_node(&s, node.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            let version = view
                .tree
                .nodes
                .iter()
                .find(|node| node.name() == "version")
                .unwrap();
            assert_eq!(version.span.wire_bits(), 4);
            assert_eq!(
                s.source.slice(config.payload_range.clone()).unwrap(),
                record
            );
            assert_eq!(s.mp4_record(f.id).unwrap().config, Some(config.id));
            let frame = index.for_record(f.id).next().unwrap();
            let FrameSyntax::Av2 { sequence, .. } = frame.syntax else {
                panic!()
            };
            let seq = s.sub_unit(sequence).unwrap();
            assert_eq!(seq.frame_id, if kind == Av02 { config.id } else { f.id });
            assert_eq!(
                s.source.slice(seq.byte_range.clone()).unwrap(),
                &gray[2..24]
            );
            assert_eq!(
                s.sub_units_of(f.id)[0].byte_range.start,
                f.payload_range.start
            );
            let node = s.resolve_lineage(EntityAnchor::Frame(f.id));
            let report = inspect_lineage_node(&s, node.active_node().unwrap()).unwrap();
            assert!(report.error_message.is_none(), "{:?}", report.error_message);
        }
    }
}

#[test]
fn mixed_track_movie_lists_all_tracks_in_order_and_navigates_to_stsd() {
    let v0 = len_prefixed_idr();
    let private_audio = [0x12u8, 0x34, 0x56, 0x78];
    let opaque = [0x0Bu8, 0x77, 0x00, 0x00];
    let payload = [v0.as_slice(), &private_audio, &opaque].concat();

    let moov_at = |v_off: u64, m_off: u64, a_off: u64| MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(1000).unwrap(),
            duration: 1000,
            next_track_id: 4,
            ..Default::default()
        },
        tracks: vec![
            make_track(
                TrackHeaderBox::default_video(1, 640, 360, 1000),
                HandlerType::Video,
                "Video",
                *b"eng",
                30_000,
                1000,
                single_stbl(avc_entry(), vec![v0.len() as u32], 1000, v_off),
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 1000),
                HandlerType::Audio,
                "Private audio",
                *b"und",
                48_000,
                1152,
                single_stbl(
                    private_audio_entry(),
                    vec![private_audio.len() as u32],
                    1152,
                    m_off,
                ),
            ),
            make_track(
                TrackHeaderBox::default_audio(3, 1000),
                HandlerType::Audio,
                "xaud",
                *b"fra",
                48_000,
                1536,
                single_stbl(opaque_entry(), vec![opaque.len() as u32], 1536, a_off),
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let dummy = build_mp4(&moov_at(0, 0, 0), &payload);
    let mdat_base = (dummy.len() - payload.len()) as u64;
    let bytes = build_mp4(
        &moov_at(
            mdat_base,
            mdat_base + v0.len() as u64,
            mdat_base + (v0.len() + private_audio.len()) as u64,
        ),
        &payload,
    );

    let session = analyzer_inputs::Inputs::from_bytes("mixed.mp4", bytes, None).unwrap();
    assert_eq!(session.tracks.len(), 3);

    // Track 1: H.264 video (indexed)
    let t0 = &session.tracks[0];
    assert_eq!(t0.source_track_id, Some(1));
    assert_eq!(t0.kind, TrackKind::Video);
    assert_eq!(t0.codec, analyzer_inputs::codecs::AVC);
    let i0 = t0.container_info.as_ref().unwrap();
    assert_eq!(i0.handler_fourcc, "vide");
    assert_eq!(i0.sample_entry_fourcc.as_deref(), Some("avc1"));
    assert_eq!(i0.declared_sample_count, Some(1));
    assert!(i0.capabilities.indexed);
    assert!(i0.capabilities.preview_compatible);
    assert!(i0.capabilities.syntax_inspectable);
    assert_eq!(i0.capabilities.reason, None);

    // A private OTI cannot establish the codec or the channel layout.
    let t1 = &session.tracks[1];
    assert_eq!(t1.source_track_id, Some(2));
    assert_eq!(t1.kind, TrackKind::Audio);
    assert_eq!(t1.codec, CodecKind::Unknown("mp4a (OTI 0xC0)".to_owned()));
    assert_eq!(t1.channels, None);
    let i1 = t1.container_info.as_ref().unwrap();
    assert_eq!(i1.handler_fourcc, "soun");
    assert_eq!(i1.sample_entry_fourcc.as_deref(), Some("mp4a"));
    assert_eq!(i1.esds_object_type_indication, Some(0xC0));
    assert_eq!(i1.declared_sample_count, Some(1));
    assert!(!i1.capabilities.indexed);
    assert!(!i1.capabilities.preview_compatible);
    assert!(i1.capabilities.syntax_inspectable);
    assert_eq!(
        i1.capabilities.reason,
        Some(TrackCapabilityReason::UnsupportedEsdsObjectType {
            object_type_indication: 0xC0
        })
    );

    // Track 3: xaud unknown sample entry
    let t2 = &session.tracks[2];
    assert_eq!(t2.source_track_id, Some(3));
    assert_eq!(t2.kind, TrackKind::Audio);
    assert_eq!(t2.codec, CodecKind::Unknown("xaud".to_owned()));
    assert_eq!(t2.channels, None);
    let i2 = t2.container_info.as_ref().unwrap();
    assert_eq!(i2.handler_fourcc, "soun");
    assert_eq!(i2.sample_entry_fourcc.as_deref(), Some("xaud"));
    assert_eq!(i2.esds_object_type_indication, None);
    assert_eq!(i2.language.as_deref(), Some("fra"));
    assert_eq!(i2.declared_sample_count, Some(1));
    assert!(!i2.capabilities.indexed);
    assert!(!i2.capabilities.preview_compatible);
    assert!(i2.capabilities.syntax_inspectable);
    assert_eq!(
        i2.capabilities.reason,
        Some(TrackCapabilityReason::UnsupportedSampleEntry {
            fourcc: "xaud".to_owned()
        })
    );

    // TrackConfig lineage for unindexed tracks must NOT follow moov.frame_id into Track 1's video config.
    let stack_private_audio = session.resolve_lineage(EntityAnchor::TrackConfig(TrackId(1)));
    let node_private_audio = stack_private_audio.active_node().unwrap();
    assert_eq!(node_private_audio.frame_id, None);
    assert_eq!(node_private_audio.badge, "STSD");
    assert_eq!(
        node_private_audio.target,
        analyzer_inputs::targets::ISOBMFF_BOX
    );
    let view_private_audio = inspect_lineage_node(&session, node_private_audio).unwrap();
    assert_eq!(view_private_audio.error_message, None);
    let oti_node = view_private_audio
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "object_type_indication")
        .expect("object_type_indication in stsd syntax tree");
    assert_eq!(oti_node.value, SyntaxValue::UInt(0xC0));

    let stack_opaque = session.resolve_lineage(EntityAnchor::TrackConfig(TrackId(2)));
    let node_opaque = stack_opaque.active_node().unwrap();
    assert_eq!(node_opaque.frame_id, None);
    assert_eq!(node_opaque.badge, "STSD");
    let view_opaque = inspect_lineage_node(&session, node_opaque).unwrap();
    assert_eq!(view_opaque.error_message, None);
    assert!(view_opaque.tree.nodes.iter().any(|n| n.name() == "box_type"
        && n.value == SyntaxValue::UInt(u64::from(u32::from_be_bytes(*b"xaud")))));

    // JSON & Markdown exports keep the complete track inventory.
    let json = export_doctor_json(&session).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let jtracks = parsed["tracks"].as_array().unwrap();
    assert_eq!(jtracks.len(), 3);
    assert_eq!(jtracks[0]["source_track_id"], 1);
    assert_eq!(jtracks[1]["source_track_id"], 2);
    assert_eq!(
        jtracks[1]["container_info"]["esds_object_type_indication"],
        0xC0
    );
    assert_eq!(jtracks[2]["source_track_id"], 3);
    assert_eq!(jtracks[2]["container_info"]["sample_entry_fourcc"], "xaud");
    let md = export_doctor_markdown(&session);
    assert!(
        md.contains("`--track 1` mp4a (OTI 0xC0) · Track 2 · moov #1"),
        "{md}"
    );
    assert!(md.contains("oti=0xC0"), "{md}");
    assert!(md.contains("entry=xaud"), "{md}");
}

#[test]
fn self_describing_audio_tracks_require_a_valid_sample_before_indexing() {
    use media_core::sample::SamplePayload;

    let mpeg_audio = |oti, rate| SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, rate),
        esds: EsdsBox::from_mpeg_audio(oti, 0).unwrap(),
        btrt: None,
        chnl: None,
    };
    let mpeg1 = mpeg_audio(ObjectTypeIndication::Mpeg1Audio, 48_000);
    let mpeg2 = mpeg_audio(ObjectTypeIndication::Mpeg2Audio, 24_000);
    let dac3 = Bytes::from_static(&[0x10, 0x3c, 0xc0]);
    let ac3 = SampleEntry::Ac3 {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        dac3: dac3.clone(),
        btrt: None,
        chnl: None,
    };
    // Silent Layer III frames, MPEG-1 stereo (160 kb/s) and MPEG-2 mono (64 kb/s).
    let mut stereo = [0u8; 480];
    stereo[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x44]);
    let mut mono = [0u8; 192];
    mono[..4].copy_from_slice(&[0xff, 0xf3, 0x84, 0xc0]);
    let surround = include_bytes!("../../../codec/ac3/tests/surround.ac3");
    // Layer II has a different bitrate index for the same 480-byte frame.
    let mut layer_ii = stereo;
    layer_ii[..4].copy_from_slice(&[0xff, 0xfd, 0x94, 0x44]);
    let tracks = [
        (mpeg1.clone(), 48_000, 1152, stereo.as_slice()),
        (mpeg2.clone(), 24_000, 576, mono.as_slice()),
        (ac3.clone(), 48_000, 1536, surround.as_slice()),
        (mpeg1, 48_000, 1152, layer_ii.as_slice()),
        (mpeg2, 24_000, 576, &mono[..4]),
        (ac3, 48_000, 1536, &surround[..4]),
    ];
    let mut payload = Vec::new();
    let mut movie = MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: tracks.len() as u32 + 1,
            ..Default::default()
        },
        tracks: Vec::new(),
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    for (i, (entry, rate, ticks, bytes)) in tracks.iter().enumerate() {
        movie.tracks.push(make_track(
            TrackHeaderBox::default_audio(i as u32 + 1, 0),
            HandlerType::Audio,
            "Sound",
            *b"und",
            *rate,
            u64::from(*ticks),
            single_stbl(
                entry.clone(),
                vec![bytes.len() as u32],
                *ticks,
                payload.len() as u64,
            ),
        ));
        payload.extend_from_slice(bytes);
    }
    let base = (build_mp4(&movie, &payload).len() - payload.len()) as u64;
    for track in &mut movie.tracks {
        track.mdia.minf.stbl.stco.offsets[0] += base;
    }
    let session =
        analyzer_inputs::Inputs::from_bytes("audio.mp4", build_mp4(&movie, &payload), None)
            .unwrap();
    assert_eq!(session.tracks.len(), tracks.len());
    for (i, (_, rate, ticks, bytes)) in tracks.iter().enumerate() {
        let track = &session.tracks[i];
        let info = track.container_info.as_ref().unwrap();
        let frames = session.track_frames(track.id);
        let sample = session.frame(*frames.last().unwrap()).unwrap();
        let record = session.mp4_record(sample.id).unwrap();
        let description = session.mp4_description(sample.id).unwrap();
        let (declared_codec, oti) = match i % 3 {
            0 => ("MPEG Audio", Some(0x6b)),
            1 => ("MPEG Audio", Some(0x69)),
            _ => ("AC-3", None),
        };
        assert_eq!(info.esds_object_type_indication, oti);
        assert_eq!(description.status, Mp4DescriptionStatus::Supported);
        assert_eq!(description.codec.short_name(), declared_codec);
        assert!(info.capabilities.syntax_inspectable);
        assert_eq!(info.capabilities.preview_compatible, i < 3);
        assert_eq!(
            &session.source.as_slice()[sample.payload_range.clone()],
            *bytes
        );
        assert_eq!(record.clock().unwrap().duration, *ticks);
        if i >= 3 {
            assert_eq!(track.codec.short_name(), declared_codec);
            assert_eq!(track.channels, oti.is_none().then_some(6));
            assert_eq!(frames.len(), 1);
            assert!(session.track_configs(track.id).is_empty());
            assert_eq!(session.indexed_samples(track.id), 0);
            assert!(!info.capabilities.indexed);
            assert_eq!(sample.kind, FrameKind::Unit);
            assert!(sample.is_corrupted);
            assert_eq!(sample.codec, description.codec);
            let stack = session.resolve_lineage(EntityAnchor::TrackConfig(track.id));
            let node = stack.active_node().unwrap();
            assert_eq!(node.badge, "STSD");
            assert_eq!(Some(&node.byte_range), info.stsd_byte_range.as_ref());
            let view = inspect_lineage_node(&session, node).unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(
                &view.raw_bytes[..],
                &session.source.as_slice()[node.byte_range.clone()]
            );
            assert!(
                session
                    .frame_diagnostics(sample.id)
                    .any(|d| d.code == "MP4_INVALID_SAMPLE")
            );
            continue;
        }
        let codec = if i == 2 { "AC-3" } else { "MP3" };
        assert_eq!(track.codec.short_name(), codec);
        assert!(track.label.starts_with(codec));
        assert_eq!(track.channels, Some([2, 1, 6][i]));
        assert_eq!(track.sample_rate, Some(*rate));
        assert!(info.capabilities.demux_supported);
        assert!(info.capabilities.indexed);
        assert_eq!(info.capabilities.reason, None);
        let (expected, target, field) = if i == 2 {
            (
                analyzer_inputs::codecs::AC3,
                analyzer_inputs::targets::AC3_FRAME,
                "acmod",
            )
        } else {
            (
                analyzer_inputs::codecs::MP3,
                analyzer_inputs::targets::MP3_FRAME,
                "main_data_begin",
            )
        };
        assert_eq!(track.codec, expected);
        assert_eq!(
            session.audio_configuration(sample.id),
            Some(if i == 2 { frames[0] } else { sample.id })
        );
        assert_eq!(
            session.audio_duration_us(sample.id),
            Some(if i == 2 { 32_000 } else { 24_000 })
        );
        let unit = session.sub_unit(sample.sub_units[0]).unwrap();
        assert_eq!(unit.byte_range, sample.payload_range);
        assert_eq!(unit.inspect_target, target);
        for anchor in [
            EntityAnchor::SubUnit(unit.id),
            EntityAnchor::Frame(sample.id),
        ] {
            let stack = session.resolve_lineage(anchor);
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.error_message, None);
            assert!(
                view.tree.nodes.iter().any(|n| n.name() == field),
                "{field} in {}",
                view.tree
            );
        }
        assert_eq!(session.indexed_samples(track.id), 1);
        assert_eq!(frames.len(), 2);
        assert_eq!(sample.kind, FrameKind::Audio);
        assert_eq!(sample.codec, track.codec);
        assert!(!sample.is_corrupted);
        assert_eq!(record.config, Some(frames[0]));
        let config = session.frame(frames[0]).unwrap();
        assert_eq!(config.kind, FrameKind::Config);
        let source = session.mp4_record(config.id).unwrap().source;
        let stack = session.resolve_lineage(EntityAnchor::TrackConfig(track.id));
        let node = stack.active_node().unwrap();
        let view = inspect_lineage_node(&session, node).unwrap();
        assert_eq!(view.error_message, None);
        if i == 2 {
            assert_eq!(node.frame_id, Some(config.id));
            assert_eq!(&view.raw_bytes[..], &dac3[..]);
            assert!(matches!(source.payload, SamplePayload::Description(_)));
            assert_eq!(description.record.as_ref(), Some(&config.payload_range));
            assert_eq!(
                &session.source.as_slice()[config.payload_range.clone()],
                &dac3[..]
            );
        } else {
            assert_eq!(source.payload, SamplePayload::InBand);
            assert!(config.payload_range.is_empty());
            assert!(description.record.is_none());
            // MPEG audio has no separate decoder-specific record. Inspect the
            // header from the sample that established the configuration and
            // keep the signalled object type accessible on the stsd layer.
            assert_eq!(node.frame_id, Some(sample.id));
            assert_eq!(node.byte_range, sample.payload_range);
            assert_eq!(&view.raw_bytes[..], *bytes);
            assert!(view.tree.nodes.iter().any(|n| n.name() == field));
            let stsd = stack
                .slots
                .iter()
                .filter_map(|s| s.active_node())
                .find(|n| n.badge == "STSD")
                .unwrap();
            let entry = inspect_lineage_node(&session, stsd).unwrap();
            assert!(entry.tree.nodes.iter().any(|n| {
                n.name() == "object_type_indication"
                    && n.value == SyntaxValue::UInt(oti.unwrap().into())
            }));
        }
    }
}

#[test]
fn two_supported_audio_tracks_preserve_both_without_duplicates_or_phantom_frames() {
    let a0 = [0x21u8, 0x10, 0x04, 0x60];
    let a1 = [0x21u8, 0x10, 0x04, 0x61];
    let payload = [a0.as_slice(), &a1].concat();

    let moov_at = |off0: u64, off1: u64| MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(48_000).unwrap(),
            duration: 2048,
            next_track_id: 3,
            ..Default::default()
        },
        tracks: vec![
            make_track(
                TrackHeaderBox::default_audio(1, 2048),
                HandlerType::Audio,
                "Stereo",
                *b"eng",
                48_000,
                2048,
                SampleTableBox {
                    stsd: SampleDescriptionBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![aac_entry(2, &[0x11, 0x90]), aac_entry(1, &[0x11, 0x88])],
                    },
                    stts: TimeToSampleBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![SttsEntry {
                            sample_count: 2,
                            sample_delta: 1024,
                        }],
                    },
                    ctts: None,
                    stsc: SampleToChunkBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![
                            StscEntry {
                                first_chunk: NonZeroU32::new(1).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(1).unwrap(),
                            },
                            StscEntry {
                                first_chunk: NonZeroU32::new(2).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(2).unwrap(),
                            },
                        ],
                    },
                    stsz: SampleSizeBox {
                        full_header: FullBoxHeader::new(0, 0),
                        mode: SampleSizeMode::Variable(vec![a0.len() as u32, a1.len() as u32]),
                    },
                    stco: ChunkOffsetBox {
                        full_header: FullBoxHeader::new(0, 0),
                        offsets: vec![off0, off0 + a0.len() as u64],
                    },
                    stss: None,
                    sdtp: None,
                    sbgp: Vec::new(),
                    sgpd: Vec::new(),
                    saiz: Vec::new(),
                    saio: Vec::new(),
                    senc: None,
                },
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 1024),
                HandlerType::Audio,
                "Alternate Mono",
                *b"spa",
                48_000,
                1024,
                single_stbl(
                    aac_entry(1, &[0x11, 0x88]),
                    vec![a1.len() as u32],
                    1024,
                    off1,
                ),
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let dummy = build_mp4(&moov_at(0, 0), &payload);
    let mdat_base = (dummy.len() - payload.len()) as u64;
    let bytes = build_mp4(&moov_at(mdat_base, mdat_base + a0.len() as u64), &payload);

    let session = analyzer_inputs::Inputs::from_bytes("two-audio.mp4", bytes, None).unwrap();
    assert_eq!(session.tracks.len(), 2);
    assert_eq!(session.tracks[0].source_track_id, Some(1));
    assert_eq!(session.tracks[1].source_track_id, Some(2));
    // Track 1 had a mid-stream stsd description switch (stereo -> mono) without duplicating tracks.
    assert_eq!(session.track_configs(TrackId(0)).len(), 2);
    assert_eq!(
        session
            .track_frames(TrackId(0))
            .iter()
            .filter(|id| session.frame(**id).unwrap().kind != FrameKind::Config)
            .count(),
        2
    );
    let alternate = session.track_frames(TrackId(1));
    assert_eq!(alternate.len(), 2);
    assert_eq!(session.frame(alternate[0]).unwrap().kind, FrameKind::Config);
    let sample = session.frame(alternate[1]).unwrap();
    assert_eq!(sample.kind, FrameKind::Audio);
    assert_eq!(
        &session.source.as_slice()[sample.payload_range.clone()],
        &a1
    );
    assert_eq!(session.indexed_samples(TrackId(1)), 1);

    let info0 = session.tracks[0].container_info.as_ref().unwrap();
    let info1 = session.tracks[1].container_info.as_ref().unwrap();
    assert!(info0.capabilities.indexed);
    assert!(info1.capabilities.indexed);
    assert!(info1.capabilities.demux_supported);
    assert!(info1.capabilities.preview_compatible);
    assert_eq!(info1.capabilities.reason, None);

    let stack = session.resolve_lineage(EntityAnchor::TrackConfig(TrackId(1)));
    let node = stack.active_node().unwrap();
    assert_eq!(node.frame_id, Some(alternate[0]));
    assert_eq!(
        node.target,
        analyzer_inputs::targets::AAC_AUDIO_SPECIFIC_CONFIG
    );
    let stsd = stack.slots[2].active_node().unwrap();
    assert_eq!(stsd.badge, "STSD");
    assert_eq!(Some(&stsd.byte_range), info1.stsd_byte_range.as_ref());
    assert_eq!(
        inspect_lineage_node(&session, node).unwrap().error_message,
        None
    );
}

fn audio_fragment(entry: SampleEntry) -> Vec<u8> {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    };
    use media_core::MediaFrame;
    use mp4_adapter::mux::Fmp4Muxer;
    use mp4_formats::header::parse_child_boxes;

    let asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let config = AudioConfig::from(asc);
    let format = config.audio_format().unwrap();
    let mut bytes = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut bytes, Default::default());
    mux.write_frame(&MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: format,
        config: Box::new(config),
    })
    .unwrap();
    mux.write_frame(&MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            format.sample_rate,
            format.sample_format,
            format.channels,
            0,
        ),
        payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
    })
    .unwrap();
    mux.finish().unwrap();

    // Keep moof-relative offsets and the same source track ID for every initialization.
    let mut result = Vec::new();
    for mut child in parse_child_boxes(bytes.into()).unwrap() {
        if child.header.box_type == FourCC::MOOV {
            let mut moov = MovieBox::decode_exact(child.payload).unwrap();
            moov.tracks[0].mdia.minf.stbl.stsd.entries = vec![entry.clone()];
            child.payload = moov.encode_to_bytes().unwrap();
        }
        result.extend_from_slice(&child.encode_to_bytes().unwrap());
    }
    result
}

// Reuse the muxer's complete fragment structure. Supply an explicit
// duration, size and description so the sample does not depend on trex.
fn append_fragment(bytes: &mut Vec<u8>, slot: u32, dts: u64, raw: &[u8], duration: u32) {
    use mp4_formats::boxes::{MovieFragmentBox, TrackFragmentDecodeTimeBox, TrunSample};
    let template = audio_fragment(aac_entry(2, &[0x11, 0x90]));
    let child = mp4_formats::header::parse_child_boxes(template.into())
        .unwrap()
        .into_iter()
        .find(|c| c.header.box_type == FourCC::MOOF)
        .unwrap();
    let mut moof = MovieFragmentBox::decode_exact(child.payload).unwrap();
    let traf = &mut moof.trafs[0];
    traf.tfhd.track_id = 1;
    traf.tfhd.sample_description_index = Some(slot);
    traf.tfdt = Some(TrackFragmentDecodeTimeBox {
        full_header: FullBoxHeader::new(1, 0),
        base_media_decode_time: dts,
    });
    let run = &mut traf.truns[0];
    run.full_header = FullBoxHeader::new(0, 0);
    run.data_offset = Some(0);
    run.samples = vec![TrunSample {
        duration: Some(duration),
        size: Some(raw.len() as u32),
        flags: None,
        composition_time_offset: None,
    }];
    let offset = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
    moof.trafs[0].truns[0].data_offset = Some(offset as i32);
    bytes.extend(encode_box(FourCC::MOOF, &moof).unwrap());
    bytes.extend(encode_raw_box(FourCC::MDAT, raw).unwrap());
}

fn audio_file(
    entry: SampleEntry,
    samples: &[(&[u8], u32)],
    change: impl FnOnce(&mut MovieBox),
) -> Bytes {
    let sizes = samples.iter().map(|(raw, _)| raw.len() as u32).collect();
    let mut stbl = single_stbl(entry, sizes, 0, 0);
    stbl.stts.entries = samples
        .iter()
        .map(|&(_, sample_delta)| SttsEntry {
            sample_count: 1,
            sample_delta,
        })
        .collect();
    let duration = samples.iter().map(|&(_, dt)| u64::from(dt)).sum();
    let mut movie = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![make_track(
            TrackHeaderBox::default_audio(1, duration),
            HandlerType::Audio,
            "Audio",
            *b"und",
            48000,
            duration,
            stbl,
        )],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    change(&mut movie);
    let payload = samples
        .iter()
        .flat_map(|(data, _)| data.iter().copied())
        .collect::<Vec<_>>();
    let offset = build_mp4(&movie, &payload).len() - payload.len();
    for pos in &mut movie.tracks[0].mdia.minf.stbl.stco.offsets {
        *pos += offset as u64;
    }
    build_mp4(&movie, &payload)
}

mod alac {
    use super::*;
    use analyzer_inputs::{codecs::ALAC, ingest::mp4::AlacLayout};
    use codec_alac::ChannelLayoutTag;
    use mp4_formats::boxes::{AlacSpecificBox, QuickTimeChannelLayout};

    const TRACK: TrackId = TrackId(0);
    const COOKIE: [u8; 24] = [
        0, 0, 16, 0, 0, 16, 40, 10, 14, 3, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xbb, 0x80,
    ];
    // One SCE and one CPE, each with an explicit count of one, carrying
    // literal 16-bit samples 0x8001, 0x1122 and 0x3344. END plus seven pad bits.
    const FRAME: &[u8] = &[
        0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x03, 0x00, 0x02, 0x40, 0x00, 0x24, 0x00, 0x00, 0x00,
        0x04, 0x44, 0x88, 0xcd, 0x13, 0x80,
    ];

    fn layout(tag: u16, count: u16) -> [u8; 16] {
        let mut payload = [0; 16];
        payload[4..6].copy_from_slice(&tag.to_be_bytes());
        payload[6..8].copy_from_slice(&count.to_be_bytes());
        payload
    }

    fn entry(cookie: &[u8], chan: Option<[u8; 16]>) -> SampleEntry {
        SampleEntry::Alac {
            // Core Audio writes compatibility fields on the outer entry.
            audio: AudioSampleEntryHeader::new(2, 44100),
            alac: AlacSpecificBox::try_new(Bytes::copy_from_slice(cookie)).unwrap(),
            chan: chan.map(|raw| QuickTimeChannelLayout::decode_exact(raw.as_slice()).unwrap()),
            btrt: None,
            chnl: None,
        }
    }
    fn open(data: Bytes) -> analyzer_inputs::AnalysisSession {
        analyzer_inputs::Inputs::from_bytes("audio.m4a", data, None).unwrap()
    }

    #[test]
    fn quicktime_v2_explicit_rate_and_channel_count_must_agree_with_the_cookie() {
        // FFmpeg MOV sound description v2. The legacy 16.16 field is
        // the compatibility value 1 Hz, followed by the actual double.
        let mut raw = [
            0, 0, 0, 0, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 3, 0, 16, 255, 254, 0, 0, 0, 1, 0,
            0, 0, 0, 0, 72, 64, 191, 64, 0, 0, 0, 0, 0, 0, 0, 0, 3, 127, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        use Mp4DescriptionStatus::{Invalid, Supported};
        for (rate, channels, status) in [
            (48_000_f64, 3u32, Supported),
            (48_000.25, 3, Invalid),
            (96_000., 3, Invalid),
            (48_000., 4, Invalid),
        ] {
            raw[32..40].copy_from_slice(&rate.to_be_bytes());
            raw[40..44].copy_from_slice(&channels.to_be_bytes());
            let mut e = entry(&COOKIE, None);
            let SampleEntry::Alac { audio, .. } = &mut e else {
                unreachable!()
            };
            *audio = AudioSampleEntryHeader::decode_exact(raw.as_slice()).unwrap();
            let s = open(audio_file(e, &[(FRAME, 1)], |_| {}));
            assert_eq!(
                s.mp4_descriptions(TRACK)[0].status,
                status,
                "{rate} Hz, {channels} ch"
            );
        }
    }

    #[test]
    fn effective_cookie_and_channel_order_survive_the_compatibility_header() {
        let mut extended = COOKIE.to_vec();
        extended.extend(b"\0\0\0\x18chan");
        extended.extend(layout(113, 3));
        let center_first = AlacLayout::Named(ChannelLayoutTag::Mpeg3_0B);
        for (raw, chan, order) in [
            (&COOKIE[..], None, AlacLayout::Discrete),
            (&COOKIE, Some(layout(113, 3)), AlacLayout::Mpeg3_0A),
            (&COOKIE, Some(layout(114, 3)), center_first),
            (&extended, None, center_first),
        ] {
            let s = open(audio_file(entry(raw, chan), &[(FRAME, 1)], |_| {}));
            let desc = &s.mp4_descriptions(TRACK)[0];
            assert_eq!(
                desc.status,
                Mp4DescriptionStatus::Supported,
                "{:?}",
                s.diagnostics
            );
            assert_eq!(desc.codec, ALAC);
            let c = desc.alac_config().unwrap();
            assert_eq!(c.layout(), order);
            assert_eq!(c.specific().bit_depth.get(), 16);
            let info = s.track(TRACK).unwrap();
            assert_eq!((info.sample_rate, info.channels), (Some(48_000), Some(3)));
            let caps = s.track_capabilities(TRACK).unwrap();
            assert!(caps.indexed && caps.syntax_inspectable && caps.preview_compatible);
            let ids = s.track_frames(TRACK);
            assert_eq!(ids.len(), 2, "{:?}", s.diagnostics);
            let header = s.frame(ids[0]).unwrap();
            assert_eq!(header.kind, FrameKind::Config);
            assert_eq!(desc.record.as_ref(), Some(&header.byte_range));
            assert_eq!(s.source.slice(header.byte_range.clone()).unwrap(), raw);
            let packet = s.frame(ids[1]).unwrap();
            assert!(!packet.is_corrupted, "{:?}", s.diagnostics);
            let mp4 = s.mp4_record(ids[1]).unwrap();
            assert_eq!(mp4.config, Some(header.id));
            assert_eq!(mp4.audible_samples(), Some(0..1));
            assert!(s.mp4_config(packet.id).is_none());
            for (f, field) in [(header, "bit_depth"), (packet, "explicit_count")] {
                let unit = s.sub_units_of(f.id)[0];
                assert_eq!(unit.byte_range, f.byte_range);
                for anchor in [EntityAnchor::Frame(f.id), EntityAnchor::SubUnit(unit.id)] {
                    let stack = s.resolve_lineage(anchor);
                    let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
                    assert_eq!(view.error_message, None);
                    assert!(
                        view.tree.nodes.iter().any(|n| n.name() == field),
                        "{}",
                        view.tree
                    );
                }
            }
        }
    }

    #[test]
    fn unavailable_layouts_and_contradictions_retain_the_description_and_reason() {
        use Mp4DescriptionStatus::{Invalid, Unsupported};
        let mut future = COOKIE;
        future[4] = 1;
        let mut too_many = COOKIE;
        too_many[9] = 9;
        let mut explicit = entry(&COOKIE, None);
        let SampleEntry::Alac { audio, .. } = &mut explicit else {
            unreachable!()
        };
        *audio = AudioSampleEntryHeader::with_sampling_rate_box(3, 96_000).unwrap();
        let mut extended = COOKIE.to_vec();
        extended.extend(b"\0\0\0\x18chan");
        extended.extend(layout(113, 3));
        for (e, status) in [
            (entry(&future, None), Unsupported),
            (entry(&too_many, None), Unsupported),
            (entry(&COOKIE, Some(layout(0x7fff, 3))), Unsupported),
            (entry(&COOKIE, Some(layout(101, 2))), Invalid),
            (entry(&extended, Some(layout(114, 3))), Invalid),
            (entry(&COOKIE[..23], None), Invalid),
            (explicit, Invalid),
        ] {
            let s = open(audio_file(e, &[(FRAME, 1)], |_| {}));
            let desc = &s.mp4_descriptions(TRACK)[0];
            assert_eq!(desc.codec, ALAC);
            assert_eq!(desc.status, status, "{:?}", s.diagnostics);
            assert!(desc.alac_config().is_none());
            assert!(!s.track_capabilities(TRACK).unwrap().preview_compatible);
            let code = if status == Invalid {
                "MP4_INVALID_DESCRIPTION"
            } else {
                "MP4_UNSUPPORTED_DESCRIPTION"
            };
            assert!(
                s.diagnostics.iter().any(|d| d.code == code),
                "{:?}",
                s.diagnostics
            );
        }
    }

    #[test]
    fn moov_classifies_the_mounted_cookie_as_codec_syntax() {
        let s = open(audio_file(entry(&COOKIE, None), &[(FRAME, 1)], |_| {}));
        let moov = s.track(TRACK).unwrap().init_packet.unwrap();
        let stack = s.resolve_lineage(EntityAnchor::Packet(moov));
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        let cookie = view
            .tree
            .nodes
            .iter()
            .find(|n| n.desc == codec_alac::MagicCookie::SCHEMA.root.descriptor())
            .unwrap();
        let field = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "codec_config")
            .unwrap();
        assert_eq!(cookie.span, field.span);
        assert_eq!(cookie.span.byte_range().len(), COOKIE.len());
        assert!(
            view.profile.codec_roots.contains(&cookie.name()),
            "{}",
            cookie.name()
        );
    }

    #[test]
    fn sync_conflicts_are_independent_of_the_declared_max_packet_size() {
        let mut cookie = COOKIE;
        cookie[12..16].copy_from_slice(&16_u32.to_be_bytes());
        let s = open(audio_file(
            entry(&cookie, None),
            &[(FRAME, 1), (FRAME, 1)],
            |m| {
                m.tracks[0].mdia.minf.stbl.stss = Some(mp4_formats::boxes::SyncSampleBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sample_numbers: vec![NonZeroU32::new(1).unwrap()],
                });
            },
        ));
        let ids = s.track_frames(TRACK);
        for (id, sync_conflicts) in [(ids[1], 0), (ids[2], 1)] {
            assert!(!s.frame(id).unwrap().is_corrupted);
            let count = |code: &str| {
                s.diagnostics
                    .iter()
                    .filter(|d| d.frame_id == Some(id) && d.code == code)
                    .count()
            };
            assert_eq!(count("MP4_ALAC_MAX_FRAME_BYTES"), 1);
            assert_eq!(count("MP4_SYNC_CONFLICT"), sync_conflicts);
        }
        assert!(s.track_capabilities(TRACK).unwrap().preview_compatible);
    }

    #[test]
    fn missing_cookie_is_diagnostic_but_an_understated_byte_limit_keeps_the_packet() {
        let mut cookie = COOKIE;
        // Some muxers advertise a maximum a few bytes below the actual
        // length. The container sample still supplies the hard boundary.
        cookie[12..16].copy_from_slice(&16_u32.to_be_bytes());
        let bytes = audio_file(entry(&cookie, None), &[(FRAME, 1)], |_| {});
        let s = open(bytes.clone());
        let id = s.track_frames(TRACK)[1];
        assert!(!s.frame(id).unwrap().is_corrupted);
        assert!(s.track_capabilities(TRACK).unwrap().preview_compatible);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "MP4_ALAC_MAX_FRAME_BYTES" && d.frame_id == Some(id))
        );
        let raw = s.mp4_descriptions(TRACK)[0].record.as_ref().unwrap();
        let mut missing = bytes.to_vec();
        let kind = &mut missing[raw.start - 8..raw.start - 4];
        assert_eq!(kind, b"alac");
        kind.copy_from_slice(b"free");
        let m = open(missing.into());
        let desc = &m.mp4_descriptions(TRACK)[0];
        assert_eq!(desc.codec, ALAC);
        assert_eq!(desc.status, Mp4DescriptionStatus::Invalid);
        assert!(desc.alac_config().is_none());
        assert!(
            m.diagnostics.iter().any(
                |d| d.code == "MP4_INVALID_DESCRIPTION" && d.detail.contains("mp4.missing_box")
            ),
            "{:?}",
            m.diagnostics
        );
    }

    #[test]
    fn native_indices_follow_absolute_packet_boundaries_on_a_different_clock() {
        use media_core::sample::SampleClock;
        let samples = [(FRAME, 2), (FRAME, 2), (FRAME, 2), (FRAME, 2), (FRAME, 1)];
        let s = open(audio_file(entry(&COOKIE, None), &samples, |m| {
            m.tracks[0].mdia.mdhd.timescale = NonZeroU32::new(90_000).unwrap();
        }));
        let ids = s.track_frames(TRACK);
        assert_eq!(ids.len(), 6, "{:?}", s.diagnostics);
        let cfg = s.mp4_descriptions(TRACK)[0].alac_config().unwrap();
        let data = Bytes::from_static(FRAME);
        for i in 0..5 {
            let id = ids[i + 1];
            assert!(!s.frame(id).unwrap().is_corrupted, "{:?}", s.diagnostics);
            let record = s.mp4_record(id).unwrap();
            let (_, range) = cfg.packet(data.clone(), record.clock().unwrap()).unwrap();
            assert_eq!(range, i as u64..i as u64 + 1);
            assert_eq!(record.audible_samples(), Some(0..1));
        }
        let sample = |timebase, dts, duration| {
            cfg.packet(
                data.clone(),
                SampleClock {
                    timescale: NonZeroU32::new(timebase).unwrap(),
                    dts,
                    duration,
                    composition_offset: 0,
                },
            )
        };
        // Exact positions at double rate, an off-grid start and a bad duration.
        assert_eq!(sample(96_000, 18, 2).unwrap().1, 9..10);
        assert!(sample(96_000, 19, 2).unwrap_err().is_unsupported());
        assert!(!sample(96_000, 18, 3).unwrap_err().is_unsupported());
        assert!(sample(48_000, u64::MAX, 1).unwrap_err().is_unsupported());
        // A coarse timestamp alone cannot identify one of several native samples.
        assert!(sample(32_000, 0, 1).unwrap_err().is_unsupported());
        assert!(!sample(32_000, 0, 3).unwrap_err().is_unsupported());
    }

    #[test]
    fn unsupported_elements_and_bad_packets_have_different_diagnostics_and_keep_the_next_sample() {
        let samples = [
            (FRAME, 1),
            (&[0x40][..], 1),
            (&FRAME[..12], 1),
            (FRAME, 2),
            (FRAME, 1),
        ];
        let s = open(audio_file(entry(&COOKIE, None), &samples, |_| {}));
        let ids = s.track_frames(TRACK);
        assert_eq!(ids.len(), 6, "{:?}", s.diagnostics);
        for (i, damaged) in [(1, false), (2, false), (3, true), (4, true), (5, false)] {
            // Only the recognized, unsupported ALAC element blocks an attempt.
            // Corruption in the other samples is a decode finding.
            assert_eq!(
                analyzer_inputs::record_preview_compatible(&s, s.frame(ids[i]).unwrap()),
                i != 2,
                "sample {i}",
            );
            assert_eq!(
                s.frame(ids[i]).unwrap().is_corrupted,
                damaged,
                "{i}: {:?}",
                s.diagnostics
            );
        }
        for (i, code) in [
            (2, "MP4_UNSUPPORTED_ALAC_SAMPLE"),
            (3, "MP4_INVALID_SAMPLE"),
            (4, "MP4_INVALID_SAMPLE"),
        ] {
            assert!(
                s.diagnostics
                    .iter()
                    .any(|d| d.frame_id == Some(ids[i]) && d.code == code),
                "{:?}",
                s.diagnostics
            );
        }
        let caps = s.track_capabilities(TRACK).unwrap();
        assert!(!caps.preview_compatible);
        assert!(matches!(
            caps.reason,
            Some(TrackCapabilityReason::PreviewLimit(_))
        ));
        assert_eq!(s.mp4_record(ids[5]).unwrap().audible_samples(), Some(0..1));
    }
}

mod flac {
    use super::*;
    // FFmpeg, 65 stereo silent samples at 48 kHz. The FullBox prefix is not FLAC syntax.
    const METADATA: &[u8] = &[
        0x80, 0x00, 0x00, 0x22, 0x00, 0x41, 0x00, 0x41, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x0f, 0x0b,
        0xb8, 0x02, 0xf0, 0x00, 0x00, 0x00, 0x41, 0xbf, 0xd4, 0xf3, 0xf5, 0x18, 0xd7, 0x71, 0xed,
        0x1e, 0x16, 0x3a, 0x74, 0x36, 0x0c, 0x87, 0x82,
    ];
    const FRAME: &[u8] = &[
        0xff, 0xf8, 0x6a, 0x18, 0x00, 0x40, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xbf, 0x7c,
    ];
    // Same encoder, frame_size=65, a 144-sample stream with no seekback.
    const NEXT: &[u8] = &[
        0xff, 0xf8, 0x6a, 0x18, 1, 0x40, 0x57, 0, 0, 0, 0, 0, 0, 0xad, 0x4c,
    ];
    const SHORT: &[u8] = &[
        0xff, 0xf8, 0x6a, 0x18, 2, 0x0d, 0x8c, 0, 0, 0, 0, 0, 0, 0x20, 0xe9,
    ];
    const TRACK: TrackId = TrackId(0);

    fn entry(metadata: Bytes) -> SampleEntry {
        SampleEntry::Flac {
            audio: AudioSampleEntryHeader::new(2, 48000),
            dfla: mp4_formats::boxes::FlacSpecificBox::try_new(metadata).unwrap(),
            btrt: None,
            chnl: None,
        }
    }
    fn stream_info(total: u32) -> Vec<u8> {
        let mut data = METADATA.to_vec();
        data[18..22].copy_from_slice(&total.to_be_bytes());
        data[22..].fill(0);
        data
    }
    fn open(bytes: Bytes) -> analyzer_inputs::AnalysisSession {
        analyzer_inputs::Inputs::from_bytes("samples.mp4", bytes, None).unwrap()
    }
    fn file(
        metadata: Vec<u8>,
        samples: &[(&[u8], u32)],
        change: impl FnOnce(&mut MovieBox),
    ) -> Bytes {
        audio_file(entry(metadata.into()), samples, change)
    }
    fn fragmented(movie: &mut MovieBox) {
        movie.mvex = Some(MovieExtendsBox {
            mehd: None,
            trexs: vec![TrackExtendsBox {
                full_header: FullBoxHeader::new(0, 0),
                track_id: 1,
                default_sample_description_index: 1,
                default_sample_duration: 65,
                default_sample_size: 0,
                default_sample_flags: SampleFlags::default(),
            }],
            leva: None,
            treps: Vec::new(),
        });
    }

    #[test]
    fn fragments_never_inherit_a_flat_sample_tables_tail_proof() {
        for total in [0, 144] {
            let mut bytes = file(stream_info(total), &[(FRAME, 65)], |_| {}).to_vec();
            append_fragment(&mut bytes, 1, 65, NEXT, 65);
            append_fragment(&mut bytes, 1, 130, SHORT, 14);
            let s = open(bytes.into());
            let ids = s.track_frames(TRACK);
            assert_eq!(ids.len(), 4, "{:?}", s.diagnostics);
            let first = s.mp4_flac_sample(ids[1]).expect("flat prefix");
            assert_eq!(first.samples(), 0..65);
            assert_eq!(first.boundary(), codec_flac::FrameBoundary::Interior);
            assert_eq!(s.mp4_record(ids[1]).unwrap().audible_samples(), Some(0..65));
            assert_eq!(s.mp4_flac_sample(ids[2]).unwrap().samples(), 65..130);
            assert!(
                !s.frame(ids[3]).unwrap().is_corrupted,
                "{:?}",
                s.diagnostics
            );
            assert_eq!(
                s.mp4_flac_sample(ids[3]).map(|p| p.samples()),
                (total != 0).then_some(130..144)
            );
        }
    }

    #[test]
    fn fragments_of_a_later_initialization_do_not_invalidate_a_flat_end() {
        let mut data = file(
            stream_info(0),
            &[(FRAME, 65), (NEXT, 65), (SHORT, 14)],
            |_| {},
        )
        .to_vec();
        data.extend(audio_fragment(aac_entry(2, &[0x11, 0x90])));
        let s = open(data.into());
        let ids = s.track_frames(TRACK);
        let last = s.mp4_flac_sample(ids[3]).unwrap();
        assert_eq!(last.samples(), 130..144);
        assert_eq!(last.boundary(), codec_flac::FrameBoundary::Last);
        assert_eq!(s.indexed_samples(TrackId(1)), 1);
    }

    #[test]
    fn a_different_description_resets_native_numbering_and_the_return_binding() {
        let mut bytes = file(stream_info(0), &[(FRAME, 65)], |movie| {
            fragmented(movie);
            movie.tracks[0]
                .mdia
                .minf
                .stbl
                .stsd
                .entries
                .push(entry(stream_info(65).into()));
        })
        .to_vec();
        append_fragment(&mut bytes, 2, 65, FRAME, 65);
        append_fragment(&mut bytes, 1, 130, FRAME, 65);
        let s = open(bytes.into());
        let ids = s.track_frames(TRACK);
        assert_eq!(ids.len(), 6, "{:?}", s.diagnostics);
        for (i, slot) in [1, 2, 1].into_iter().enumerate() {
            let c = ids[2 * i];
            let id = ids[2 * i + 1];
            let record = s.mp4_record(id).unwrap();
            assert_eq!(record.config, Some(c));
            assert_eq!(record.source.description_index, slot);
            let native = s.mp4_flac_sample(id).unwrap();
            assert_eq!(native.samples(), 0..65);
            assert_eq!(
                native.boundary() == codec_flac::FrameBoundary::Last,
                slot == 2
            );
        }
    }

    fn packet(template: &[u8], update: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let mut p = template.to_vec();
        update(&mut p[..6]);
        p[6] = wire_codec::crc::crc8_07(0, &p[..6]);
        let n = p.len() - 2;
        let crc = wire_codec::crc::crc16_8005(0, &p[..n]);
        p[n..].copy_from_slice(&crc.to_be_bytes());
        p
    }

    #[test]
    fn unconfirmed_short_block_does_not_reset_native_numbering() {
        let short = packet(SHORT, |p| p[4] = 1);
        let jump = packet(FRAME, |p| p[4] = 2);
        for next in [FRAME, jump.as_slice()] {
            let s = open(file(
                stream_info(0),
                &[(FRAME, 65), (&short, 14), (next, 65)],
                fragmented,
            ));
            let ids = s.track_frames(TRACK);
            assert!(s.mp4_flac_sample(ids[1]).is_some());
            assert!(s.mp4_flac_sample(ids[2]).is_none());
            assert!(!s.frame(ids[2]).unwrap().is_corrupted);
            assert!(
                s.diagnostics
                    .iter()
                    .any(|d| d.code == "MP4_FLAC_BOUNDARY_UNKNOWN" && d.frame_id == Some(ids[2]))
            );
            assert!(s.frame(ids[3]).unwrap().is_corrupted);
            assert!(s.mp4_flac_sample(ids[3]).is_none());
            assert!(
                s.diagnostics
                    .iter()
                    .any(|d| d.code == "MP4_INVALID_SAMPLE" && d.frame_id == Some(ids[3]))
            );
        }
    }

    #[test]
    fn errors_after_a_short_block_do_not_start_a_new_numbering_epoch() {
        let short = packet(SHORT, |p| p[4] = 1);
        let mut broken = FRAME.to_vec();
        *broken.last_mut().unwrap() ^= 1;
        for total in [0, 79] {
            for first in [FRAME, broken.as_slice()] {
                let mut bytes = file(stream_info(total), &[(FRAME, 65), (&short, 14)], |m| {
                    fragmented(m);
                    m.tracks[0]
                        .mdia
                        .minf
                        .stbl
                        .stsd
                        .entries
                        .push(entry(stream_info(65).into()));
                })
                .to_vec();
                append_fragment(&mut bytes, 1, 79, first, 65);
                append_fragment(&mut bytes, 1, 144, FRAME, 65);
                // Only an actual configuration change can start this new run.
                append_fragment(&mut bytes, 2, 209, FRAME, 65);
                let s = open(bytes.into());
                let ids = s.track_frames(TRACK);
                assert_eq!(ids.len(), 7, "{:?}", s.diagnostics);
                assert_eq!(s.mp4_flac_sample(ids[2]).is_some(), total != 0);
                for id in [ids[3], ids[4]] {
                    assert!(
                        s.frame(id).unwrap().is_corrupted,
                        "frame {id:?}, total {total}"
                    );
                    assert!(s.mp4_flac_sample(id).is_none());
                    assert_eq!(s.mp4_record(id).unwrap().audible_samples(), Some(0..0));
                }
                assert_eq!(s.mp4_flac_sample(ids[6]).unwrap().samples(), 0..65);
            }
        }
    }

    #[test]
    fn variable_block_numbers_cannot_extend_a_short_tail_even_when_contiguous() {
        let mut metadata = stream_info(0);
        metadata[5] = 64; // variable block sizes 64..=65
        let short = packet(SHORT, |p| {
            p[1] = 0xf9;
            p[4] = 0;
        });
        let next = packet(FRAME, |p| {
            p[1] = 0xf9;
            p[4] = 14;
        });
        let later = packet(FRAME, |p| {
            p[1] = 0xf9;
            p[4] = 79;
        });
        let s = open(file(
            metadata,
            &[(&short, 14), (&next, 65), (&later, 65)],
            fragmented,
        ));
        let ids = s.track_frames(TRACK);
        assert!(!s.frame(ids[1]).unwrap().is_corrupted);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "MP4_FLAC_BOUNDARY_UNKNOWN" && d.frame_id == Some(ids[1]))
        );
        for id in [ids[2], ids[3]] {
            assert!(s.frame(id).unwrap().is_corrupted);
            assert!(s.mp4_flac_sample(id).is_none());
        }
    }

    #[test]
    fn streaming_without_mvex_cannot_assume_the_flat_table_ends_the_stream() {
        use analyzer_inputs::{
            ByteSource,
            ingest::{
                IngestDraft,
                mp4::{Mp4Stream, push_box},
            },
        };
        let mut metadata = stream_info(0);
        metadata[5] = 64; // variable block sizes 64..=65
        let short = packet(SHORT, |p| {
            p[1] = 0xf9;
            p[4] = 0;
        });
        let next = packet(FRAME, |p| {
            p[1] = 0xf9;
            p[4] = 14;
        });
        let mut bytes = file(metadata, &[(&short, 14)], |_| {}).to_vec();
        append_fragment(&mut bytes, 1, 14, &next, 65);
        let bytes = Bytes::from(bytes);
        let mut draft = IngestDraft::default();
        let mut input = Mp4Stream::default();
        let mut start = 0;
        for b in mp4_formats::header::parse_child_boxes(bytes.clone()).unwrap() {
            let end = start + b.header.total_size().unwrap() as usize;
            let p = push_box(&mut draft, *b.header.box_type.as_bytes(), start..end, 0);
            let source = ByteSource::from_bytes("capture", bytes.slice(..end));
            input
                .index_box(&mut draft, &source, p, None, &mut ())
                .unwrap();
            start = end;
        }
        assert_eq!(draft.frames.len(), 3);
        assert!(!draft.frames[1].is_corrupted);
        assert!(draft.frames[2].is_corrupted);
    }

    #[test]
    fn edit_trims_presentation_without_moving_native_sample_numbers() {
        use mp4_formats::boxes::{EditBox, EditListBox, EditListEntry};
        let edit = |m: &mut MovieBox| {
            m.mvhd.timescale = m.tracks[0].mdia.mdhd.timescale;
            m.tracks[0].edts = Some(EditBox {
                elst: Some(EditListBox {
                    full_header: FullBoxHeader::new(0, 0),
                    entries: vec![EditListEntry {
                        segment_duration: 99,
                        media_time: 11,
                        media_rate_integer: 1,
                        media_rate_fraction: 0,
                    }],
                }),
            });
        };
        let s = open(file(
            stream_info(144),
            &[(FRAME, 65), (NEXT, 65), (SHORT, 14)],
            edit,
        ));
        let ids = s.track_frames(TRACK);
        for (&id, (native, audible)) in
            ids.iter()
                .skip(1)
                .zip([(0..65, 11..65), (65..130, 0..45), (130..144, 0..0)])
        {
            assert_eq!(s.mp4_flac_sample(id).unwrap().samples(), native);
            assert_eq!(s.mp4_record(id).unwrap().audible_samples(), Some(audible));
        }
        assert_eq!(ids.len(), 4);
        let short = packet(SHORT, |p| p[4] = 1);
        let broken = open(file(
            stream_info(0),
            &[(FRAME, 65), (&short, 14), (NEXT, 65)],
            edit,
        ));
        assert!(
            broken
                .frame(broken.track_frames(TRACK)[2])
                .unwrap()
                .is_corrupted
        );
    }

    #[test]
    fn inherited_sample_rate_uses_native_precision_above_the_compatibility_field() {
        let sample = packet(FRAME, |p| p[2] = 0x60);
        for (rate, audio) in [
            (96000u32, AudioSampleEntryHeader::new(2, 48000)),
            (192000, AudioSampleEntryHeader::new(2, 48000)),
            (384000, AudioSampleEntryHeader::new(2, 48000)),
            (
                768000,
                AudioSampleEntryHeader::with_sampling_rate_box(2, 768000).unwrap(),
            ),
            (
                96001,
                AudioSampleEntryHeader::with_sampling_rate_box(2, 96001).unwrap(),
            ),
        ] {
            let mut metadata = stream_info(65);
            let rate_field = (rate << 4) | u32::from(metadata[16] & 0xf);
            metadata[14..17].copy_from_slice(&rate_field.to_be_bytes()[1..]);
            let s = open(file(metadata, &[(&sample, 65)], |m| {
                let mdia = &mut m.tracks[0].mdia;
                mdia.mdhd.timescale = NonZeroU32::new(rate).unwrap();
                let SampleEntry::Flac { audio: target, .. } = &mut mdia.minf.stbl.stsd.entries[0]
                else {
                    unreachable!()
                };
                *target = audio;
            }));
            assert_eq!(
                s.track(TRACK).unwrap().sample_rate,
                Some(rate),
                "{:?}",
                s.diagnostics
            );
            let caps = s.track_capabilities(TRACK).unwrap();
            assert_eq!(caps.preview_compatible, rate != 768_000);
            if rate == 768_000 {
                assert!(matches!(
                    caps.reason,
                    Some(TrackCapabilityReason::PreviewLimit(_))
                ));
            }
            let id = s.track_frames(TRACK)[1];
            assert_eq!(s.mp4_flac_sample(id).unwrap().samples(), 0..65);
            let stack = s.resolve_lineage(EntityAnchor::Frame(id));
            let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_none());
            assert!(view.tree.nodes.iter().any(|n| n.name() == "crc16"));
        }
    }

    #[test]
    fn frame_body_resolves_to_the_exact_indexed_unit() {
        let s = open(file(stream_info(65), &[(FRAME, 65)], |_| {}));
        let id = s.track_frames(TRACK)[1];
        let unit = s.sub_units_of(id)[0];
        for anchor in [EntityAnchor::Frame(id), EntityAnchor::SubUnit(unit.id)] {
            let stack = s.resolve_lineage(anchor);
            let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
            let region = view.region_for_unit(&s, unit.id).expect("FLAC body");
            assert_eq!(region.unit, unit.id);
            assert_eq!(view.tree.get(region.branch).unwrap().name(), "body");
        }
    }

    #[test]
    fn native_boundaries_require_positive_end_evidence() {
        let samples = [(FRAME, 65), (NEXT, 65), (SHORT, 14)];
        for data in [
            file(stream_info(0), &samples, |_| {}),
            file(stream_info(144), &samples, fragmented),
        ] {
            let s = open(data);
            assert_eq!(s.indexed_samples(TRACK), 3, "{:?}", s.diagnostics);
            for (&id, expected) in
                s.track_frames(TRACK)
                    .iter()
                    .skip(1)
                    .zip([0..65, 65..130, 130..144])
            {
                let native = s.mp4_flac_sample(id).unwrap();
                assert_eq!(native.samples(), expected);
                assert_eq!(
                    native.boundary() == codec_flac::FrameBoundary::Last,
                    expected.end == 144
                );
            }
        }
        let unknown = open(file(stream_info(0), &samples, fragmented));
        let last = unknown.track_frames(TRACK)[3];
        assert!(unknown.mp4_flac_sample(last).is_none());
        assert!(!unknown.frame(last).unwrap().is_corrupted);
        assert_eq!(
            unknown.mp4_record(last).unwrap().audible_samples(),
            Some(0..0)
        );
        assert!(
            unknown
                .diagnostics
                .iter()
                .any(|d| d.code == "MP4_FLAC_BOUNDARY_UNKNOWN" && d.frame_id == Some(last))
        );
        // The physical table is longer than the available mdat. The last
        // visible short block is not allowed to borrow the last-frame rule.
        let mut bytes = file(
            stream_info(0),
            &[(FRAME, 65), (NEXT, 65), (SHORT, 14), (FRAME, 65)],
            |_| {},
        )
        .to_vec();
        let offset = bytes.len() - 4 * FRAME.len() - 8;
        let end = bytes.len() - FRAME.len();
        bytes[offset..offset + 4].copy_from_slice(&((end - offset) as u32).to_be_bytes());
        bytes.truncate(end);
        let broken = open(bytes.into());
        let last = broken.track_frames(TRACK)[3];
        assert!(broken.frame(last).unwrap().is_corrupted);
        assert!(broken.mp4_flac_sample(last).is_none());
        assert!(
            broken
                .diagnostics
                .iter()
                .any(|d| d.code == "MP4_SAMPLE_RANGE")
        );
    }

    #[test]
    fn sample_faults_stay_local_and_do_not_conceal_sync_conflicts() {
        for data in [
            file(stream_info(0), &[(FRAME, 65), (NEXT, 64)], |_| {}),
            file(stream_info(0), &[(FRAME, 65), (FRAME, 65)], |_| {}),
            file(stream_info(145), &[(FRAME, 65), (NEXT, 65)], |_| {}),
            file(
                stream_info(0),
                &[(FRAME, 65), (&[NEXT, SHORT].concat(), 65)],
                |_| {},
            ),
        ] {
            let s = open(data);
            let ids = s.track_frames(TRACK);
            assert!(s.mp4_flac_sample(ids[1]).is_some());
            assert!(s.frame(ids[2]).unwrap().is_corrupted);
            assert!(s.mp4_flac_sample(ids[2]).is_none());
            assert!(
                s.diagnostics
                    .iter()
                    .any(|d| d.code == "MP4_INVALID_SAMPLE" && d.frame_id == Some(ids[2]))
            );
        }
        let s = open(file(stream_info(130), &[(FRAME, 65), (NEXT, 65)], |m| {
            m.tracks[0].mdia.minf.stbl.stss = Some(mp4_formats::boxes::SyncSampleBox {
                full_header: FullBoxHeader::new(0, 0),
                sample_numbers: vec![NonZeroU32::new(1).unwrap()],
            });
        }));
        let second = s.track_frames(TRACK)[2];
        assert_eq!(s.mp4_flac_sample(second).unwrap().samples(), 65..130);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "MP4_SYNC_CONFLICT" && d.frame_id == Some(second))
        );
    }

    #[test]
    fn configuration_distinguishes_unknown_speakers_from_bad_channel_counts() {
        for (mask, status) in [
            ("0x0000000c", Mp4DescriptionStatus::Supported),
            ("0x80000001", Mp4DescriptionStatus::Unsupported),
            ("0x00000007", Mp4DescriptionStatus::Invalid),
            ("0x00000001", Mp4DescriptionStatus::Supported),
        ] {
            let mut meta = stream_info(65);
            meta[0] = 0;
            let tag = format!("WAVEFORMATEXTENSIBLE_CHANNEL_MASK={mask}");
            let mut payload = b"\x01\0\0\0v\x01\0\0\0".to_vec();
            payload.extend((tag.len() as u32).to_le_bytes());
            payload.extend(tag.as_bytes());
            meta.extend([0x84, 0, 0, u8::try_from(payload.len()).unwrap()]);
            meta.extend(payload);
            let s = open(file(meta, &[(FRAME, 65)], |_| {}));
            let desc = &s.mp4_descriptions(TRACK)[0];
            assert_eq!(desc.status, status, "{:?}", s.diagnostics);
            if status == Mp4DescriptionStatus::Supported {
                use codec_flac::Speaker::{FrontCenter, FrontLeft, Lfe, Unassigned};
                let expected = if mask == "0x00000001" {
                    [FrontLeft, Unassigned]
                } else {
                    [FrontCenter, Lfe]
                };
                assert_eq!(desc.flac_config().unwrap().layout(), expected);
            } else {
                assert_eq!(s.indexed_samples(TRACK), 0);
                assert!(desc.flac_config().is_none());
            }
        }
    }

    #[test]
    fn preserves_native_metadata_and_isolates_invalid_descriptions() {
        let flac = entry(Bytes::from_static(METADATA));
        let audio = |id, entry, delta: u32, size| {
            make_track(
                TrackHeaderBox::default_audio(id, u64::from(delta)),
                HandlerType::Audio,
                "Audio",
                *b"und",
                48_000,
                u64::from(delta),
                single_stbl(entry, vec![size], delta, 0),
            )
        };
        let mut movie = MovieBox {
            mvhd: MovieHeaderBox::default(),
            tracks: vec![
                audio(1, flac, 65, FRAME.len() as u32),
                audio(2, aac_entry(2, &[0x11, 0x90]), 1024, 4),
            ],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let payload = [FRAME, &[0x21, 0x10, 0x04, 0x60]].concat();
        let offset = (build_mp4(&movie, &payload).len() - payload.len()) as u64;
        movie.tracks[0].mdia.minf.stbl.stco.offsets[0] = offset;
        movie.tracks[1].mdia.minf.stbl.stco.offsets[0] = offset + FRAME.len() as u64;
        let bytes = build_mp4(&movie, &payload);
        let open = |data| analyzer_inputs::Inputs::from_bytes("mixed.mp4", data, None).unwrap();
        let s = open(bytes.clone());
        let id = TrackId(0);
        let desc = &s.mp4_descriptions(id)[0];
        assert_eq!(desc.status, Mp4DescriptionStatus::Supported);
        let config = desc.flac_config().unwrap();
        assert_eq!(config.format().sample_rate().get(), 48000);
        assert_eq!(config.format().bits_per_sample(), 16);
        assert_eq!(
            config.layout(),
            [
                codec_flac::Speaker::FrontLeft,
                codec_flac::Speaker::FrontRight
            ]
        );
        let track = s.track(id).unwrap();
        assert_eq!((track.sample_rate, track.channels), (Some(48000), Some(2)));
        let caps = s.track_capabilities(id).unwrap();
        assert!(caps.indexed && caps.syntax_inspectable && caps.demux_supported);
        assert!(caps.preview_compatible);
        assert_eq!(caps.reason, None);
        let record = desc.record.clone().unwrap();
        assert_eq!(s.source.slice(record.clone()).unwrap(), METADATA);
        assert_eq!(s.indexed_samples(id), 1);
        assert_eq!(s.indexed_samples(TrackId(1)), 1);
        assert!(
            !s.diagnostics.iter().any(|d| matches!(
                d.code.as_str(),
                "MP4_UNSUPPORTED_DESCRIPTION" | "MP4_INVALID_DESCRIPTION" | "MP4_INVALID_SAMPLE"
            )),
            "{:?}",
            s.diagnostics
        );
        assert_eq!(s.track_frames(id).len(), 2);
        let declaration = s.frame(s.track_frames(id)[0]).unwrap();
        assert_eq!(declaration.kind, FrameKind::Config);
        assert_eq!(declaration.byte_range, record);
        assert!(s.mp4_flac_sample(declaration.id).is_none());
        let sample = s.frame(s.track_frames(id)[1]).unwrap();
        assert_eq!(sample.kind, FrameKind::Audio);
        let native = s.mp4_flac_sample(sample.id).unwrap();
        assert_eq!(native.samples(), 0..65);
        assert_eq!(native.boundary(), codec_flac::FrameBoundary::Last);
        let mp4 = s.mp4_record(sample.id).unwrap();
        assert_eq!(mp4.config, Some(declaration.id));
        assert_eq!(mp4.audible_samples(), Some(0..65));
        for (f, field) in [(declaration, "total_samples"), (sample, "crc16")] {
            let unit = s.sub_units_of(f.id)[0];
            assert_eq!(unit.byte_range, f.byte_range);
            for anchor in [EntityAnchor::Frame(f.id), EntityAnchor::SubUnit(unit.id)] {
                let stack = s.resolve_lineage(anchor);
                let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
                assert_eq!(view.error_message, None);
                assert!(
                    view.tree.nodes.iter().any(|n| n.name() == field),
                    "missing {field} in {:?}",
                    view.tree.nodes.iter().map(|n| n.name()).collect::<Vec<_>>()
                );
            }
        }
        assert!(!sample.is_corrupted);
        assert_eq!(s.source.slice(sample.payload_range.clone()).unwrap(), FRAME);

        let mut bad = bytes.to_vec();
        bad[record.start - 1] = 1; // nonzero dfLa flags
        let broken = open(bad.into());
        assert_eq!(
            broken.mp4_descriptions(id)[0].status,
            Mp4DescriptionStatus::Invalid
        );
        assert!(
            broken
                .diagnostics
                .iter()
                .any(|d| d.code == "MP4_INVALID_DESCRIPTION")
        );
        assert_eq!(broken.indexed_samples(TrackId(1)), 1);

        let mut future = bytes.to_vec();
        future[record.start - 4] = 1; // unimplemented FullBox version
        let future = open(future.into());
        assert_eq!(
            future.mp4_descriptions(id)[0].status,
            Mp4DescriptionStatus::Unsupported
        );
        assert!(
            future
                .diagnostics
                .iter()
                .any(|d| d.code == "MP4_UNSUPPORTED_DESCRIPTION")
        );
        assert_eq!(future.indexed_samples(TrackId(1)), 1);

        for offset in [
            record.start + 7,
            desc.range.start + 25,
            desc.range.start + 27,
            desc.range.start + 33,
        ] {
            let mut bad = bytes.to_vec();
            bad[offset] ^= 1;
            let bad = open(bad.into());
            assert_eq!(
                bad.mp4_descriptions(id)[0].status,
                Mp4DescriptionStatus::Invalid,
                "offset {offset}"
            );
            assert!(bad.mp4_descriptions(id)[0].flac_config().is_none());
            assert_eq!(bad.indexed_samples(TrackId(1)), 1);
        }

        let mut corrupt = bytes.to_vec();
        corrupt[sample.byte_range.end - 1] ^= 1;
        let corrupt = open(corrupt.into());
        assert_eq!(
            corrupt.mp4_descriptions(id)[0].status,
            Mp4DescriptionStatus::Supported
        );
        assert!(corrupt.frame(sample.id).unwrap().is_corrupted);
        assert_eq!(
            corrupt.mp4_record(sample.id).unwrap().audible_samples(),
            Some(0..0)
        );
        assert!(corrupt.mp4_flac_sample(sample.id).is_none());
        assert!(
            corrupt
                .diagnostics
                .iter()
                .any(|d| d.code == "MP4_INVALID_SAMPLE" && d.detail.contains("crc")),
            "{:?}",
            corrupt.diagnostics
        );
        assert_eq!(corrupt.indexed_samples(TrackId(1)), 1);
    }
}
#[test]
fn essential_sample_tables_do_not_feed_the_indexer_or_hide_an_alternate_track() {
    use mp4_formats::boxes::SampleGroupDescriptionBox;
    let payload = [0x21, 0x10, 0x04, 0x60];
    let mut movie = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: (1..=2)
            .map(|id| {
                make_track(
                    TrackHeaderBox::default_audio(id, 1024),
                    HandlerType::Audio,
                    "Audio",
                    *b"und",
                    48_000,
                    1024,
                    single_stbl(aac_entry(2, &[0x11, 0x90]), vec![4], 1024, 0),
                )
            })
            .collect(),
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let group = SampleGroupDescriptionBox::decode_exact(
        &b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd"[..],
    )
    .unwrap();
    movie.tracks[0].mdia.minf.stbl.sgpd.push(group);
    let offset = (build_mp4(&movie, &payload).len() - payload.len()) as u64;
    for track in &mut movie.tracks {
        track.mdia.minf.stbl.stco.offsets[0] = offset;
    }
    let session =
        analyzer_inputs::Inputs::from_bytes("mixed.mp4", build_mp4(&movie, &payload), None)
            .unwrap();
    assert_eq!(session.tracks.len(), 2);
    let blocked = session.tracks[0].container_info.as_ref().unwrap();
    assert_eq!(blocked.declared_sample_count, Some(1));
    assert!(blocked.capabilities.syntax_inspectable && blocked.stsd_byte_range.is_some());
    assert!(!blocked.capabilities.demux_supported && !blocked.capabilities.preview_compatible);
    assert!(session.track_frames(TrackId(0)).is_empty());
    assert_eq!(session.indexed_samples(TrackId(1)), 1);
}

#[test]
fn essential_groups_preserve_inventory_and_block_only_the_affected_initialization() {
    use mp4_formats::{
        boxes::{MovieFragmentBox, SampleGroupDescriptionBox},
        header::parse_child_boxes,
    };
    for entry in [
        aac_entry(2, &[0x11, 0x90]),
        eac3_entry(),
        aac_entry(2, USAC_SURROUND),
    ] {
        let audio = audio_fragment(entry);
        for location in [FourCC::MOOV, FourCC::MOOF] {
            let mut wire = Vec::new();
            for mut child in parse_child_boxes(Bytes::copy_from_slice(&audio)).unwrap() {
                if child.header.box_type == location {
                    let mut group = SampleGroupDescriptionBox::decode_exact(
                        &b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd"[..],
                    )
                    .unwrap();
                    if location == FourCC::MOOV {
                        let mut movie = MovieBox::decode_exact(child.payload).unwrap();
                        movie.tracks[0].mdia.minf.stbl.sgpd.push(group);
                        child.payload = movie.encode_to_bytes().unwrap();
                    } else {
                        group.default_sample_description_index = Some(0x10001);
                        let extra = encode_box(FourCC::SGPD, &group).unwrap().len() as i32;
                        let mut moof = MovieFragmentBox::decode_exact(child.payload).unwrap();
                        let traf = &mut moof.trafs[0];
                        traf.sgpd.push(group);
                        *traf.truns[0].data_offset.as_mut().unwrap() += extra;
                        child.payload = moof.encode_to_bytes().unwrap();
                    }
                }
                wire.extend(child.encode_to_bytes().unwrap());
            }
            wire.extend_from_slice(&audio);
            let session =
                analyzer_inputs::Inputs::from_bytes("essential.mp4", wire.into(), None).unwrap();
            assert_eq!(session.tracks.len(), 2);
            let blocked = session.tracks[0].container_info.as_ref().unwrap();
            assert_eq!(blocked.declared_sample_count, Some(1));
            assert!(blocked.stsd_byte_range.is_some() && blocked.capabilities.syntax_inspectable);
            assert!(
                !blocked.capabilities.demux_supported && !blocked.capabilities.preview_compatible
            );
            assert_eq!(
                blocked.capabilities.reason,
                Some(TrackCapabilityReason::UnsupportedEssentialGroup {
                    grouping_type: "esgh".into(),
                })
            );
            assert_eq!(session.indexed_samples(TrackId(0)), 0);
            assert_eq!(session.indexed_samples(TrackId(1)), 1);
            assert_eq!(
                session.tracks[0].source_track_id,
                session.tracks[1].source_track_id
            );
        }
    }
}

#[test]
fn orphan_moof_does_not_borrow_a_later_initialization() {
    use mp4_formats::header::parse_child_boxes;

    let mut bytes = Vec::new();
    for child in parse_child_boxes(audio_fragment(eac3_entry()).into()).unwrap() {
        if matches!(child.header.box_type, FourCC::MOOF | FourCC::MDAT) {
            bytes.extend_from_slice(&child.encode_to_bytes().unwrap());
        }
    }
    let orphan_len = bytes.len();
    bytes.extend(audio_fragment(aac_entry(2, &[0x11, 0x90])));
    let session = analyzer_inputs::Inputs::from_bytes("orphan.mp4", bytes.into(), None).unwrap();
    assert_eq!(session.tracks.len(), 1);
    let track = &session.tracks[0];
    let frames = session.track_frames(track.id);
    assert_eq!(frames.len(), 2, "one configuration and one AAC sample");
    assert!(session.frame(frames[1]).unwrap().payload_range.start >= orphan_len);
    assert_eq!(
        session.mp4_record(frames[1]).unwrap().init,
        track.init_packet.unwrap()
    );
    let orphan = &session.packets[0];
    assert_eq!(session.mp4_box_type(orphan.id), Some(*b"moof"));
    assert!(orphan.frame_id.is_none());
    assert!(
        session
            .diagnostics
            .iter()
            .any(|d| { d.code == "MP4_MISSING_INIT" && d.packet_id == Some(orphan.id) })
    );
}

#[test]
fn unsupported_initializations_do_not_discard_earlier_or_later_samples() {
    let aac = audio_fragment(aac_entry(2, &[0x11, 0x90]));
    let opaque = audio_fragment(opaque_entry());
    for order in [
        &[true, false][..],
        &[false, true],
        &[true, false, true],
        &[true, false, false, true],
    ] {
        let bytes = order
            .iter()
            .flat_map(|&supported| if supported { &aac } else { &opaque })
            .copied()
            .collect::<Vec<_>>();
        let session =
            analyzer_inputs::Inputs::from_bytes("recording.mp4", bytes.into(), None).unwrap();
        assert_eq!(session.tracks.len(), order.len());
        assert_eq!(
            session
                .diagnostics
                .iter()
                .filter(|d| d.code == "MP4_UNSUPPORTED_TRACKS")
                .count(),
            order.iter().filter(|&&supported| !supported).count()
        );
        for (i, &supported) in order.iter().enumerate() {
            let track = &session.tracks[i];
            let init = track.init_packet.unwrap();
            assert_eq!(
                track.container_info.as_ref().unwrap().declared_sample_count,
                Some(1)
            );
            assert_eq!(track.source_track_id, session.tracks[0].source_track_id);
            assert_eq!(session.mp4_box_type(init), Some(*b"moov"));
            if i > 0 {
                assert!(init.0 > session.tracks[i - 1].init_packet.unwrap().0);
            }
            assert_eq!(
                track.container_info.as_ref().unwrap().capabilities.indexed,
                supported
            );
            let frames = session.track_frames(track.id);
            if supported {
                assert_eq!(frames.len(), 2);
                assert_eq!(session.frame(frames[1]).unwrap().kind, FrameKind::Audio);
                assert_eq!(session.mp4_record(frames[1]).unwrap().init, init);
                let sample = session.frame(frames[1]).unwrap();
                let &[moof, mdat] = sample.packet_ids.as_slice() else {
                    panic!("expected both fragment and media origins");
                };
                assert_eq!(session.mp4_box_type(moof), Some(*b"moof"));
                assert_eq!(session.mp4_box_type(mdat), Some(*b"mdat"));
                assert!(init.0 < moof.0 && moof.0 < mdat.0);
                if let Some(next) = session.tracks.get(i + 1) {
                    assert!(mdat.0 < next.init_packet.unwrap().0);
                }
                assert_eq!(
                    &session.source.as_slice()[sample.payload_range.clone()],
                    &[0x21, 0x10, 0x04, 0x60]
                );
                assert!(sample.payload_range.start > session.packet(init).unwrap().byte_range.end);
            } else {
                assert_eq!(frames.len(), 1);
                let raw = session.frame(frames[0]).unwrap();
                assert_eq!(raw.kind, FrameKind::Unit);
                assert_eq!(session.mp4_record(raw.id).unwrap().init, init);
                assert_eq!(session.indexed_samples(track.id), 0);
                assert_eq!(
                    &session.source.as_slice()[raw.payload_range.clone()],
                    &[0x21, 0x10, 0x04, 0x60]
                );
                assert!(
                    session
                        .diagnostics
                        .iter()
                        .any(|d| d.code == "MP4_UNSUPPORTED_TRACKS" && d.packet_id == Some(init))
                );
            }
        }
    }
}

#[test]
fn external_or_invalid_data_references_never_claim_coincident_local_bytes() {
    use mp4_formats::boxes::{
        DataEntryAliasBox, DataEntryUrlBox, DataInformationBox, DataReferenceEntry,
    };

    // The local mdat deliberately contains bytes at both declared offsets.
    let payload = [0x21, 0x10, 0x04, 0x60];
    for index in [0, 2, 3, 4, 5] {
        let mut entry = aac_entry(2, &[0x11, 0x90]);
        let SampleEntry::Mp4a { audio, .. } = &mut entry else {
            unreachable!()
        };
        audio.data_reference_index = index;
        let mut refs = DataInformationBox::self_contained();
        refs.dref
            .entries
            .push(DataReferenceEntry::Url(DataEntryUrlBox {
                full_header: FullBoxHeader::new(0, 0),
                location: "other.m4a".into(),
            }));
        for flags in [0, 1] {
            refs.dref
                .entries
                .push(DataReferenceEntry::Alias(DataEntryAliasBox {
                    full_header: FullBoxHeader::new(0, flags),
                    record: Bytes::from_static(b"external"),
                }));
        }
        let mut movie = MovieBox {
            mvhd: MovieHeaderBox::default(),
            tracks: vec![
                make_track(
                    TrackHeaderBox::default_audio(1, 1024),
                    HandlerType::Audio,
                    "External",
                    *b"und",
                    48_000,
                    1024,
                    single_stbl(entry, vec![4], 1024, 0),
                ),
                make_track(
                    TrackHeaderBox::default_audio(2, 1024),
                    HandlerType::Audio,
                    "Local",
                    *b"und",
                    48_000,
                    1024,
                    single_stbl(aac_entry(2, &[0x11, 0x90]), vec![4], 1024, 0),
                ),
            ],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        movie.tracks[0].mdia.minf.dinf = Some(refs);
        let offset = (build_mp4(&movie, &payload).len() - payload.len()) as u64;
        for track in &mut movie.tracks {
            track.mdia.minf.stbl.stco.offsets[0] = offset;
        }
        let session =
            analyzer_inputs::Inputs::from_bytes("refs.mp4", build_mp4(&movie, &payload), None)
                .unwrap();
        let info = session.tracks[0].container_info.as_ref().unwrap();
        assert_eq!(info.declared_sample_count, Some(1));
        assert!(!info.capabilities.demux_supported);
        assert!(info.stsd_byte_range.is_some());
        assert!(session.track_frames(TrackId(0)).is_empty());
        assert_eq!(session.indexed_samples(TrackId(1)), 1);
        assert!(session.diagnostics.iter().any(
            |d| d.code == "MP4_NON_LOCAL_DATA" && d.packet_id == session.tracks[0].init_packet
        ));
    }
}

// 44.1 kHz 5.1 exhale ASC, kept separate from the mp4a v0 placeholders.
const USAC_SURROUND: &[u8] = &[
    0xf9, 0x48, 0x04, 0x26, 0x4c, 0xc0, 0x15, 0x5a, 0x14, 0x80, 0x08, 0x00, 0x29, 0x16, 0x11, 0x00,
    0x2e, 0x00, 0x00,
];

// Independent SCE, two CPEs and LFE. The final FAC flag ends at bit 160.
const USAC_SURROUND_FRAME: &[u8] = &[
    0x86, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

#[test]
fn usac_uses_its_own_config_and_preserves_raw_au_and_clock() {
    use analyzer_inputs::codecs::USAC;
    let raw = USAC_SURROUND_FRAME;
    let bytes = audio_file(
        aac_entry(2, USAC_SURROUND),
        &[(raw, 480), (raw, 960)],
        |_| {},
    );
    let s = analyzer_inputs::Inputs::from_bytes("usac.mp4", bytes, None).unwrap();
    let t = &s.tracks[0];
    assert_eq!(t.codec, USAC);
    assert_eq!(
        (t.sample_rate, t.channels, t.timescale),
        (Some(44_100), Some(6), 48_000)
    );
    assert_eq!(s.indexed_samples(t.id), 2);
    let caps = s.track_capabilities(t.id).unwrap();
    assert!(caps.indexed && caps.demux_supported && caps.syntax_inspectable);
    assert!(caps.preview_compatible);
    assert_eq!(caps.reason, None);
    let ids = s.track_frames(t.id);
    assert_eq!(ids.len(), 3);
    let config = s.frame(ids[0]).unwrap();
    let desc = s.mp4_description(ids[1]).unwrap();
    assert_eq!(desc.status, Mp4DescriptionStatus::Supported);
    assert_eq!(desc.codec, USAC);
    assert_eq!(desc.usac_config().unwrap().layout().channels(), 6);
    assert_eq!(desc.record.as_ref(), Some(&config.payload_range));
    let stack = s.resolve_lineage(EntityAnchor::TrackConfig(t.id));
    let node = stack.active_node().unwrap();
    let view = inspect_lineage_node(&s, node).unwrap();
    assert_eq!(node.frame_id, Some(config.id));
    assert_eq!(view.error_message, None);
    assert_eq!(&view.raw_bytes[..], USAC_SURROUND);
    assert!(
        view.tree
            .nodes
            .iter()
            .any(|n| n.name() == "usac_sampling_frequency_index")
    );
    for (&id, (dts, duration, samples)) in ids.iter().skip(1).zip([(0, 480, 441), (480, 960, 882)])
    {
        let f = s.frame(id).unwrap();
        assert_eq!(f.codec, USAC);
        assert_eq!(f.kind, FrameKind::Audio);
        assert!(!f.is_corrupted);
        let m = s.mp4_record(id).unwrap();
        let clock = m.clock().unwrap();
        assert_eq!((clock.dts, clock.duration), (dts, duration));
        assert_eq!(m.audible_samples(), Some(0..samples));
        assert_eq!(m.config, Some(config.id));
        assert!(s.mp4_config(id).is_none());
        assert_eq!(&s.source.as_slice()[f.payload_range.clone()], raw);
        let props = s.audio_properties(id).unwrap();
        assert_eq!((props.sample_rate, props.channels), (Some(44_100), Some(6)));
        assert_eq!(f.sub_units.len(), 1);
        let unit = s.sub_unit(f.sub_units[0]).unwrap();
        assert_eq!(unit.byte_range, f.payload_range);
        assert_eq!(unit.kind, analyzer_inputs::units::USAC_FRAME);
        assert_eq!(unit.inspect_target, analyzer_inputs::targets::USAC_FRAME);
        for anchor in [EntityAnchor::SubUnit(unit.id), EntityAnchor::Frame(id)] {
            let stack = s.resolve_lineage(anchor);
            let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(view.raw_bytes.as_ref(), raw);
            let mode = view.tree.find_by_path("core.channel[0].core_mode").unwrap();
            assert_eq!(mode.span.start.to_wire_bits(), 2);
            assert_eq!(mode.value_info().unwrap().label, "FD");
            let gain = view
                .tree
                .find_by_path("core.fd_channel_stream.global_gain")
                .unwrap();
            assert_eq!(gain.span.start.to_wire_bits(), 4);
            assert_eq!(gain.span.end.to_wire_bits(), 12);
            for (idx, start, end) in [(1, 2, 30), (2, 30, 86), (3, 86, 142), (4, 142, 160)] {
                let core = view
                    .tree
                    .find_by_path(&format!("element[{idx}].core"))
                    .unwrap();
                assert_eq!(core.span.start.to_wire_bits(), start);
                assert_eq!(core.span.end.to_wire_bits(), end);
            }
            assert!(view.tree.find_by_path("coded_data").is_none());
            assert!(view.tree.find_by_path("byte_alignment").is_none());
        }
        assert!(analyzer_inputs::record_preview_compatible(&s, f));
        assert!(!s.mp4_usac_pre_roll(id));
    }
}

#[test]
fn usac_pre_roll_has_the_same_bit_provenance_in_unit_sample_and_mdat() {
    use analyzer_inputs::inspect::Expansion;
    use wire_codec::{BitHit, BitPos};
    // The 23-byte 5.1 child at bit 35 begins with TCX. Both it and
    // the enclosing frame include two pairs of FD channels and an LFE.
    let raw = &[
        0xc3, 0x40, 0x20, 0x02, 0xf4, 0x65, 0, 0x03, 0, 0xfd, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0x03, 0x20, 0, 0x04, 0x12, 0x78, 0xdb, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0,
    ];
    let bytes = audio_file(
        aac_entry(2, USAC_SURROUND),
        &[(raw, 1024), (raw, 1024)],
        |_| {},
    );
    let s = analyzer_inputs::Inputs::from_bytes("roll.m4a", bytes, None).unwrap();
    let ids = s.track_frames(TrackId(0));
    // Embedded access units do not add media records or move the clock.
    assert_eq!(ids.len(), 3);
    let f = s.frame(ids[2]).unwrap();
    assert_eq!(s.mp4_record(f.id).unwrap().clock().unwrap().dts, 1024);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(
        matches!(&caps.reason, Some(TrackCapabilityReason::PreviewLimit(limit))
        if limit.kind().as_str() == "unsupported_usac_sample")
    );
    assert!(!analyzer_inputs::record_preview_compatible(&s, f));
    assert!(!s.mp4_usac_pre_roll(f.id));
    let container = s.queries().container().unwrap();
    assert_eq!(container.missing_audio_samples(f.id, 48_000), Some(0..1024));
    assert_eq!(
        s.diagnostics
            .iter()
            .filter(|d| d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
            .count(),
        2
    );
    for anchor in [
        EntityAnchor::SubUnit(f.sub_units[0]),
        EntityAnchor::Frame(f.id),
        EntityAnchor::Packet(f.packet_ids[0]),
    ] {
        let stack = s.resolve_lineage(anchor);
        let mut view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        let start = if matches!(anchor, EntityAnchor::Packet(_)) {
            let sample = view
                .tree
                .nodes
                .iter()
                .find(|n| view.sample_at(n.id) == Some(f.id))
                .unwrap()
                .id;
            let range = view.tree.get(sample).unwrap().span.byte_range();
            assert_eq!(&view.raw_bytes[range.clone()], raw);
            assert!(view.expand(&s, Expansion::Node(sample)).unwrap());
            range.start * 8
        } else {
            0
        };
        let modes: Vec<_> = view
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "core_mode")
            .collect();
        assert_eq!(modes.len(), 10);
        let sign = view
            .tree
            .find_by_path("arith_data[0].coefficient[0].s")
            .unwrap();
        let flag = view
            .tree
            .find_by_path("bits.element[1].core.fd_channel_stream.fac_data_present")
            .unwrap();
        let fac = BitPos::from_total_bits(0, start + 272);
        assert_eq!(flag.span.start, fac);
        assert_eq!(view.tree.node_at_bit(fac), BitHit::Node(flag.id));
        let first = BitPos::from_total_bits(0, start + 269);
        assert_eq!(sign.span.start, first);
        assert_eq!(view.tree.node_at_bit(first), BitHit::Node(sign.id));
        for (n, bit) in modes
            .iter()
            .zip([37, 82, 83, 138, 139, 219, 273, 274, 329, 330])
        {
            let pos = BitPos::from_total_bits(0, start + bit);
            assert_eq!(n.span.start, pos);
            assert_eq!(view.tree.node_at_bit(pos), BitHit::Node(n.id));
        }
    }
}

#[test]
fn usac_index_uses_continuous_entropy_but_discards_it_on_failure() {
    let first = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c][..];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x70][..];
    // The extra octet is only recognizable after decoding the spectrum.
    let trailing = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0][..];
    let bytes = audio_file(
        aac_entry(1, &[0xf9, 0x46, 0x23, 0x21, 0, 0]),
        &[
            (first, 1024),
            (trailing, 1024),
            (trailing, 1024),
            (first, 1024),
            (next, 1024),
        ],
        |_| {},
    );
    let s = analyzer_inputs::Inputs::from_bytes("entropy.m4a", bytes, None).unwrap();
    let damaged: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.is_corrupted)
        .map(|f| f.id)
        .collect();
    assert_eq!(damaged, [FrameId(2)]);
    assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
}

#[test]
fn a_cold_dependent_usac_sample_retains_its_clock_and_undecoded_spectrum() {
    let raw = &[0x06, 0x40, 0x00, 0x0b, 0xe8, 0xb8];
    let bytes = audio_file(aac_entry(2, USAC_SURROUND), &[(raw, 1024)], |_| {});
    let session = analyzer_inputs::Inputs::from_bytes("dependent.m4a", bytes, None).unwrap();
    let ids = session.track_frames(TrackId(0));
    assert_eq!(ids.len(), 2);
    let f = session.frame(ids[1]).unwrap();
    assert_eq!(f.kind, FrameKind::Audio);
    assert!(!f.is_corrupted);
    assert_eq!(
        session.mp4_record(f.id).unwrap().clock().unwrap().duration,
        1024
    );
    for anchor in [
        EntityAnchor::SubUnit(f.sub_units[0]),
        EntityAnchor::Frame(f.id),
    ] {
        let stack = session.resolve_lineage(anchor);
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        assert_eq!(view.raw_bytes.as_ref(), raw);
        let missing = view.tree.find_by_path("previous_window_missing").unwrap();
        assert_eq!(missing.value, wire_codec::SyntaxValue::Bool(true));
        assert!(view.tree.find_by_path("arith_data[0]").is_none());
        let tail = view.tree.find_by_path("coded_data").unwrap();
        assert_eq!(tail.span.start.to_wire_bits(), 30);
        assert_eq!(tail.span.end.to_wire_bits(), 48);
    }
}

#[test]
fn usac_syntax_history_ends_at_duplicate_and_backwards_fragment_clocks() {
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0xab, 0x20];
    let header = &[0, 0, 3, 0x90, 0x53, 0xf9, 0x6c, 0, 0, 0, 0][..];
    let reuse = &[0, 0, 2, 0x11, 0x80, 4, 0][..];
    for (dts, invalid) in [(0, false), (2048, false), (4096, true)] {
        let mut bytes = audio_file(aac_entry(1, asc), &[(header, 2048)], |_| {}).to_vec();
        append_fragment(&mut bytes, 1, 2048, header, 2048);
        append_fragment(&mut bytes, 1, dts, reuse, 2048);
        let s = analyzer_inputs::Inputs::from_bytes("reset.m4a", bytes.into(), None).unwrap();
        let ids = s.track_frames(TrackId(0));
        assert_eq!(ids.len(), 4, "{:?}", s.diagnostics);
        assert_eq!(s.mp4_record(ids[3]).unwrap().clock().unwrap().dts, dts);
        assert_eq!(
            s.frame(ids[3]).unwrap().is_corrupted,
            invalid,
            "{dts} {:?}",
            s.diagnostics
        );
        assert_eq!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "MP4_INVALID_SAMPLE" && d.frame_id == Some(ids[3])),
            invalid
        );
    }
}

#[test]
fn usac_index_checks_pvc_reuse_only_across_contiguous_sbr_frames() {
    // A non-PVC envelope makes PVC ID reuse invalid. Without the previous
    // header, the payload must stop before that field and remain available.
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0xab, 0x20];
    let header = &[0, 0, 3, 0x90, 0x53, 0xf9, 0x6c, 0, 0, 0, 0][..];
    let reuse = &[0, 0, 2, 0x11, 0x80, 4, 0][..];
    let bytes = audio_file(
        aac_entry(1, asc),
        &[
            (header, 2048),
            (reuse, 2048),
            (reuse, 2048),
            (header, 2048),
            (reuse, 2048),
        ],
        |_| {},
    );
    let s = analyzer_inputs::Inputs::from_bytes("pvc.m4a", bytes, None).unwrap();
    let damaged: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.is_corrupted)
        .map(|f| f.id)
        .collect();
    assert_eq!(damaged, [FrameId(2), FrameId(5)]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(!caps.preview_compatible && caps.syntax_inspectable);
    assert_eq!(
        s.diagnostics
            .iter()
            .filter(|d| d.code == "MP4_INVALID_SAMPLE")
            .count(),
        2
    );
    assert_eq!(s.mp4_record(FrameId(3)).unwrap().clock().unwrap().dts, 4096);
}

#[test]
fn usac_sbr_ratios_use_the_output_clock_for_playback_and_indexing() {
    let asc = &[0xf9, 0x46, 0x23, 0x41, 0, 0x0b, 0x20];
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
    ];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0];
    let quad = &[0xf9, 0x46, 0x23, 0x81, 0, 0x0b, 0x20];
    let quad_first = &[
        0x80, 0, 0x04, 0x10, 0, 0x28, 0x8e, 0x80, 0x2e, 0xca, 0x40, 0x08,
    ];
    let quad_next = &[0, 0, 0, 0x18, 0, 0, 0, 0, 0, 0];
    // Round each absolute edge once at 48 kHz. The second interval can
    // be a microsecond shorter (8:3) or longer (4:1) than the first.
    // The standalone duration estimate instead rounds up each packet.
    for (config, start, reuse, samples, duration_us, intervals) in [
        (asc, &first[..], &next[..], 2048, 42_667, [42_667, 42_666]),
        (
            quad,
            &quad_first[..],
            &quad_next[..],
            4096,
            85_334,
            [85_333, 85_334],
        ),
    ] {
        let bytes = audio_file(
            aac_entry(1, config),
            &[(start, samples), (reuse, samples)],
            |_| {},
        );
        let s = analyzer_inputs::Inputs::from_bytes("usac.m4a", bytes, None).unwrap();
        let caps = s.track_capabilities(TrackId(0)).unwrap();
        assert!(caps.preview_compatible && caps.syntax_inspectable);
        let ids = s.track_frames(TrackId(0));
        let container = s.queries().container().unwrap();
        assert_eq!(
            s.mp4_record(ids[2]).unwrap().clock().unwrap().dts,
            u64::from(samples)
        );
        for (id, ticks) in [ids[1], ids[2]].into_iter().zip(intervals) {
            assert!(analyzer_inputs::record_preview_compatible(
                &s,
                s.frame(id).unwrap()
            ));
            assert_eq!(
                container.audible_samples(id, 48_000),
                Some(0..samples as usize)
            );
            assert_eq!(s.mp4_record(id).unwrap().duration_us(), Some(duration_us));
            assert_eq!(container.audible_samples(id, 1_000_000), Some(0..ticks));
        }
    }
}

#[test]
fn usac_sbr_payload_keeps_sample_offsets_and_isolates_a_bad_pvc_mode() {
    use wire_codec::{BitHit, BitPos, NodeStatus};
    // A 48 kHz mono, 2:1 SBR ASC and a zero-band FD core followed by
    // a libxaac PVC mode 2 payload. Its in-band header ends at bit 45.
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0x00, 0xbb, 0x60];
    let raw = [
        0x80, 0x00, 0x04, 0x13, 0x6e, 0x71, 0x48, 0x00, 0x90, 0xdd, 0xae, 0x00,
    ];
    let mut invalid = raw;
    invalid[3] = 0x1b; // Reserved mode 3 at bits 27..29.
    let bytes = audio_file(aac_entry(1, asc), &[(&invalid, 2048), (&raw, 2048)], |_| {});
    let s = analyzer_inputs::Inputs::from_bytes("esbr.m4a", bytes, None).unwrap();
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(!caps.preview_compatible && caps.syntax_inspectable);
    assert!(
        matches!(&caps.reason, Some(TrackCapabilityReason::PreviewLimit(limit))
        if limit.kind().as_str() == "unsupported_usac_sample")
    );
    // The good sample selects harmonic transposition as well as PVC.
    // The malformed mode remains a syntax failure, not a second tool event.
    assert_eq!(
        s.diagnostics
            .iter()
            .filter(|d| d.code == "MP4_UNSUPPORTED_USAC_SAMPLE")
            .count(),
        1
    );
    let ids = s.track_frames(TrackId(0));
    let damaged = s.frame(ids[1]).unwrap();
    assert!(damaged.is_corrupted);
    let stack = s.resolve_lineage(EntityAnchor::Frame(damaged.id));
    let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let bad = view.tree.find_by_path("sbr_info.bs_pvc_mode").unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(view.tree.diagnostics[0].node_id, bad.id);
    let good = s.frame(ids[2]).unwrap();
    assert!(!good.is_corrupted);
    assert_eq!(s.mp4_record(good.id).unwrap().clock().unwrap().dts, 2048);
    for anchor in [
        EntityAnchor::SubUnit(good.sub_units[0]),
        EntityAnchor::Frame(good.id),
    ] {
        let stack = s.resolve_lineage(anchor);
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        assert_eq!(view.raw_bytes.as_ref(), &raw);
        for (field, start, end) in [
            ("sbr_info.bs_pvc_mode", 27, 29),
            ("sbr_header.bs_start_freq", 30, 34),
            ("patching[0].sbr_pitch_in_bins", 48, 55),
            ("sbr_grid[0].bs_noise_position", 55, 59),
            ("sbr_grid[0].bs_var_len_hf", 59, 60),
            ("sbr_invf[0].band[0].bs_invf_mode", 60, 62),
            ("sbr_invf[0].band[1].bs_invf_mode", 62, 64),
            ("pvc_envelope[0].divMode", 64, 67),
            ("pvc_envelope[0].nsMode", 67, 68),
            ("pvc_envelope[0].segment[0].pvcID", 68, 75),
            ("pvc_envelope[0].segment[1].grid_info", 75, 76),
            ("pvc_envelope[0].segment[1].pvcID", 76, 83),
            (
                "sbr_noise[0].noise[0].band[0].bs_noise_start_value_level",
                83,
                88,
            ),
            ("sbr_noise[0].noise[0].band[1].bs_codeword", 88, 89),
            ("sbr_sinusoidal_coding[0].bs_add_harmonic_flag", 89, 90),
            ("byte_alignment", 90, 96),
        ] {
            let n = view.tree.find_by_path(field).unwrap();
            let pos = BitPos::from_total_bits(0, start);
            assert_eq!(n.span.start, pos);
            assert_eq!(n.span.end, BitPos::from_total_bits(0, end));
            assert_eq!(view.tree.node_at_bit(pos), BitHit::Node(n.id));
        }
    }
}

#[test]
fn a_truncated_usac_extension_does_not_poison_the_next_sample() {
    let bytes = audio_file(
        aac_entry(2, USAC_SURROUND),
        &[(&[0xc0], 480), (USAC_SURROUND_FRAME, 960)],
        |_| {},
    );
    let s = analyzer_inputs::Inputs::from_bytes("damaged.m4a", bytes, None).unwrap();
    let ids = s.track_frames(TrackId(0));
    let damaged = s.frame(ids[1]).unwrap();
    assert!(damaged.is_corrupted);
    let record = s.mp4_record(damaged.id).unwrap();
    assert_eq!(
        record.audio_samples,
        analyzer_inputs::ingest::mp4::Mp4AudioSamples::Unavailable
    );
    assert_eq!(record.audible_samples(), Some(0..0));
    let container = s.queries().container().unwrap();
    assert_eq!(container.audible_samples(damaged.id, 0), None);
    assert_eq!(container.missing_audio_samples(damaged.id, 0), None);
    for (rate, duration) in [(44_100, 441), (48_000, 480), (1_000_000, 10_000)] {
        assert_eq!(
            container.audible_samples(damaged.id, rate),
            Some(0..0),
            "at {rate} Hz"
        );
        assert_eq!(
            container.missing_audio_samples(damaged.id, rate),
            Some(0..duration)
        );
    }
    assert!(s.diagnostics.iter().any(|d| d.code == "MP4_INVALID_SAMPLE"));
    let good = s.frame(ids[2]).unwrap();
    assert!(!good.is_corrupted);
    assert_eq!(s.mp4_record(good.id).unwrap().clock().unwrap().dts, 480);
    assert_eq!(container.audible_samples(good.id, 48_000), Some(0..960));
    assert_eq!(container.missing_audio_samples(good.id, 48_000), None);
    assert_eq!(
        s.mp4_record(good.id).unwrap().audible_samples(),
        Some(0..882)
    );
    for anchor in [
        EntityAnchor::SubUnit(damaged.sub_units[0]),
        EntityAnchor::Frame(damaged.id),
    ] {
        let stack = s.resolve_lineage(anchor);
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert!(view.error_message.is_some());
        let n = view
            .tree
            .find_by_path("usac_ext_element_payload_length")
            .unwrap();
        assert_eq!(n.status, wire_codec::NodeStatus::Truncated);
        assert_eq!(n.span.end.to_wire_bits(), 8);
    }
}

// Dependent frame without pre-roll. The first core channel is LPD with
// a cold TCX in both the SCE and the stereo CPE descriptions.
const USAC_SWITCH_PACKET: &[u8; 4] = &[0x20, 0x30, 0x00, 0x00];

fn switching_audio_file(
    (first, a): (SampleEntry, &[u8; 4]),
    (second, b): (SampleEntry, &[u8; 4]),
) -> Bytes {
    audio_file(first, &[(a, 1024), (b, 1024), (a, 1024)], |movie| {
        let stbl = &mut movie.tracks[0].mdia.minf.stbl;
        stbl.stsd.entries.push(second);
        stbl.stsc.entries = [1, 2, 1]
            .into_iter()
            .enumerate()
            .map(|(i, slot)| StscEntry {
                first_chunk: NonZeroU32::new(i as u32 + 1).unwrap(),
                samples_per_chunk: 1,
                sample_description_index: NonZeroU32::new(slot).unwrap(),
            })
            .collect();
        stbl.stco.offsets = vec![0, 4, 8];
    })
}

#[test]
fn usac_inspection_uses_each_sample_description_even_on_cold_reverse_lookup() {
    // The same bytes select one core channel in a 5.1 SCE and two in a stereo CPE.
    let stereo = aac_entry(
        2,
        &[
            0xf9, 0x46, 0x43, 0x22, 0x1c, 0xc0, 0x58, 0x52, 0x00, 0x20, 0x00, 0xa4, 0x58, 0x44,
            0x00, 0xb8, 0x00,
        ],
    );
    let bytes = switching_audio_file(
        (aac_entry(2, USAC_SURROUND), USAC_SWITCH_PACKET),
        (stereo, USAC_SWITCH_PACKET),
    );
    let s = analyzer_inputs::Inputs::from_bytes("switched.m4a", bytes, None).unwrap();
    let ids: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 3);
    for (id, channels, pair) in [(ids[2], 6, false), (ids[1], 2, true), (ids[0], 6, false)] {
        let f = s.frame(id).unwrap();
        assert!(!f.is_corrupted);
        assert_eq!(s.audio_properties(id).unwrap().channels, Some(channels));
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(f.sub_units[0]));
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        let mode = view.tree.find_by_path("core.channel[0].core_mode").unwrap();
        assert_eq!(mode.span.start.to_wire_bits(), 2);
        assert_eq!(mode.value_info().unwrap().label, "LPD");
        let lpd = view
            .tree
            .find_by_path("core.lpd_channel_stream.lpd_mode")
            .unwrap();
        let start = if pair { 7 } else { 6 };
        assert_eq!(lpd.span.start.to_wire_bits(), start);
        assert_eq!(lpd.span.end.to_wire_bits(), start + 5);
        assert_eq!(
            view.tree.node_at_bit(lpd.span.start),
            wire_codec::BitHit::Node(lpd.id)
        );
        let right = view.tree.find_by_path("core.channel[1].core_mode");
        assert_eq!(
            right.map(|n| n.span.start.to_wire_bits()),
            pair.then_some(3)
        );
    }
}

#[test]
fn usac_and_aac_switches_keep_distinct_slot_bindings_and_preview_capabilities() {
    use analyzer_inputs::codecs::{AAC, USAC};
    for usac_first in [true, false] {
        let usac = (aac_entry(2, USAC_SURROUND), USAC_SWITCH_PACKET);
        let aac = (aac_entry(2, &[0x11, 0x90]), &[0x21, 0x10, 0x04, 0x60]);
        let (first, second) = if usac_first { (usac, aac) } else { (aac, usac) };
        let bytes = switching_audio_file(first, second);
        let s = analyzer_inputs::Inputs::from_bytes("mixed.mp4", bytes, None).unwrap();
        let t = &s.tracks[0];
        assert_eq!(s.tracks.len(), 1);
        assert_eq!(s.indexed_samples(t.id), 3);
        assert_eq!(s.track_configs(t.id).len(), 3);
        assert!(!s.track_capabilities(t.id).unwrap().preview_compatible);
        let mut previous = None;
        for (i, f) in s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .enumerate()
        {
            assert!(!f.is_corrupted);
            let is_usac = usac_first == (i != 1);
            let expected = if is_usac { USAC } else { AAC };
            let m = s.mp4_record(f.id).unwrap();
            let config = s.frame(m.config.unwrap()).unwrap();
            assert_ne!(m.config, previous);
            previous = m.config;
            assert_eq!(m.source.description_index, [1, 2, 1][i]);
            assert_eq!(f.codec, expected);
            assert_eq!(config.codec, expected);
            assert_eq!(s.mp4_config(f.id).is_none(), is_usac);
            let asc = if is_usac {
                USAC_SURROUND
            } else {
                &[0x11, 0x90]
            };
            assert_eq!(&s.source.as_slice()[config.payload_range.clone()], asc);
            assert_eq!(
                s.mp4_description(f.id).unwrap().usac_config().is_some(),
                is_usac
            );
            assert_eq!(analyzer_inputs::record_preview_compatible(&s, f), !is_usac);
        }
    }
}

#[test]
fn usac_unknown_duration_keeps_the_open_end_in_every_output_clock() {
    let bytes = audio_file(
        aac_entry(2, USAC_SURROUND),
        &[(USAC_SURROUND_FRAME, 0)],
        |_| {},
    );
    let s = analyzer_inputs::Inputs::from_bytes("open.mp4", bytes, None).unwrap();
    let id = s.track_frames(TrackId(0))[1];
    let container = s.queries().container().unwrap();
    assert_eq!(container.audible_samples(id, 0), None);
    for rate in [22_050, 44_100, 48_000, 1_000_000] {
        assert_eq!(
            container.audible_samples(id, rate),
            Some(0..usize::MAX),
            "at {rate} Hz",
        );
    }
}

#[test]
fn usac_edits_use_original_ticks_when_the_output_clock_changes() {
    use mp4_formats::boxes::{EditBox, EditListBox, EditListEntry};
    let bytes = audio_file(
        aac_entry(2, USAC_SURROUND),
        &[(USAC_SURROUND_FRAME, 480); 2],
        |m| {
            m.mvhd.timescale = m.tracks[0].mdia.mdhd.timescale;
            m.tracks[0].edts = Some(EditBox {
                elst: Some(EditListBox {
                    full_header: FullBoxHeader::new(0, 0),
                    entries: vec![EditListEntry {
                        segment_duration: 600,
                        media_time: 7,
                        media_rate_integer: 1,
                        media_rate_fraction: 0,
                    }],
                }),
            });
        },
    );
    let s = analyzer_inputs::Inputs::from_bytes("edit.mp4", bytes, None).unwrap();
    let ids = s.track_frames(TrackId(0));
    let container = s.queries().container().unwrap();
    // 7 / 48,000 rounds to 6 samples at 44.1 kHz. Converting the rounded
    // value back to container ticks would move the trim by one sample.
    for (rate, first, last) in [
        (44_100, 6..441, 0..116),
        (48_000, 7..480, 0..127),
        (1_000_000, 146..10_000, 0..2646),
    ] {
        assert_eq!(container.audible_samples(ids[1], rate), Some(first));
        assert_eq!(container.audible_samples(ids[2], rate), Some(last));
    }
}

#[test]
fn encrypted_usac_keeps_the_original_description_private_to_the_adapter() {
    use mp4_adapter::{
        cenc::{CencKey, CencKeyRing, CencProtectionConfig},
        demux::{Mp4DemuxConfig, Mp4Demuxer},
        errors::Mp4AdapterError,
    };
    let key = CencKey::new([0x11; 16], [0x22; 16]);
    let protection = CencProtectionConfig::cenc(key.clone());
    let entry = aac_entry(2, USAC_SURROUND)
        .into_encrypted(FourCC::CENC, 0x0001_0000, protection.to_tenc(false))
        .unwrap();
    let bytes = audio_file(entry, &[(&[0x80], 1024)], |_| {});
    let s = analyzer_inputs::Inputs::from_bytes("protected.mp4", bytes.clone(), None).unwrap();
    let track = TrackId(0);
    let desc = &s.mp4_descriptions(track)[0];
    assert_eq!(desc.status, Mp4DescriptionStatus::Encrypted);
    assert!(desc.usac_config().is_none());
    assert_eq!(s.indexed_samples(track), 0);
    let config = Mp4DemuxConfig {
        audio_track_id: Some(1),
        cenc_keys: CencKeyRing::new().with_key(key),
        ..Default::default()
    };
    let err = Mp4Demuxer::open(std::io::Cursor::new(bytes), config)
        .err()
        .unwrap();
    use codec_aac::mpeg4_configuration::audio_specific_config::audio_object_type::AudioObjectType;
    assert!(matches!(err, Mp4AdapterError::DecodeTrack(_)));
    assert!(yams_diagnostics::typed_causes::<Mp4AdapterError>(&err).any(|e|
        matches!(e, Mp4AdapterError::UnsupportedAudioObjectType {aot} if *aot == u8::from(AudioObjectType::USAC))
    ));
}

#[test]
fn usac_partial_mapping_retains_config_without_assuming_stereo() {
    // FL and FR are mapped. The final SCE has no assigned output.
    let entry = aac_entry(2, &[0xf9, 0x46, 0x03, 0x20, 0x10, 0x02, 0x28, 0]);
    let bytes = audio_fragment(entry);
    let s = analyzer_inputs::Inputs::from_bytes("partial.mp4", bytes.into(), None).unwrap();
    assert_eq!(s.tracks[0].channels, None);
    assert_eq!(s.tracks[0].sample_rate, Some(48_000));
    let id = s.track_frames(TrackId(0))[1];
    let config = s.mp4_description(id).unwrap().usac_config().unwrap();
    assert_eq!(
        (config.layout().channels(), config.element_channels()),
        (2, 3)
    );
    assert_eq!(s.audio_properties(id).unwrap().channels, None);
}

#[test]
fn usac_requires_a_complete_local_audio_description() {
    use Mp4DescriptionStatus::{Invalid, NonLocal, Unsupported};
    let entry = || aac_entry(2, USAC_SURROUND);
    let mut external = entry();
    let SampleEntry::Mp4a { audio, .. } = &mut external else {
        unreachable!()
    };
    audio.data_reference_index = 2;
    let mut mpeg2 = entry();
    let SampleEntry::Mp4a { esds, .. } = &mut mpeg2 else {
        unreachable!()
    };
    esds.es_descriptor
        .decoder_config
        .as_mut()
        .unwrap()
        .object_type_indication = ObjectTypeIndication::Mpeg2AudioAacLc;
    for (entry, handler, expected) in [
        (external, HandlerType::Audio, NonLocal),
        (entry(), HandlerType::Video, Invalid),
        (
            aac_entry(2, &USAC_SURROUND[..3]),
            HandlerType::Audio,
            Invalid,
        ),
        (mpeg2, HandlerType::Audio, Unsupported),
    ] {
        let bytes = audio_file(entry, &[(&[0xe0], 1024)], |moov| {
            moov.tracks[0].mdia.hdlr.handler_type = handler;
        });
        let s = analyzer_inputs::Inputs::from_bytes("invalid.mp4", bytes, None).unwrap();
        let desc = &s.mp4_descriptions(TrackId(0))[0];
        assert_eq!(desc.status, expected);
        assert!(desc.usac_config().is_none());
        assert_eq!(s.indexed_samples(TrackId(0)), 0);
        assert!(s.track_configs(TrackId(0)).is_empty());
    }
}

#[test]
fn non_aac_audio_specific_config_is_never_indexed_as_aac() {
    let twin_vq = audio_fragment(aac_entry(2, &[0x39, 0x90]));
    let session = analyzer_inputs::Inputs::from_bytes("twin-vq.mp4", twin_vq.into(), None).unwrap();
    assert_eq!(session.tracks.len(), 1);
    assert!(matches!(session.tracks[0].codec, CodecKind::Unknown(_)));
    assert_eq!(session.frames.len(), 1);
    assert_eq!(session.frames[0].kind, FrameKind::Unit);
    assert_eq!(
        session.mp4_descriptions(TrackId(0))[0].status,
        Mp4DescriptionStatus::Unsupported
    );
    assert!(!session.frames[0].is_corrupted);
    assert_eq!(session.indexed_samples(TrackId(0)), 0);
    assert!(session.track_configs(TrackId(0)).is_empty());
}

#[test]
fn malformed_media_in_a_supported_period_still_fails() {
    let mut bytes = audio_fragment(eac3_entry());
    bytes.extend(audio_fragment(aac_entry(2, &[0x11, 0x90])));
    bytes.extend(encode_raw_box(FourCC::MOOF, &[]).unwrap());
    let err = analyzer_inputs::Inputs::from_bytes("broken.mp4", bytes.into(), None).unwrap_err();
    assert!(matches!(err, analyzer_inputs::AnalyzerError::Container(_)));
    assert!(matches!(
        yams_diagnostics::find_source::<mp4_adapter::errors::Mp4AdapterError>(&err),
        Some(mp4_adapter::errors::Mp4AdapterError::Format(_))
    ));
}

#[test]
fn unknown_handler_audio_only_unsupported_and_fragmented_init_preserve_tracks() {
    // 1. Unknown handler tracks (meta, sbtl, xxxx)
    let unknown_entry = |fourcc: [u8; 4]| SampleEntry::Unknown {
        format: FourCC::new(fourcc),
        data_reference_index: 1,
        // Opaque entries are written verbatim, including the data reference.
        payload: Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 1]),
    };
    let moov_unknown = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![
            make_track(
                TrackHeaderBox::default_audio(1, 0),
                HandlerType::Meta,
                "Metadata",
                *b"und",
                1000,
                0,
                single_stbl(unknown_entry(*b"mett"), Vec::new(), 0, 0),
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 0),
                HandlerType::Other(FourCC::new(*b"sbtl")),
                "Subtitles",
                *b"eng",
                1000,
                0,
                single_stbl(unknown_entry(*b"tx3g"), Vec::new(), 0, 0),
            ),
            make_track(
                TrackHeaderBox::default_audio(3, 0),
                HandlerType::Other(FourCC::new(*b"xxxx")),
                "Custom",
                *b"und",
                1000,
                0,
                single_stbl(unknown_entry(*b"cust"), Vec::new(), 0, 0),
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let unknown_session =
        analyzer_inputs::Inputs::from_bytes("unknown.mp4", build_mp4(&moov_unknown, &[]), None)
            .unwrap();
    assert_eq!(unknown_session.tracks.len(), 3);
    assert!(unknown_session.frames.is_empty());
    for (idx, handler) in ["meta", "sbtl", "xxxx"].into_iter().enumerate() {
        let track = &unknown_session.tracks[idx];
        assert_eq!(track.kind, TrackKind::Unknown);
        assert!(track.label.starts_with("Unknown track"), "{}", track.label);
        let info = track.container_info.as_ref().unwrap();
        assert_eq!(info.handler_fourcc, handler);
        assert_eq!(
            info.capabilities.reason,
            Some(TrackCapabilityReason::UnknownHandler {
                handler: handler.to_owned()
            })
        );
        let stack = unknown_session.resolve_lineage(EntityAnchor::TrackConfig(track.id));
        let view = inspect_lineage_node(&unknown_session, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
    }

    // 2. Audio-only unsupported movie
    let private_audio = [0x12u8, 0x34, 0x56, 0x78];
    let moov_audio_only = |off: u64| MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(48_000).unwrap(),
            duration: 1152,
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_audio(1, 1152),
            HandlerType::Audio,
            "Private audio only",
            *b"und",
            48_000,
            1152,
            single_stbl(
                private_audio_entry(),
                vec![private_audio.len() as u32],
                1152,
                off,
            ),
        )],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let dummy = build_mp4(&moov_audio_only(0), &private_audio);
    let mdat_base = (dummy.len() - private_audio.len()) as u64;
    let audio_session = analyzer_inputs::Inputs::from_bytes(
        "private_audio-only.mp4",
        build_mp4(&moov_audio_only(mdat_base), &private_audio),
        None,
    )
    .unwrap();
    assert_eq!(audio_session.tracks.len(), 1);
    assert_eq!(audio_session.frames.len(), 1);
    let raw = &audio_session.frames[0];
    assert_eq!(raw.kind, FrameKind::Unit);
    assert_eq!(
        &audio_session.source.as_slice()[raw.payload_range.clone()],
        private_audio.as_slice()
    );
    assert_eq!(audio_session.indexed_samples(TrackId(0)), 0);
    assert!(
        audio_session
            .diagnostics
            .iter()
            .any(|d| d.code == "MP4_UNSUPPORTED_TRACKS")
    );
    let stack = audio_session.resolve_lineage(EntityAnchor::TrackConfig(TrackId(0)));
    let view = inspect_lineage_node(&audio_session, stack.active_node().unwrap()).unwrap();
    assert_eq!(view.error_message, None);

    // 3. Fragmented initialization segment with no moof/mdat media yet
    let moov_init = MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(1000).unwrap(),
            duration: 0,
            next_track_id: 3,
            ..Default::default()
        },
        tracks: vec![
            make_track(
                TrackHeaderBox::default_video(1, 640, 360, 0),
                HandlerType::Video,
                "Video",
                *b"und",
                30_000,
                0,
                single_stbl(avc_entry(), Vec::new(), 0, 0),
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 0),
                HandlerType::Audio,
                "E-AC-3",
                *b"und",
                48_000,
                0,
                single_stbl(eac3_entry(), Vec::new(), 0, 0),
            ),
        ],
        mvex: Some(MovieExtendsBox {
            mehd: None,
            trexs: vec![
                TrackExtendsBox {
                    full_header: FullBoxHeader::new(0, 0),
                    track_id: 1,
                    default_sample_description_index: 1,
                    default_sample_duration: 1000,
                    default_sample_size: 0,
                    default_sample_flags: SampleFlags::default(),
                },
                TrackExtendsBox {
                    full_header: FullBoxHeader::new(0, 0),
                    track_id: 2,
                    default_sample_description_index: 1,
                    default_sample_duration: 1536,
                    default_sample_size: 0,
                    default_sample_flags: SampleFlags::default(),
                },
            ],
            leva: None,
            treps: Vec::new(),
        }),
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let init_session =
        analyzer_inputs::Inputs::from_bytes("init.mp4", build_mp4(&moov_init, &[]), None).unwrap();
    assert_eq!(init_session.tracks.len(), 2);
    let init_v = init_session.tracks[0].container_info.as_ref().unwrap();
    assert_eq!(init_v.declared_sample_count, Some(0));
    assert!(!init_v.capabilities.indexed);
    assert_eq!(
        init_v.capabilities.reason,
        Some(TrackCapabilityReason::NoMediaFragmentsYet)
    );
    let init_a = init_session.tracks[1].container_info.as_ref().unwrap();
    assert_eq!(init_a.declared_sample_count, Some(0));
    assert!(!init_a.capabilities.indexed);
    assert_eq!(
        init_a.capabilities.reason,
        Some(TrackCapabilityReason::NoMediaFragmentsYet)
    );
    assert!(init_a.capabilities.demux_supported);
    assert_eq!(init_session.tracks[1].codec, analyzer_inputs::codecs::EAC3);
    assert_eq!(
        (
            init_session.tracks[1].sample_rate,
            init_session.tracks[1].channels
        ),
        (Some(48000), Some(6))
    );
}

fn movie_with_large_first_track(second: SampleTableBox) -> MovieBox {
    // Even an stsz larger than the tree budget must leave the next track visible.
    const SAMPLES: u32 = wire_codec::SyntaxTree::MAX_NODES as u32 + 1;
    let big_stbl = SampleTableBox {
        stsd: SampleDescriptionBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![private_audio_entry()],
        },
        stts: TimeToSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![SttsEntry {
                sample_count: SAMPLES,
                sample_delta: 1152,
            }],
        },
        ctts: None,
        stsc: SampleToChunkBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        stsz: SampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            mode: SampleSizeMode::Variable(vec![4; SAMPLES as usize]),
        },
        stco: ChunkOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            offsets: Vec::new(),
        },
        stss: None,
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: None,
    };
    MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(48_000).unwrap(),
            duration: u64::from(SAMPLES) * 1152,
            next_track_id: 3,
            ..Default::default()
        },
        tracks: vec![
            make_track(
                TrackHeaderBox::default_audio(1, u64::from(SAMPLES) * 1152),
                HandlerType::Audio,
                "Private audio",
                *b"und",
                48_000,
                u64::from(SAMPLES) * 1152,
                big_stbl,
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 0),
                HandlerType::Audio,
                "Second audio",
                *b"eng",
                48_000,
                0,
                second,
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    }
}

#[test]
fn large_stsz_truncating_moov_syntax_tree_still_keeps_inventory_and_stsd_inspection() {
    let moov = movie_with_large_first_track(single_stbl(eac3_entry(), Vec::new(), 0, 0));
    let session =
        analyzer_inputs::Inputs::from_bytes("big.mp4", build_mp4(&moov, &[]), None).unwrap();
    assert_eq!(session.tracks.len(), 2);
    assert_eq!(
        session.tracks[0]
            .container_info
            .as_ref()
            .unwrap()
            .declared_sample_count,
        Some(wire_codec::SyntaxTree::MAX_NODES as u64 + 1)
    );
    assert_eq!(
        session.tracks[1]
            .container_info
            .as_ref()
            .unwrap()
            .sample_entry_fourcc
            .as_deref(),
        Some("ec-3")
    );

    let moov_pkt = session.tracks[0].init_packet.unwrap();
    let moov_stack = session.resolve_lineage(EntityAnchor::Packet(moov_pkt));
    let moov_view = inspect_lineage_node(&session, moov_stack.active_node().unwrap()).unwrap();
    let eac3_fourcc = SyntaxValue::UInt(u64::from(u32::from_be_bytes(*b"ec-3")));
    assert!(moov_view.tree.nodes.len() < 32 * 1024);
    assert!(!moov_view.tree.output_budget_exhausted);
    assert!(moov_view.tree.has_omitted_ranges());
    assert!(
        moov_view
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "box_type" && n.value == eac3_fourcc),
        "bounded stsz should keep Track 2 inspectable inside moov"
    );

    // Inspecting Track 2's stsd directly bypasses Track 1's giant stsz.
    let eac3_stack = session.resolve_lineage(EntityAnchor::TrackConfig(TrackId(1)));
    let eac3_view = inspect_lineage_node(&session, eac3_stack.active_node().unwrap()).unwrap();
    assert!(eac3_view.tree.nodes.len() < 32 * 1024);
    assert_eq!(eac3_view.error_message, None);
    assert!(
        eac3_view
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "box_type" && n.value == eac3_fourcc)
    );
}

#[test]
fn indexed_track_keeps_direct_box_layers_and_its_config_after_moov_truncation() {
    let asc = &[0x11, 0x90];
    let payload = [0x21, 0x10, 0x04, 0x60];
    let mut moov = movie_with_large_first_track(single_stbl(
        aac_entry(2, asc),
        vec![payload.len() as u32],
        1024,
        0,
    ));
    let offset = build_mp4(&moov, &payload).len() - payload.len();
    moov.tracks[1].mdia.minf.stbl.stco.offsets[0] = offset as u64;
    let bytes = build_mp4(&moov, &payload);
    let session = analyzer_inputs::Inputs::from_bytes("big-aac.mp4", bytes.clone(), None).unwrap();
    let track = &session.tracks[1];
    let info = track.container_info.as_ref().unwrap();
    assert!(info.capabilities.indexed);
    let stack = session.resolve_lineage(EntityAnchor::TrackConfig(track.id));
    let selected = stack.active_node().unwrap();
    assert_eq!(
        selected.target,
        analyzer_inputs::targets::AAC_AUDIO_SPECIFIC_CONFIG
    );
    assert_eq!(selected.frame_id, Some(session.track_configs(track.id)[0]));
    assert_eq!(&bytes[selected.byte_range.clone()], asc);
    let moov_view = inspect_lineage_node(&session, stack.slots[0].active_node().unwrap()).unwrap();
    assert!(moov_view.tree.nodes.len() < 32 * 1024);
    assert!(!moov_view.tree.output_budget_exhausted);
    assert!(moov_view.tree.has_omitted_ranges());
    for (index, badge, range) in [
        (1, "TRAK", &info.trak_byte_range),
        (2, "STSD", &info.stsd_byte_range),
    ] {
        let node = stack.slots[index].active_node().unwrap();
        assert_eq!(node.badge, badge);
        assert_eq!(node.packet_id, track.init_packet);
        assert_eq!(Some(&node.byte_range), range.as_ref());
        let view = inspect_lineage_node(&session, node).unwrap();
        assert_eq!(view.raw_bytes, bytes.slice(node.byte_range.clone()));
        assert_eq!(view.error_message, None);
        assert!(view.tree.nodes.iter().any(|n| n.name() == "object_type_indication"
            && n.value == SyntaxValue::UInt(0x40)));
    }
}

#[test]
fn many_free_boxes_before_a_track_preserve_its_inspectable_byte_ranges() {
    let trak = make_track(
        TrackHeaderBox::default_audio(1, 0),
        HandlerType::Audio,
        "E-AC-3",
        *b"eng",
        48_000,
        0,
        single_stbl(eac3_entry(), Vec::new(), 0, 0),
    );
    let mut payload = encode_box(FourCC::MVHD, &MovieHeaderBox::default())
        .unwrap()
        .to_vec();
    payload.extend_from_slice(&encode_raw_box(FourCC::FREE, &[]).unwrap().repeat(65_536));
    let trak_start = 8 + payload.len();
    payload.extend_from_slice(&encode_box(FourCC::TRAK, &trak).unwrap());
    let bytes = encode_raw_box(FourCC::MOOV, &payload).unwrap();
    let session = analyzer_inputs::Inputs::from_bytes("padding.mp4", bytes.clone(), None).unwrap();
    let info = session.tracks[0].container_info.as_ref().unwrap();
    assert!(info.capabilities.syntax_inspectable);
    assert_eq!(info.trak_byte_range, Some(trak_start..bytes.len()));
    let stack = session.resolve_lineage(EntityAnchor::TrackConfig(TrackId(0)));
    let node = stack.active_node().unwrap();
    assert_eq!(node.badge, "STSD");
    assert_eq!(Some(&node.byte_range), info.stsd_byte_range.as_ref());
    let view = inspect_lineage_node(&session, node).unwrap();
    assert_eq!(view.error_message, None);
    assert_eq!(
        view.raw_bytes,
        encode_box(FourCC::STSD, &trak.mdia.minf.stbl.stsd).unwrap()
    );
}

#[test]
fn hevc_preview_follows_the_slice_pps_instead_of_the_first_array_entry() {
    use analyzer_inputs::{DecoderParameters, Inputs};
    use codec_hevc::{
        hvcc::HevcDecoderConfigurationRecord,
        params::{HevcPps, HevcPpsId, HevcSps, HevcSpsId, HevcVps, HevcVpsId},
    };
    use mp4_formats::boxes::HevcSampleEntryKind;

    let movie = Inputs::from_bytes(
        "single.mp4",
        include_bytes!("../../decode/tests/nclx-hevc.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    let config = movie
        .source
        .slice_bytes(movie.frames[0].payload_range.clone())
        .unwrap();
    let payload = movie
        .source
        .slice(movie.frames[1].payload_range.clone())
        .unwrap();
    for internal in [false, true] {
        // The IDR selects PPS 0. Put an unrelated chain with the opposite
        // base-layer declaration in front of each array.
        let mut cfg = HevcDecoderConfigurationRecord::decode_exact(config.clone()).unwrap();
        if !internal {
            let mut vps = cfg.arrays[0].nalus[0].to_vec();
            vps[2] &= !8;
            cfg.arrays[0].nalus[0] = vps.into();
        }
        let vps = HevcVps {
            vps_id: HevcVpsId::try_new(1).unwrap(),
            base_layer_internal_flag: !internal,
            ..Default::default()
        };
        let side = NonZeroU32::new(64).unwrap();
        let sps = HevcSps {
            vps_id: vps.vps_id,
            sps_id: HevcSpsId::try_new(1).unwrap(),
            ..HevcSps::minimal_main(side, side, Default::default())
        };
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(1).unwrap(),
            sps_id: sps.sps_id,
            ..Default::default()
        };
        for (array, extra) in
            cfg.arrays
                .iter_mut()
                .zip([vps.to_nalu(), sps.to_nalu(), pps.to_nalu()])
        {
            array.nalus.insert(0, extra.encode_to_bytes().unwrap());
        }
        let entry = SampleEntry::Hevc {
            kind: HevcSampleEntryKind::Hvc1,
            visual: VisualSampleEntryHeader::new(64, 64),
            hvcc: cfg.encode_to_bytes().unwrap(),
            pasp: None,
            btrt: None,
            visual_ext: Default::default(),
        };
        let mut moov = MovieBox {
            mvhd: MovieHeaderBox {
                next_track_id: 2,
                ..Default::default()
            },
            tracks: vec![make_track(
                TrackHeaderBox::default_video(1, 64, 64, 40),
                HandlerType::Video,
                "HEVC",
                *b"und",
                1000,
                40,
                single_stbl(entry, vec![payload.len() as u32], 40, 0),
            )],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let offset = build_mp4(&moov, payload).len() - payload.len();
        moov.tracks[0].mdia.minf.stbl.stco.offsets[0] = offset as u64;
        let session = Inputs::from_bytes("chains.mp4", build_mp4(&moov, payload), None).unwrap();
        let track = &session.tracks[0];
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        assert_eq!(
            session
                .hevc_decoder_parameters(id)
                .unwrap()
                .base_layer
                .present(),
            internal
        );
        let caps = session.track_capabilities(track.id).unwrap();
        assert_eq!(caps, &track.container_info.as_ref().unwrap().capabilities);
        assert!(caps.indexed && caps.syntax_inspectable);
        assert_eq!(caps.preview_compatible, internal, "{caps:?}");
        assert_eq!(caps.reason.is_none(), internal);

        let mut upper = payload.to_vec();
        // Four-byte size, then the second NAL header byte carries layer id 1.
        upper[5] |= 8;
        let s = Inputs::from_bytes("upper.mp4", build_mp4(&moov, &upper), None).unwrap();
        let caps = s.track_capabilities(track.id).unwrap();
        assert!(caps.demux_supported && caps.syntax_inspectable);
        assert!(!caps.indexed && !caps.preview_compatible);
        assert!(
            matches!(&caps.reason, Some(TrackCapabilityReason::PreviewLimit(limit))
            if limit.kind().as_str() == "unsupported_hevc_base_layer")
        );
    }
}

#[test]
fn prores_uses_frame_headers_without_synthesizing_a_configuration_or_hiding_a_damaged_picture() {
    use mp4_formats::boxes::{ColourInformationBox, ColourType, ProResSampleEntryKind};
    let sample: &[u8] = &[
        0, 0, 0, 50, b'i', b'c', b'p', b'f', 0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16,
        0x80, 0x13, 1, 1, 1, 0, 0, 0, 0x40, 0, 0, 0, 22, 0, 1, 0x30, 0, 12, 0x30, 5, 0, 2, 0, 2,
        0x82, 0x30, 0x82, 0, 0x82, 0,
    ];
    let entry = SampleEntry::ProRes {
        kind: ProResSampleEntryKind::Apcn,
        visual: VisualSampleEntryHeader::new(16, 16),
        quicktime: Default::default(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions {
            colr: Some(ColourInformationBox {
                colour_type: ColourType::Nclc {
                    colour_primaries: 9,
                    transfer_characteristics: 16,
                    matrix_coefficients: 9,
                },
            }),
            ..Default::default()
        },
    };
    let create = |entry, handler| {
        let payload = [sample, &sample[..20], sample].concat();
        let mut movie = MovieBox {
            mvhd: MovieHeaderBox {
                next_track_id: 2,
                ..Default::default()
            },
            tracks: vec![make_track(
                TrackHeaderBox::default_video(1, 16, 16, 120),
                handler,
                "ProRes",
                *b"und",
                1000,
                120,
                single_stbl(entry, vec![50, 20, 50], 40, 0),
            )],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let start = build_mp4(&movie, &payload).len() - payload.len();
        movie.tracks[0].mdia.minf.stbl.stco.offsets[0] = start as u64;
        analyzer_inputs::Inputs::from_bytes("movie.mov", build_mp4(&movie, &payload), None).unwrap()
    };
    let s = create(entry.clone(), HandlerType::Video);
    let t = &s.tracks[0];
    assert_eq!(t.codec.short_name(), "ProRes");
    assert_eq!(s.frames.len(), 3);
    let caps = s.track_capabilities(t.id).unwrap();
    assert!(
        caps.demux_supported && caps.indexed && caps.syntax_inspectable && caps.preview_compatible,
        "{caps:?}"
    );
    assert!(t.decoder_config.is_none());
    for i in [0, 2] {
        let f = &s.frames[i];
        assert_eq!(f.kind, FrameKind::VideoKey);
        assert!(!f.is_corrupted);
        assert_eq!(f.pts_ms, (i * 40) as i64);
        assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), sample);
        let desc = s.mp4_description(f.id).unwrap();
        assert_eq!(desc.status, Mp4DescriptionStatus::Supported);
        assert!(desc.record.is_none());
        assert_eq!(desc.color.unwrap().transfer, Some(16));
        assert_eq!(desc.color.unwrap().full_range, None);
        assert_eq!(s.sub_units_of(f.id).len(), 1);
        assert_eq!(s.presentation().displays_for_record(f.id).count(), 1);
        let u = s.sub_units_of(f.id)[0];
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(u.id));
        let v = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert!(v.error_message.is_none(), "{:?}", v.error_message);
        assert_eq!(
            v.tree
                .find_by_path("body.header.horizontal_size")
                .unwrap()
                .span
                .byte_range(),
            16..18
        );
    }
    assert!(s.frames[1].is_corrupted);
    assert_eq!(
        s.presentation().displays_for_record(s.frames[1].id).count(),
        0
    );
    let wrong = create(entry.clone(), HandlerType::Audio);
    assert!(wrong.frames.iter().all(|f| f.kind == FrameKind::Unit));
    let mut foreign = entry;
    let SampleEntry::ProRes { visual, .. } = &mut foreign else {
        unreachable!()
    };
    visual.data_reference_index = 2;
    let remote = create(foreign, HandlerType::Video);
    assert_eq!(
        remote.mp4_descriptions(TrackId(0))[0].status,
        Mp4DescriptionStatus::NonLocal
    );
    assert!(remote.frames.is_empty());
}

#[test]
fn returning_from_an_external_eac3_sample_starts_a_fresh_generation() {
    use mp4_formats::{
        boxes::{DataEntryUrlBox, DataInformationBox, DataReferenceEntry},
        header::parse_child_boxes,
    };
    // The moov follows mdat. Keep the original local chunk offsets and
    // move just the second chunk to an external data reference.
    let mut out = Vec::new();
    let bytes = Bytes::from_static(include_bytes!("../../decode/tests/audio.mp4"));
    for mut child in parse_child_boxes(bytes).unwrap() {
        if child.header.box_type == FourCC::MOOV {
            let mut movie = MovieBox::decode_exact(child.payload).unwrap();
            let minf = &mut movie.tracks[2].mdia.minf;
            let mut refs = DataInformationBox::self_contained();
            refs.dref
                .entries
                .push(DataReferenceEntry::Url(DataEntryUrlBox {
                    full_header: FullBoxHeader::new(0, 0),
                    location: "external.m4a".into(),
                }));
            minf.dinf = Some(refs);
            let stbl = &mut minf.stbl;
            let mut entry = stbl.stsd.entries[0].clone();
            let SampleEntry::Eac3 { audio, .. } = &mut entry else {
                panic!("expected ec-3")
            };
            audio.data_reference_index = 2;
            stbl.stsd.entries.push(entry);
            stbl.stsc.entries = [(1, 1), (2, 2), (3, 1)]
                .map(|(chunk, slot)| StscEntry {
                    first_chunk: NonZeroU32::new(chunk).unwrap(),
                    samples_per_chunk: 1,
                    sample_description_index: NonZeroU32::new(slot).unwrap(),
                })
                .into();
            child.payload = movie.encode_to_bytes().unwrap();
        }
        out.extend(child.encode_to_bytes().unwrap());
    }
    let s = analyzer_inputs::Inputs::from_bytes("gap.mp4", out.into(), None).unwrap();
    let track = TrackId(2);
    assert_eq!(
        s.mp4_descriptions(track)[1].status,
        Mp4DescriptionStatus::NonLocal
    );
    let samples: Vec<_> = s
        .track_frames(track)
        .iter()
        .filter(|&&id| s.frame(id).unwrap().kind == FrameKind::Audio)
        .map(|&id| s.mp4_record(id).unwrap())
        .collect();
    assert_eq!(samples.len(), 12);
    assert_ne!(samples[0].source.generation, samples[1].source.generation);
    assert_ne!(samples[0].config, samples[1].config);
    let restarted = samples[1].config.unwrap();
    assert_eq!(s.frame(restarted).unwrap().kind, FrameKind::Config);
    assert!(samples[1..].iter().all(|r| r.config == Some(restarted)));
}

#[test]
fn enhanced_ac3_configures_from_dec3_and_checks_each_real_sample_in_place() {
    use analyzer_inputs::Inputs;
    const FILE: &[u8] = include_bytes!("../../decode/tests/audio.mp4");
    let open = |bytes| Inputs::from_bytes("audio.mp4", bytes, None).unwrap();
    let s = open(Bytes::from_static(FILE));
    let id = TrackId(2);
    let t = s.track(id).unwrap();
    let desc = &s.mp4_descriptions(id)[0];
    assert_eq!(desc.status, Mp4DescriptionStatus::Supported);
    assert_eq!((t.sample_rate, t.channels), (Some(48000), Some(1)));
    assert!(s.track_capabilities(id).unwrap().preview_compatible);
    let items: Vec<_> = s
        .track_frames(id)
        .iter()
        .map(|&id| s.frame(id).unwrap())
        .collect();
    assert_eq!(items.len(), 14);
    let config = items[0];
    assert_eq!(config.kind, FrameKind::Config);
    let record = desc.record.clone().unwrap();
    assert_eq!(config.byte_range, record);
    assert_eq!(&FILE[record.start - 4..record.start], b"dec3");
    let mut invalid = FILE.to_vec();
    invalid[record.start + 2] |= 0xc0; // reserved fscod = 3
    let invalid = open(invalid.into());
    assert_eq!(
        invalid.mp4_descriptions(id)[0].status,
        Mp4DescriptionStatus::Invalid
    );
    let diag = invalid
        .diagnostics
        .iter()
        .find(|d| d.code == "MP4_INVALID_DESCRIPTION")
        .unwrap();
    assert!(diag.detail.contains("fscod"), "{}", diag.detail);
    assert!(!diag.detail.contains("mp4.unsupported_codec"));
    let mut rate = FILE.to_vec();
    rate[record.start + 2] |= 0x40; // 44.1 kHz dec3 vs 48 kHz sample entry
    let rate = open(rate.into());
    let diag = rate
        .diagnostics
        .iter()
        .find(|d| d.code == "MP4_INVALID_DESCRIPTION")
        .unwrap();
    assert!(
        diag.detail.contains("44100") && diag.detail.contains("48000"),
        "{}",
        diag.detail
    );
    for f in &items[1..] {
        assert_eq!(f.kind, FrameKind::Audio);
        assert!(!f.is_corrupted);
        let r = s.mp4_record(f.id).unwrap();
        assert_eq!(r.config, Some(config.id));
        assert_eq!(r.audible_samples(), Some(0..1536));
        assert_eq!(s.sub_units_of(f.id)[0].byte_range, f.byte_range);
        let stack = s.resolve_lineage(EntityAnchor::Frame(f.id));
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        assert!(view.tree.nodes.iter().any(|n| n.name() == "bsid"));
    }
    let mut corrupt = FILE.to_vec();
    corrupt[items[1].byte_range.end - 1] ^= 1;
    let broken = open(corrupt.into());
    assert!(broken.frame(items[1].id).unwrap().is_corrupted);
    assert!(!broken.frame(items[2].id).unwrap().is_corrupted);
    // Change the declared centre-only programme to stereo while retaining
    // valid sync frames. No other audio track may inherit that description.
    let mut mismatch = FILE.to_vec();
    mismatch[record.start + 3] ^= 6;
    let wrong = open(mismatch.into());
    assert!(wrong.frame(items[1].id).unwrap().is_corrupted);
    assert!(
        wrong
            .track_frames(TrackId(1))
            .iter()
            .all(|&id| !wrong.frame(id).unwrap().is_corrupted)
    );
}
