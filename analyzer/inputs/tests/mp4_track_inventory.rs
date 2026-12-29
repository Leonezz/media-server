//! Integration tests verifying Analyzer lists and inspects every MP4 track (issue #158).

use std::num::NonZeroU32;

use analyzer_inputs::{
    CodecKind, EntityAnchor, FrameKind, Movie, MovieInventory, TrackCapabilityReason, TrackId,
    TrackKind, export_doctor_json, export_doctor_markdown, ingest::mp4::Mp4DescriptionStatus,
    inspect_lineage_node,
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

mod width_evidence {
    use super::*;
    use analyzer_inputs::{
        DescriptionId, FramingEvidence, Inputs, LengthFailure, SampleFraming, StateOrigin,
    };
    use codec_h264::avcc::AvccNaluStream;
    use codec_hevc::hvcc::{HevcDecoderConfigurationRecord, HvccNaluStream};

    fn two_byte_avc() -> SampleEntry {
        let mut entry = avc_entry();
        let SampleEntry::Avc { avcc, .. } = &mut entry else {
            unreachable!()
        };
        let mut config = AvcDecoderConfigurationRecord::decode_exact(avcc.clone()).unwrap();
        config.length_size_minus_one = 1;
        *avcc = config.encode_to_bytes().unwrap();
        entry
    }

    fn avc_switches() -> Bytes {
        let mut pps = AvcDecoderConfigurationRecord::decode_exact(avcc_bytes())
            .unwrap()
            .picture_parameter_sets
            .remove(0)
            .parameter_set;
        pps.pic_init_qp_minus26 += 1;
        let pps = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let mut update = (pps.len() as u32).to_be_bytes().to_vec();
        update.extend(pps);
        update.extend(len_prefixed_idr());
        let mut short_idr = (TEST_IDR_NALU.len() as u16).to_be_bytes().to_vec();
        short_idr.extend_from_slice(TEST_IDR_NALU);
        let samples = [
            len_prefixed_idr(),
            update,
            vec![0, 6, 0x65, 0x88], // The new slot's very first sample is truncated.
            short_idr.clone(),
            short_idr,
            vec![0], // No complete length field.
            len_prefixed_idr(),
            len_prefixed_idr(), // Unsupported slot: do not reuse the previous width.
        ];
        let mut entry = avc_entry();
        let SampleEntry::Avc { kind, .. } = &mut entry else {
            unreachable!()
        };
        *kind = AvcSampleEntryKind::Avc3;
        let mut table = single_stbl(
            entry,
            samples.iter().map(|s| s.len() as u32).collect(),
            1,
            0,
        );
        let mut rejected = avc_entry();
        let SampleEntry::Avc { avcc, .. } = &mut rejected else {
            unreachable!()
        };
        // The width bits are present but the decoder record is incomplete.
        *avcc = avcc.slice(..5);
        table
            .stsd
            .entries
            .extend([two_byte_avc(), two_byte_avc(), rejected]);
        table.stsc.entries = [(1, 1), (3, 2), (5, 3), (7, 1), (8, 4)]
            .map(|(chunk, slot)| StscEntry {
                first_chunk: NonZeroU32::new(chunk).unwrap(),
                samples_per_chunk: 1,
                sample_description_index: NonZeroU32::new(slot).unwrap(),
            })
            .into();
        table.stco.offsets = vec![0; samples.len()];
        let mut movie = MovieBox {
            mvhd: MovieHeaderBox::default(),
            tracks: vec![make_track(
                TrackHeaderBox::default_video(1, 640, 360, 8),
                HandlerType::Video,
                "Video",
                *b"und",
                1000,
                8,
                table,
            )],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let payload = samples.concat();
        let mut wire = Vec::new();
        for _ in 0..2 {
            let mut at = (wire.len() + build_mp4(&movie, &payload).len() - payload.len()) as u64;
            for (offset, bytes) in movie.tracks[0]
                .mdia
                .minf
                .stbl
                .stco
                .offsets
                .iter_mut()
                .zip(&samples)
            {
                *offset = at;
                at += bytes.len() as u64;
            }
            wire.extend(build_mp4(&movie, &payload));
        }
        wire.into()
    }

    #[test]
    fn stsd_identity_survives_in_band_pps_switch_failures_equal_widths_and_new_inits() {
        let session = Inputs::from_bytes("widths.mp4", avc_switches(), None).unwrap();
        let framing = session.framing().unwrap();
        assert_eq!(session.tracks.len(), 2);
        assert_ne!(session.tracks[0].init_packet, session.tracks[1].init_packet);
        for track in &session.tracks {
            let key = |entry| DescriptionId {
                packet: track.init_packet.unwrap(),
                track: track.id,
                entry,
            };
            let samples: Vec<_> = session
                .track_frames(track.id)
                .iter()
                .copied()
                .filter(|&id| session.mp4_record(id).unwrap().clock().is_some())
                .collect();
            assert_eq!(samples.len(), 8);
            let record = |i: usize| session.mp4_record(samples[i]).unwrap();
            assert_ne!(record(0).source.generation, record(1).source.generation);
            let in_band = record(1).config.unwrap();
            assert!(matches!(
                session.mp4_record(in_band).unwrap().source.payload,
                media_core::sample::SamplePayload::InBand
            ));
            assert!(framing.widths.binding(in_band).is_none());
            assert_eq!(session.sample_nalu_length_size(in_band), None);
            // A failed slot switch does not commit decoder state.
            assert_eq!(record(2).config, None);
            assert!(record(3).config.is_some());
            for (slot, width, positions) in
                [(1, 4, &[0, 1, 6][..]), (2, 2, &[2, 3]), (3, 2, &[4, 5])]
            {
                let id = key(slot);
                let declaration = framing.description(id).unwrap();
                assert_eq!(declaration.width, width);
                assert_eq!(
                    declaration.field,
                    AvcDecoderConfigurationRecord::F
                        .length_size_minus_one
                        .descriptor()
                        .key
                );
                let uses: Vec<_> = positions.iter().map(|&i| samples[i]).collect();
                assert!(
                    framing
                        .description_users(id)
                        .unwrap()
                        .iter()
                        .copied()
                        .eq(uses.iter().copied())
                );
                for sample in uses {
                    let selection = framing.widths.binding(sample).unwrap();
                    assert_eq!(selection.state.origin, StateOrigin::Description { id });
                    assert_eq!(
                        selection.field,
                        AvccNaluStream::F.nalu_length.descriptor().key
                    );
                    assert_eq!(session.sample_nalu_length_size(sample), Some(width));
                    assert_eq!(
                        session.mp4_description(sample).unwrap().record.as_ref(),
                        Some(&declaration.media)
                    );
                }
            }
            assert!(framing.description(key(4)).is_none());
            assert!(
                session
                    .mp4_description(samples[7])
                    .unwrap()
                    .record
                    .is_some()
            );
            assert!(framing.widths.binding(samples[7]).is_none());
            assert_eq!(session.sample_nalu_length_size(samples[7]), None);
            assert_eq!(
                framing.failures(samples[2]).unwrap().terminal,
                Some(LengthFailure::ShortPayload {
                    prefix: 0..2,
                    declared: 6,
                    available: 2..4
                })
            );
            assert_eq!(session.truncated_nalu_size(samples[2]), Some((6, 2)));
            let Some(FramingEvidence::Sample {
                description: Some(description),
                declaration: None,
                shortfall: Some(shortfall),
                ..
            }) = session.framing_evidence(samples[2])
            else {
                panic!("expected the selected stsd entry and observed shortfall")
            };
            assert_eq!(description.id, key(2));
            let start = session.frame(samples[2]).unwrap().payload_range.start;
            assert_eq!(shortfall.prefix.media, start..start + 2);
            assert_eq!(shortfall.lengths.missing_bytes.value, 4);
            assert_eq!(
                framing.failures(samples[5]).unwrap().terminal,
                Some(LengthFailure::IncompletePrefix {
                    prefix: 0..1,
                    expected: 2
                })
            );
            assert_eq!(session.truncated_nalu_size(samples[5]), None);
        }
    }

    #[test]
    fn hevc_uses_hvcc_fields_and_the_original_decoder_record_range() {
        let session = Inputs::from_bytes(
            "hevc.mp4",
            Bytes::from_static(include_bytes!("../../decode/tests/nclx-hevc.mp4")),
            None,
        )
        .unwrap();
        let sample = &session.frames[1];
        let record = session.mp4_record(sample.id).unwrap();
        let key = DescriptionId {
            packet: record.init,
            track: sample.track_id,
            entry: record.source.description_index,
        };
        let framing = session.framing().unwrap();
        let declaration = framing.description(key).unwrap();
        let cfg = HevcDecoderConfigurationRecord::decode_exact(
            session
                .source
                .slice_bytes(declaration.media.clone())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(declaration.media, session.frames[0].payload_range);
        assert_eq!(declaration.width, cfg.length_size.byte_len());
        assert_eq!(
            declaration.field,
            HevcDecoderConfigurationRecord::F
                .length_size
                .descriptor()
                .key
        );
        let binding = framing.widths.binding(sample.id).unwrap();
        assert_eq!(binding.state.origin, StateOrigin::Description { id: key });
        assert_eq!(
            binding.field,
            HvccNaluStream::F.nalu_length.descriptor().key
        );
        assert!(framing.failures(sample.id).is_none());
    }
}

fn single_video_file(entry: SampleEntry, samples: &[&[u8]]) -> analyzer_inputs::AnalysisSession {
    video_file(entry, samples, |_| {})
}

fn avc3_fixture() -> (SampleEntry, Sps, Pps, Bytes) {
    // Reference resolution needs a complete slice header and its matching sets.
    let units = wire_codec::nalu::split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../decode/tests/avc_cavlc.h264"
    )));
    let [sps, pps, idr_nal, ..] = units.as_slice() else {
        panic!("expected SPS, PPS and IDR")
    };
    let sps = Sps::try_from(&NalUnit::decode_exact(sps.clone()).unwrap()).unwrap();
    let pps = NalUnit::decode_exact(pps.clone()).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let entry = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc3,
        visual: VisualSampleEntryHeader::new(64, 64),
        avcc: AvcDecoderConfigurationRecord::try_from((&sps, &pps))
            .unwrap()
            .encode_to_bytes()
            .unwrap(),
        pasp: None,
        btrt: None,
        visual_ext: Default::default(),
    };
    (entry, sps, pps, idr_nal.clone())
}

fn prefixed(nal: &[u8]) -> Vec<u8> {
    [(nal.len() as u32).to_be_bytes().as_slice(), nal].concat()
}

#[test]
fn rejected_avc3_samples_keep_syntax_without_installing_their_sps() {
    use analyzer_inputs::{DecoderParameters, ParameterKind, SampleFraming};
    use codec_common::video::VideoConfig;

    let (entry, mut sps, mut pps, idr_nal) = avc3_fixture();
    let original_level = sps.level_idc;
    sps.level_idc += 1;
    let replacement = sps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    pps.pic_init_qp_minus26 += 1;
    let update = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    let idr = prefixed(&idr_nal);
    let next = [prefixed(&update), idr.clone()].concat();
    // One truncated length and one fully delimited but invalid PPS. Neither
    // sample commits the complete SPS that precedes the error.
    for (tail, truncated) in [(vec![0, 0], true), (prefixed(&[0x68]), false)] {
        let rejected = [prefixed(&replacement), tail].concat();
        let session = single_video_file(entry.clone(), &[&idr, &rejected, &next]);
        let samples: Vec<_> = session
            .frames
            .iter()
            .filter(|f| {
                session
                    .mp4_record(f.id)
                    .is_some_and(|r| r.clock().is_some())
            })
            .collect();
        let [first, failed, restored] = samples.as_slice() else {
            panic!("expected three samples")
        };
        assert!(failed.is_corrupted);
        assert_eq!(session.sample_nalu_length_size(failed.id), Some(4));
        let syntax = session.sub_unit(failed.sub_units[0]).unwrap();
        assert_eq!(
            session.source.slice(syntax.byte_range.clone()).unwrap(),
            replacement.as_ref()
        );
        assert_eq!(
            session.framing().unwrap().failures(failed.id).is_some(),
            truncated
        );
        assert!(session.parameter_declarations(failed.id).is_none());
        let slice = |id| {
            session
                .picture_references(id)
                .unwrap_or_else(|| panic!("frame {id:?}: {:?}", session.reference_error(id)))
                .slices[0]
                .sub_unit_id
        };
        let previous = session
            .parameter_activation(slice(first.id))
            .unwrap()
            .sps
            .unwrap();
        let current = session.parameter_activation(slice(restored.id)).unwrap();
        assert_eq!(current.sps, Some(previous));
        assert_eq!(current.pps.unwrap().frame, restored.id);
        assert!(
            session
                .parameter_users(previous)
                .unwrap()
                .iter()
                .any(|&id| id == slice(restored.id))
        );
        let media_core::MediaFrame::VideoConfig { config, .. } =
            session.mp4_config(restored.id).unwrap()
        else {
            panic!("expected video configuration")
        };
        let VideoConfig::H264(avc) = config.as_ref() else {
            unreachable!()
        };
        let active = &avc
            .avc_decoder_configuration_record
            .as_ref()
            .unwrap()
            .sequence_parameter_sets[0]
            .parameter_set;
        let (_, indexed) = session
            .avc_decoder_parameters(restored.id)
            .unwrap()
            .parse_slice(&idr_nal)
            .unwrap();
        assert_eq!(active.level_idc, original_level);
        assert_eq!(indexed.level_idc, active.level_idc);
    }

    // The same SPS in an accepted parameter-only sample must still install.
    let session = single_video_file(entry, &[&idr, &prefixed(&replacement), &idr]);
    let update = session
        .frames
        .iter()
        .filter(|f| session.mp4_record(f.id).unwrap().clock().is_some())
        .nth(1)
        .unwrap();
    assert!(
        session
            .parameter_declarations(update.id)
            .unwrap()
            .iter()
            .any(|d| d.kind == ParameterKind::Sps)
    );
}

fn hev1_fixture() -> (SampleEntry, Bytes, Bytes) {
    use analyzer_inputs::{Inputs, SampleFraming};
    use codec_hevc::params::{HevcSps, HevcSpsId};
    use mp4_formats::boxes::HevcSampleEntryKind;

    let source = Inputs::from_bytes(
        "hevc.mp4",
        Bytes::from_static(include_bytes!("../../decode/tests/nclx-hevc.mp4")),
        None,
    )
    .unwrap();
    let hvcc = source
        .source
        .slice_bytes(source.frames[0].payload_range.clone())
        .unwrap();
    let entry = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hev1,
        visual: VisualSampleEntryHeader::new(64, 64),
        hvcc,
        pasp: None,
        btrt: None,
        visual_ext: Default::default(),
    };
    let side = NonZeroU32::new(64).unwrap();
    let sps = HevcSps {
        sps_id: HevcSpsId::try_new(1).unwrap(),
        ..HevcSps::minimal_main(side, side, Default::default())
    }
    .to_nalu()
    .encode_to_bytes()
    .unwrap();
    assert_eq!(source.sample_nalu_length_size(source.frames[1].id), Some(4));
    let idr = source
        .source
        .slice_bytes(source.frames[1].payload_range.clone())
        .unwrap();
    (entry, sps, idr)
}

#[test]
fn rejected_hev1_sps_is_inspectable_and_only_the_retry_installs_it() {
    use analyzer_inputs::{DecoderParameters, ParameterKind};

    let (entry, sps, _) = hev1_fixture();
    let valid = prefixed(&sps);
    let failed = [valid.as_slice(), &[0, 0]].concat();
    let session = single_video_file(entry, &[&failed, &valid]);
    let mut samples = session
        .frames
        .iter()
        .filter(|f| session.mp4_record(f.id).unwrap().clock().is_some());
    let failed = samples.next().unwrap();
    let retry = samples.next().unwrap();
    assert!(failed.is_corrupted);
    assert!(session.framing().unwrap().failures(failed.id).is_some());
    let syntax = session.sub_unit(failed.sub_units[0]).unwrap();
    assert_eq!(
        session.source.slice(syntax.byte_range.clone()).unwrap(),
        sps.as_ref()
    );
    assert!(session.parameter_declarations(failed.id).is_none());
    assert!(!retry.is_corrupted);
    let declarations = session.parameter_declarations(retry.id).unwrap();
    assert_eq!(declarations.len(), 1);
    assert_eq!(declarations[0].kind, ParameterKind::Sps);
    assert_eq!(declarations[0].id, 1);
    assert_eq!(declarations[0].unit, Some(retry.sub_units[0]));
}

fn video_file(
    entry: SampleEntry,
    samples: &[&[u8]],
    edit: impl FnOnce(&mut SampleTableBox),
) -> analyzer_inputs::AnalysisSession {
    let (movie, payload) = video_layout(entry, samples, edit);
    analyzer_inputs::Inputs::from_bytes("video.mp4", build_mp4(&movie, &payload), None).unwrap()
}

fn video_layout(
    entry: SampleEntry,
    samples: &[&[u8]],
    edit: impl FnOnce(&mut SampleTableBox),
) -> (MovieBox, Vec<u8>) {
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
    (movie, payload)
}

mod parameter_batches {
    use analyzer_inputs::{
        AnalysisSession, DecoderParameters, FrameId, Inputs, MediaFrame, ParameterKind,
        ParameterOutcome, ParameterPhase, SampleFraming,
    };
    use codec_common::video::VideoConfig;
    use codec_hevc::{hvcc::HevcDecoderConfigurationRecord, slice::HevcParameterSets};
    use media_core::sample::SamplePayload;

    use super::*;

    fn samples(session: &AnalysisSession) -> Vec<&MediaFrame> {
        session
            .frames
            .iter()
            .filter(|frame| {
                session
                    .mp4_record(frame.id)
                    .is_some_and(|r| r.clock().is_some())
            })
            .collect()
    }

    fn config(session: &AnalysisSession, frame: FrameId) -> &VideoConfig {
        let media_core::MediaFrame::VideoConfig { config, .. } = session.mp4_config(frame).unwrap()
        else {
            panic!("expected a video configuration");
        };
        config
    }

    // Width stays constant. The new description and an in-band update
    // together produce just one decoder configuration on the second sample.
    fn switched(
        first: SampleEntry,
        second: SampleEntry,
        idr: &[u8],
        prefix: &[u8],
    ) -> AnalysisSession {
        let combined = [prefixed(prefix).as_slice(), idr].concat();
        let session = video_file(first, &[idr, &combined, idr], |table| {
            table.stsd.entries.push(second);
            table.stsc.entries = [1, 2]
                .map(|n| StscEntry {
                    first_chunk: NonZeroU32::new(n).unwrap(),
                    samples_per_chunk: 1,
                    sample_description_index: NonZeroU32::new(n).unwrap(),
                })
                .into();
            table.stco.offsets = vec![0, idr.len() as u64, (idr.len() + combined.len()) as u64];
        });
        let frames = samples(&session);
        assert_eq!(frames.len(), 3);
        for (frame, expected) in frames.iter().zip([1, 2, 2]) {
            assert_eq!(session.sample_nalu_length_size(frame.id), Some(4));
            let record = session.mp4_record(frame.id).unwrap();
            assert_eq!(record.source.description_index, expected);
            if expected == 2 {
                let selected = session.mp4_record(record.config.unwrap()).unwrap();
                assert_eq!(selected.source.payload, SamplePayload::InBand);
                assert_eq!(selected.source.description_index, expected);
            }
        }
        session
    }

    #[test]
    fn avc3_switch_combines_the_selected_sps_with_the_inband_pps() {
        let (entry, mut sps, mut pps, idr) = avc3_fixture();
        let mut second = entry.clone();
        let SampleEntry::Avc { avcc, .. } = &mut second else {
            unreachable!()
        };
        let initial = sps.level_idc;
        sps.level_idc += 1;
        *avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps))
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        pps.pic_init_qp_minus26 += 1;
        let update = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let session = switched(entry, second, &prefixed(&idr), &update);
        let frames = samples(&session);
        // The replacement starts from stsd[2], so no part of the previous
        // description can be reached through the configuration chain.
        let configs = session.presentation().configurations();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1].previous, None);
        let record = session
            .mp4_description(frames[1].id)
            .unwrap()
            .record
            .clone()
            .unwrap();
        let pps = session.sub_unit(frames[1].sub_units[0]).unwrap();
        let spans: Vec<_> = session
            .configuration_spans(configs[1].id)
            .map(|s| s.range)
            .collect();
        assert_eq!(spans, [record, pps.byte_range.clone()]);
        for (frame, level) in frames.iter().zip([initial, sps.level_idc, sps.level_idc]) {
            let VideoConfig::H264(actual) = config(&session, frame.id) else {
                unreachable!()
            };
            let record = actual.avc_decoder_configuration_record.as_ref().unwrap();
            assert_eq!(
                record.sequence_parameter_sets[0].parameter_set.level_idc,
                level
            );
            let sets = session.avc_decoder_parameters(frame.id).unwrap();
            assert_eq!(sets.parse_slice(&idr).unwrap().1.level_idc, level);
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let selected = session.parameter_activation(slice).unwrap();
            let description = selected.sps.unwrap();
            assert_eq!(
                description.frame,
                session.mp4_record(frame.id).unwrap().config.unwrap()
            );
            assert_eq!(description.ordinal, 0);
            if frame.id != frames[0].id {
                assert_eq!(selected.pps.unwrap().unit, Some(frames[1].sub_units[0]));
                assert_eq!(sets.decoder_ebsp(0).unwrap().1, &update[1..]);
            }
        }
    }

    #[test]
    fn hev1_switch_uses_the_selected_base_layer_even_with_an_unrelated_prefix_sps() {
        let (entry, update, idr) = hev1_fixture();
        let mut second = entry.clone();
        let SampleEntry::Hevc { hvcc, .. } = &mut second else {
            unreachable!()
        };
        let mut cfg = HevcDecoderConfigurationRecord::decode_exact(hvcc.clone()).unwrap();
        // Change only base_layer_internal_flag in the source VPS, retaining
        // all extension bytes beyond the fields exposed by the typed header.
        let mut vps = cfg.arrays[0].nalus[0].to_vec();
        vps[2] ^= 0x08;
        cfg.arrays[0].nalus[0] = vps.into();
        *hvcc = cfg.encode_to_bytes().unwrap();
        let session = switched(entry, second, &idr, &update);
        for (frame, internal) in samples(&session).iter().zip([true, false, false]) {
            let VideoConfig::Hevc(actual) = config(&session, frame.id) else {
                unreachable!()
            };
            let sets = HevcParameterSets::from_hvcc(actual.hvcc.as_ref().unwrap());
            let active = sets.decoder_parameters(0).unwrap();
            let indexed = session.hevc_decoder_parameters(frame.id).unwrap();
            assert_eq!(active.base_layer.present(), internal);
            assert_eq!(indexed.vps, active.vps);
            assert_eq!(indexed.base_layer, active.base_layer);
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let vps = session.parameter_activation(slice).unwrap().vps.unwrap();
            assert_eq!(
                vps.frame,
                session.mp4_record(frame.id).unwrap().config.unwrap()
            );
            assert_eq!(vps.ordinal, 0);
        }
    }

    #[test]
    fn avc3_dependencies_follow_install_order_but_retain_the_original_nal_indices() {
        let (entry, mut sps, mut pps, idr) = avc3_fixture();
        sps.seq_parameter_set_id = 1;
        pps.pic_parameter_set_id = 1;
        pps.seq_parameter_set_id = 1;
        let sps = sps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let pps = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let idr = prefixed(&idr);
        for (first, second, sps_index) in [(&sps, &pps, 0), (&pps, &sps, 1)] {
            let update = [prefixed(first), prefixed(second), idr.clone()].concat();
            let session = single_video_file(entry.clone(), &[&idr, &update, &idr]);
            let frames = samples(&session);
            let changed = frames[1];
            let installed = session.parameter_declarations(changed.id).unwrap();
            assert_eq!(installed.len(), 2);
            for (declaration, (kind, index)) in installed.iter().zip([
                (ParameterKind::Sps, sps_index),
                (ParameterKind::Pps, 1 - sps_index),
            ]) {
                assert_eq!((declaration.kind, declaration.id), (kind, 1));
                assert_eq!(declaration.ordinal, index);
                assert_eq!(declaration.unit, Some(changed.sub_units[index]));
            }
            for frame in &frames[1..] {
                let sets = session.avc_decoder_parameters(frame.id).unwrap();
                assert_eq!(sets.decoder_ebsp(1), Some((&sps[1..], &pps[1..])));
            }
        }
    }

    #[test]
    fn avc1_keeps_an_inband_pps_inspectable_without_installing_it() {
        let (mut entry, _, mut pps, idr) = avc3_fixture();
        let SampleEntry::Avc { kind, .. } = &mut entry else {
            unreachable!()
        };
        *kind = AvcSampleEntryKind::Avc1;
        let original = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        pps.pic_init_qp_minus26 += 1;
        let replacement = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let idr = prefixed(&idr);
        let sample = [prefixed(&replacement), idr.clone()].concat();
        let session = single_video_file(entry, &[&idr, &sample, &idr]);
        let frames = samples(&session);
        let physical = session.sub_unit(frames[1].sub_units[0]).unwrap();
        assert_eq!(
            session.source.slice(physical.byte_range.clone()).unwrap(),
            replacement.as_ref()
        );
        assert!(session.parameter_declarations(frames[1].id).is_none());
        assert!(
            !session
                .parameter_changes(frames[1].id)
                .iter()
                .any(|c| c.outcome == ParameterOutcome::Installed)
        );
        let config_id = session.mp4_record(frames[0].id).unwrap().config.unwrap();
        for frame in frames {
            assert_eq!(
                session.mp4_record(frame.id).unwrap().config,
                Some(config_id)
            );
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let owner = session.parameter_activation(slice).unwrap().pps.unwrap();
            assert_eq!(owner.frame, config_id);
            let sets = session.avc_decoder_parameters(frame.id).unwrap();
            assert_eq!(sets.decoder_ebsp(0).unwrap().1, &original[1..]);
        }
    }

    fn repeat_hevc_pps(entry: &mut SampleEntry, count: usize) -> Bytes {
        use codec_hevc::nalu::HevcNaluType;

        let SampleEntry::Hevc { hvcc, .. } = entry else {
            unreachable!()
        };
        let mut record = HevcDecoderConfigurationRecord::decode_exact(hvcc.clone()).unwrap();
        let others: usize = record
            .arrays
            .iter()
            .filter(|a| {
                a.nal_unit_type.is_parameter_set() && a.nal_unit_type != HevcNaluType::PpsNut
            })
            .map(|a| a.nalus.len())
            .sum();
        let pictures = record
            .arrays
            .iter_mut()
            .find(|a| a.nal_unit_type == HevcNaluType::PpsNut)
            .unwrap();
        let pps = pictures.nalus[0].clone();
        pictures.nalus = vec![pps.clone(); count - others];
        *hvcc = record.encode_to_bytes().unwrap();
        pps
    }

    #[test]
    fn indexed_description_does_not_consume_the_first_sample_budget() {
        use mp4_adapter::demux::SampleParameters;

        let limit = SampleParameters::MAX_CHANGES;
        for count in [limit - 1, limit, limit + 1] {
            let (mut entry, _, idr) = hev1_fixture();
            let pps = repeat_hevc_pps(&mut entry, count);
            let repeated = [prefixed(&pps), idr.to_vec()].concat();
            for (first, has_prefix) in [(idr.as_ref(), false), (repeated.as_slice(), true)] {
                let session = single_video_file(entry.clone(), &[first, &idr]);
                let frames = samples(&session);
                let config = session.mp4_record(frames[0].id).unwrap().config.unwrap();
                assert_eq!(session.parameter_changes(config).len(), count);
                let changes = session.parameter_changes(frames[0].id);
                if has_prefix {
                    assert_eq!(changes.len(), 1);
                    assert_eq!(changes[0].outcome, ParameterOutcome::Unchanged);
                    assert_eq!(changes[0].unit, Some(frames[0].sub_units[0]));
                } else {
                    assert!(changes.is_empty());
                }
                assert!(session.parameter_coverage().is_complete());
                for frame in frames {
                    let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
                    let selected = session.parameter_activation(slice).unwrap();
                    for owner in [selected.vps, selected.sps, selected.pps] {
                        let owner = owner.unwrap();
                        assert_eq!(owner.frame, config);
                        assert_eq!(session.parameter_users(owner).unwrap().len(), 2);
                    }
                }
            }
        }
    }

    #[test]
    fn synthetic_description_reports_its_own_gap_without_losing_the_prefix() {
        use mp4_adapter::demux::SampleParameters;

        let (entry, update, idr) = hev1_fixture();
        let mut second = entry.clone();
        let limit = SampleParameters::MAX_CHANGES;
        repeat_hevc_pps(&mut second, limit + 1);
        let session = switched(entry, second, &idr, &update);
        let frame = samples(&session)[1];
        let config = session.mp4_record(frame.id).unwrap().config.unwrap();
        let coverage = session.parameter_coverage();
        assert_eq!(coverage.omitted_changes, 1);
        assert_eq!(coverage.first_omitted_change, Some(config));
        assert_eq!(session.parameter_changes(config).len(), limit);
        let prefix = session.parameter_changes(frame.id);
        assert_eq!(prefix.len(), 1);
        assert_eq!(prefix[0].unit, Some(frame.sub_units[0]));
        assert_eq!(prefix[0].phase, ParameterPhase::Prefix);
        assert_eq!(prefix[0].outcome, ParameterOutcome::Installed);
        assert_eq!(
            session.presentation().configurations()[1].units,
            [frame.sub_units[0]]
        );
    }

    #[test]
    fn omitted_pps_changes_keep_decoder_state_without_reusing_a_stale_declaration() {
        use mp4_adapter::demux::SampleParameters;

        let (entry, _, mut pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let original = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        pps.pic_init_qp_minus26 += 1;
        let replacement = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let mut sample = prefixed(&original).repeat(SampleParameters::MAX_CHANGES);
        sample.extend(prefixed(&replacement));
        sample.extend_from_slice(&idr);
        let session = single_video_file(entry, &[&idr, &sample, &idr]);
        let frames = samples(&session);
        let changes = session.parameter_changes(frames[1].id);
        assert_eq!(changes.len(), SampleParameters::MAX_CHANGES);
        assert!(
            changes
                .iter()
                .all(|c| c.outcome == ParameterOutcome::Unchanged)
        );
        let coverage = session.parameter_coverage();
        assert_eq!(coverage.omitted_changes, 1);
        assert_eq!(coverage.first_omitted_change, Some(frames[1].id));
        assert!(!coverage.changes_complete());
        assert_eq!(coverage.omitted_selections, 0);
        assert_eq!(coverage.unresolved_selections, 2);

        let old_slice = frames[0].sub_units[0];
        let old_pps = session
            .parameter_activation(old_slice)
            .unwrap()
            .pps
            .unwrap();
        let users = session.parameter_users(old_pps).unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0], old_slice);
        for frame in &frames[1..] {
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let selected = session.parameter_selection(slice).unwrap();
            assert!(selected.pps.is_none());
            assert_eq!(session.parameter_activation(slice), Some(selected));
            let sets = session.avc_decoder_parameters(frame.id).unwrap();
            assert_eq!(sets.decoder_ebsp(0).unwrap().1, &replacement[1..]);
        }
    }

    #[test]
    fn omitted_tail_preserves_the_prefix_owner_of_the_current_picture() {
        use mp4_adapter::demux::SampleParameters;

        let (entry, _, mut pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        pps.pic_init_qp_minus26 += 1;
        let prefix = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        pps.pic_init_qp_minus26 += 1;
        let tail = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let mut sample = prefixed(&prefix).repeat(SampleParameters::MAX_CHANGES);
        sample.extend_from_slice(&idr);
        sample.extend(prefixed(&tail));
        let session = single_video_file(entry, &[&idr, &sample, &idr]);
        let frames = samples(&session);
        let coverage = session.parameter_coverage();
        assert_eq!(coverage.omitted_changes, 1);
        assert_eq!(coverage.first_omitted_change, Some(frames[1].id));
        assert_eq!(coverage.unresolved_selections, 1);
        let prefix_unit = frames[1].sub_units[0];
        let configs = session.presentation().configurations();
        assert_eq!(configs.len(), 3);
        assert_eq!(configs[1].units, [prefix_unit]);
        assert!(configs[2].units.is_empty());
        for (frame, pps, unit) in [
            (frames[1], prefix, Some(prefix_unit)),
            (frames[2], tail, None),
        ] {
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let active = session.parameter_activation(slice).unwrap();
            if let Some(unit) = unit {
                assert_eq!(active.pps.unwrap().unit, Some(unit));
            } else {
                assert!(active.pps.is_none());
            }
            let sets = session.avc_decoder_parameters(frame.id).unwrap();
            assert_eq!(sets.decoder_ebsp(0).unwrap().1, &pps[1..]);
        }
    }

    #[test]
    fn restored_pps_is_selected_without_publishing_a_spurious_configuration() {
        let (entry, _, mut pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let encode = |pps: &Pps| prefixed(&pps.try_to_nalu().unwrap().encode_to_bytes().unwrap());
        let a = encode(&pps);
        pps.pic_init_qp_minus26 += 1;
        let b = encode(&pps);
        pps.pic_init_qp_minus26 += 1;
        let c = encode(&pps);
        let restored = [b, a, idr.clone()].concat();
        let replaced = [c, idr.clone()].concat();
        let session = single_video_file(entry, &[&idr, &restored, &replaced]);
        let frames = samples(&session);
        let config_id = |i: usize| session.mp4_record(frames[i].id).unwrap().config.unwrap();
        assert_eq!(config_id(0), config_id(1));
        assert_ne!(config_id(1), config_id(2));
        let changes = session.parameter_changes(frames[1].id);
        assert_eq!(changes.len(), 2);
        assert!(
            changes
                .iter()
                .all(|c| c.outcome == ParameterOutcome::Installed)
        );
        for (frame, index) in [(frames[1], 1), (frames[2], 0)] {
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let selected = session.parameter_activation(slice).unwrap().pps.unwrap();
            assert_eq!(selected.unit, Some(frame.sub_units[index]));
        }
        let configs = session.presentation().configurations();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1].units, [frames[2].sub_units[0]]);
        assert!(session.parameter_coverage().changes_complete());
    }

    #[test]
    fn restored_sps_remains_selected_but_does_not_cause_a_later_pps_publication() {
        let (entry, mut sps, mut pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let original = prefixed(&sps.try_to_nalu().unwrap().encode_to_bytes().unwrap());
        sps.level_idc += 1;
        let changed = prefixed(&sps.try_to_nalu().unwrap().encode_to_bytes().unwrap());
        pps.pic_init_qp_minus26 += 1;
        let update = prefixed(&pps.try_to_nalu().unwrap().encode_to_bytes().unwrap());
        for in_tail in [false, true] {
            let mut restored = [changed.clone(), original.clone(), idr.clone()].concat();
            let mut next = Vec::new();
            if in_tail {
                restored.extend_from_slice(&update);
            } else {
                next.extend_from_slice(&update);
            }
            next.extend_from_slice(&idr);
            let session = single_video_file(entry.clone(), &[&idr, &restored, &next]);
            let frames = samples(&session);
            let sps_unit = frames[1].sub_units[1];
            let pps_unit = if in_tail {
                frames[1].sub_units[3]
            } else {
                frames[2].sub_units[0]
            };
            let graph = session.presentation();
            assert_eq!(graph.configurations().len(), 2);
            let config = &graph.configurations()[1];
            assert_eq!(config.record, frames[2].id);
            assert_eq!(config.units, [pps_unit]);
            assert!(graph.action_for_unit(sps_unit).is_none());
            assert_eq!(
                graph.action_for_unit(pps_unit).unwrap().record,
                frames[2].id
            );
            let spans: Vec<_> = session
                .configuration_spans(config.id)
                .map(|s| s.range)
                .collect();
            assert_eq!(
                spans,
                [session.sub_unit(pps_unit).unwrap().byte_range.clone()]
            );
            for frame in &frames[1..] {
                let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
                let selected = session.parameter_activation(slice).unwrap();
                assert_eq!(selected.sps.unwrap().unit, Some(sps_unit));
            }
        }
    }

    #[test]
    fn incomplete_hevc_dependencies_stay_pending_until_a_record_can_be_built() {
        use codec_hevc::params::{HevcPps, HevcPpsId, HevcSpsId};

        let (entry, sps, idr) = hev1_fixture();
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(1).unwrap(),
            sps_id: HevcSpsId::try_new(1).unwrap(),
            ..Default::default()
        }
        .to_nalu()
        .encode_to_bytes()
        .unwrap();
        let pending = [prefixed(&pps), idr.to_vec()].concat();
        let completed = [prefixed(&sps), idr.to_vec()].concat();
        let session = single_video_file(entry, &[&idr, &pending, &idr, &completed]);
        let frames = samples(&session);
        let configs = session.presentation().configurations();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1].record, frames[3].id);
        assert_eq!(
            configs[1].units,
            [frames[1].sub_units[0], frames[3].sub_units[0]]
        );
    }

    #[test]
    fn a_later_mdat_can_claim_a_tail_without_rewriting_the_published_snapshot() {
        use analyzer_inputs::{
            ByteSource, SessionBuilder, SessionOrigin, formats,
            ingest::{
                IngestDraft,
                mp4::{Mp4Stream, push_box},
            },
        };
        use mp4_formats::header::parse_child_boxes;

        let (entry, _, mut pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        pps.pic_init_qp_minus26 += 1;
        let pps = prefixed(&pps.try_to_nalu().unwrap().encode_to_bytes().unwrap());
        let first = [idr.clone(), pps].concat();
        let first_box = encode_raw_box(FourCC::MDAT, &first).unwrap();
        let (movie, _) = video_layout(entry, &[&first, &idr], |table| {
            table.stsc.entries[0].samples_per_chunk = 1;
            table.stco.offsets = vec![0, first_box.len() as u64];
        });
        let mut wire = build_mp4(&movie, &first).to_vec();
        wire.extend(encode_raw_box(FourCC::MDAT, &idr).unwrap());
        let wire = Bytes::from(wire);
        let full = Inputs::from_bytes("whole.mp4", wire.clone(), None).unwrap();
        let mut builder = SessionBuilder::new(formats::MP4, SessionOrigin::LiveTransport);
        let mut stream = Mp4Stream::default();
        let mut draft = IngestDraft::default();
        let mut snapshots = Vec::new();
        let mut start = 0;
        for child in parse_child_boxes(wire.clone()).unwrap() {
            let end = start + child.encode_to_bytes().unwrap().len();
            let source = ByteSource::from_bytes("live", wire.slice(..end));
            let kind = child.header.box_type;
            let id = push_box(&mut draft, kind.0, start..end, 0);
            stream
                .index_box(&mut draft, &source, id, None, &mut ())
                .unwrap();
            if kind == FourCC::MDAT {
                snapshots.push(builder.snapshot_appended(source, &mut draft).unwrap());
            }
            start = end;
        }
        let [before, after] = snapshots.as_slice() else {
            panic!("expected two mdats")
        };
        let earlier = samples(before);
        assert_eq!(earlier.len(), 1);
        let tail = earlier[0].sub_units[1];
        let declaration = before.parameter_declarations(earlier[0].id).unwrap()[0];
        assert_eq!(declaration.unit, Some(tail));
        assert!(before.parameter_users(declaration).is_none());
        assert!(before.presentation().action_for_unit(tail).is_none());
        assert_eq!(before.presentation().configurations().len(), 1);
        let second = samples(after)[1];
        let slice = second.sub_units[0];
        assert_eq!(
            after.parameter_activation(slice).unwrap().pps,
            Some(declaration)
        );
        assert_eq!(
            after.parameter_activation(slice),
            full.parameter_activation(slice)
        );
        assert!(
            after
                .parameter_users(declaration)
                .unwrap()
                .iter()
                .copied()
                .eq([slice])
        );
        assert_eq!(
            after.presentation().action_for_unit(tail).unwrap().record,
            second.id
        );
        assert!(
            after
                .presentation()
                .configurations()
                .iter()
                .eq(full.presentation().configurations().iter())
        );
    }

    fn high_444_pair(mut sps: Sps, mut pps: Pps, id: u8) -> (Bytes, Bytes) {
        use wire_codec::{BitEncode, BitWrite, MsbBitWriter};

        let high = wire_codec::nalu::split_annexb_nalus(Bytes::from_static(include_bytes!(
            "../../decode/tests/pq-avc.h264"
        )));
        let mut profile = Sps::from_complete_ebsp(&high[0][NalUnit::HEADER_LEN..])
            .unwrap()
            .profile_idc_related
            .unwrap();
        profile.chroma_format_idc = ChromaFormatIdc::Chroma444;
        profile.separate_colour_plane_flag = Some(false);
        sps.profile_idc = 244;
        sps.profile_idc_related = Some(profile);
        sps.seq_parameter_set_id = id;
        let sps = sps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        pps.pic_parameter_set_id = id;
        pps.seq_parameter_set_id = id;
        pps.more_data = None;
        let mut bits = MsbBitWriter::new();
        pps.encode_bits(&mut bits).unwrap();
        bits.write_bit(true); // transform_8x8_flag
        bits.write_bit(true); // pic_scaling_matrix_present_flag
        bits.write_bits(12, 0).unwrap(); // twelve 4:4:4 scaling list flags
        bits.write_se(2).unwrap();
        bits.write_rbsp_trailing_bits();
        let pps = [&[0x68][..], &bits.into_ebsp_bytes()].concat();
        (sps, pps.into())
    }

    fn assert_444_pps_inspection(session: &AnalysisSession, frame: &MediaFrame, index: usize) {
        assert!(!frame.is_corrupted);
        for anchor in [
            EntityAnchor::SubUnit(frame.sub_units[index]),
            EntityAnchor::Frame(frame.id),
        ] {
            let stack = session.resolve_lineage(anchor);
            let view = inspect_lineage_node(session, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(
                view.tree
                    .find_by_path("second_chroma_qp_index_offset")
                    .map(|n| &n.value),
                Some(&SyntaxValue::Int(2)),
                "{anchor:?}: {:?}",
                view.tree.diagnostics
            );
        }
    }

    #[test]
    fn avc3_prefix_pps_uses_the_last_sps_in_its_batch() {
        let (entry, mut sps, pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        sps.seq_parameter_set_id = 1;
        let earlier = sps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let (last, pps) = high_444_pair(sps, pps, 1);
        let sample = [
            prefixed(&earlier),
            prefixed(&pps),
            prefixed(&last),
            idr.clone(),
        ]
        .concat();
        let session = single_video_file(entry, &[&idr, &sample, &idr]);
        assert_444_pps_inspection(&session, samples(&session)[1], 1);
    }

    #[test]
    fn avc3_tail_pps_inspection_uses_the_sps_from_its_own_batch() {
        let (entry, sps, pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let (sps, pps) = high_444_pair(sps, pps, 1);
        for (first, second, pps_index) in [(&pps, &sps, 1), (&sps, &pps, 2)] {
            let sample = [idr.clone(), prefixed(first), prefixed(second)].concat();
            let session = single_video_file(entry.clone(), &[&idr, &sample, &idr]);
            let frames = samples(&session);
            let frame = frames[1];
            let unit = frame.sub_units[pps_index];
            let current = session.avc_decoder_parameters(frame.id).unwrap();
            assert!(current.decoder_ebsp(1).is_none());
            let next = session.avc_decoder_parameters(frames[2].id).unwrap();
            assert_eq!(next.decoder_ebsp(1), Some((&sps[1..], &pps[1..])));
            assert_444_pps_inspection(&session, frame, pps_index);
            let sets = session.avc_parameter_sets(unit).unwrap();
            let parsed = sets
                .inspect_pps(pps.slice(NalUnit::HEADER_LEN..))
                .parsed
                .unwrap();
            assert_eq!(parsed.more_data.unwrap().second_chroma_qp_index_offset, 2);
            let encoded = analyzer_inputs::avc_units(&session, frame.id)
                .unwrap()
                .nth(pps_index)
                .unwrap()
                .unwrap();
            assert!(std::ptr::eq(encoded.parameters, sets));
        }
    }

    #[test]
    fn avc3_tail_pps_inspection_survives_omission_but_not_a_failed_transaction() {
        use mp4_adapter::demux::SampleParameters;

        let (entry, sps, pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let original = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let (sps, pps) = high_444_pair(sps, pps, 0);
        let mut sample = prefixed(&original).repeat(SampleParameters::MAX_CHANGES);
        sample.extend_from_slice(&idr);
        sample.extend(prefixed(&pps));
        sample.extend(prefixed(&sps));
        sample.extend_from_slice(&idr);
        let mut failed = sample.clone();
        failed.extend(prefixed(&[0x68]));
        let session = single_video_file(entry, &[&idr, &failed, &sample, &idr]);
        let frames = samples(&session);
        let rejected = frames[1];
        assert!(rejected.is_corrupted);
        assert!(session.parameter_changes(rejected.id).is_empty());
        let frame = frames[2];
        let n = SampleParameters::MAX_CHANGES;
        assert_eq!(session.parameter_changes(frame.id).len(), n);
        // The chroma change invalidates PPS 0 before installing SPS 0 and PPS 0.
        assert_eq!(session.parameter_coverage().omitted_changes, 3);
        for index in [n, n + 3] {
            let sets = session.avc_parameter_sets(frame.sub_units[index]).unwrap();
            assert_eq!(sets.decoder_ebsp(0).unwrap().1, &original[1..]);
        }
        let unit = frame.sub_units[n + 1];
        let sets = session.avc_parameter_sets(unit).unwrap();
        assert_eq!(sets.decoder_ebsp(0), Some((&sps[1..], &pps[1..])));
        let stack = session.resolve_lineage(EntityAnchor::SubUnit(unit));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        assert_eq!(
            view.tree
                .find_by_path("second_chroma_qp_index_offset")
                .unwrap()
                .value,
            SyntaxValue::Int(2)
        );
        let invalid = rejected.sub_units[n + 1];
        let previous = session.avc_parameter_sets(invalid).unwrap();
        assert_eq!(previous.decoder_ebsp(0).unwrap().1, &original[1..]);
    }

    #[test]
    fn consecutive_tails_resolve_to_the_pps_from_the_previous_sample() {
        let (entry, _, mut pps, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let mut tail = || {
            pps.pic_init_qp_minus26 += 1;
            let nal = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
            [idr.clone(), prefixed(&nal)].concat()
        };
        let session = single_video_file(entry, &[&idr, &tail(), &tail(), &idr]);
        let frames = samples(&session);
        let configs = session.presentation().configurations();
        assert_eq!(configs.len(), 3);
        for i in [1, 2] {
            let pps = session.sub_unit(frames[i].sub_units[1]).unwrap();
            let [change] = session.parameter_changes(frames[i].id) else {
                panic!("one tail change expected")
            };
            assert_eq!(change.phase, ParameterPhase::Tail);
            assert_eq!(change.outcome, ParameterOutcome::Installed);
            assert_eq!(change.unit, Some(pps.id));
            assert_eq!(change.ordinal, 1);
            let slice = frames[i + 1].sub_units[0];
            let active = session.parameter_activation(slice).unwrap();
            assert_eq!(active.pps.unwrap().unit, Some(pps.id));
            let spans: Vec<_> = session
                .configuration_spans(configs[i].id)
                .map(|s| s.range)
                .collect();
            assert_eq!(spans, std::slice::from_ref(&pps.byte_range));
        }
    }

    #[test]
    fn moving_a_pps_across_the_sample_boundary_preserves_the_complementary_fields() {
        let bytes = Bytes::from_static(include_bytes!("../../decode/tests/paff-pps.mp4"));
        let before = Inputs::from_bytes("prefix.mp4", bytes.clone(), None).unwrap();
        let fields = samples(&before);
        let pps = before.sub_unit(fields[1].sub_units[0]).unwrap();
        let moved = u32::try_from(pps.byte_range.end - fields[1].payload_range.start).unwrap();
        assert_eq!(moved, 10);
        // Keep every byte in mdat intact. Move the leading length-prefixed
        // PPS of field two to the end of field one using only two stsz rows.
        let at = bytes
            .windows(4)
            .position(|tag| tag == FourCC::STSZ.0)
            .unwrap()
            + 4;
        let (mut table, _) = SampleSizeBox::decode_prefix(bytes.slice(at..)).unwrap();
        let SampleSizeMode::Variable(sizes) = &mut table.mode else {
            unreachable!()
        };
        sizes[0] += moved;
        sizes[1] -= moved;
        let table = table.encode_to_bytes().unwrap();
        let mut modified = bytes.to_vec();
        modified[at..at + table.len()].copy_from_slice(&table);
        let after = Inputs::from_bytes("tail.mp4", modified.into(), None).unwrap();
        let shifted = samples(&after);
        assert_eq!(shifted.len(), fields.len());
        for (old, new) in fields.iter().zip(&shifted) {
            assert_eq!(
                before.mp4_record(old.id).unwrap().source.generation,
                after.mp4_record(new.id).unwrap().source.generation
            );
            assert!(config(&before, old.id).same_decoder_config(config(&after, new.id)));
        }
        let graph = after.presentation();
        assert_eq!(graph.pictures().len(), 2);
        assert_eq!(graph.displays().len(), 2);
        let (pairs, unpaired) = shifted.as_chunks::<2>();
        assert!(unpaired.is_empty());
        for pair in pairs {
            assert_eq!(graph.continuation_of(pair[1]), Some(pair[0].id));
            assert_eq!(
                after.picture_references(pair[0].id).unwrap().slices.len(),
                2
            );
        }
        let spans: Vec<_> = after
            .configuration_spans(graph.configurations()[1].id)
            .map(|s| s.range)
            .collect();
        assert_eq!(spans, std::slice::from_ref(&pps.byte_range));
    }
}

fn alternate_slots(stbl: &mut SampleTableBox, second: SampleEntry) {
    let SampleSizeMode::Variable(sizes) = &stbl.stsz.mode else {
        unreachable!()
    };
    stbl.stsd.entries.push(second);
    stbl.stsc.entries.clear();
    stbl.stco.offsets.clear();
    let mut offset = 0;
    for (i, size) in sizes.iter().enumerate() {
        stbl.stsc.entries.push(StscEntry {
            first_chunk: NonZeroU32::new(i as u32 + 1).unwrap(),
            samples_per_chunk: 1,
            sample_description_index: NonZeroU32::new(1 + i as u32 % 2).unwrap(),
        });
        stbl.stco.offsets.push(offset);
        offset += u64::from(*size);
    }
}

// Two mp4v descriptions can name different coding families even when the
// first four bytes of each sample agree (sequence header versus GOV).
fn mp4v_entry(oti: ObjectTypeIndication, config: Option<&'static [u8]>) -> SampleEntry {
    let mut esds = EsdsBox::decode_exact(
        &b"\0\0\0\0\x03\x15\0\x01\0\x04\x0d\x20\x11\0\0\0\0\0\0\0\0\0\0\0\x06\x01\x02"[..],
    )
    .unwrap();
    let dc = esds.es_descriptor.decoder_config.as_mut().unwrap();
    dc.object_type_indication = oti;
    dc.decoder_specific_info = config.map(Bytes::from_static);
    SampleEntry::Mp4v {
        visual: VisualSampleEntryHeader::new(160, 96),
        esds,
        pasp: None,
        btrt: None,
        visual_ext: Default::default(),
    }
}

// Independently generated FFmpeg headers. Start code 0xb3 is a sequence
// header in H.262 and a GOV in Part 2. A slice is never needed to inspect it.
const H262_SEQUENCE: &[u8] =
    b"\0\0\x01\xb3\x0a\0\x60\x12\xff\xff\xe0\x18\0\0\x01\xb5\x14\x8a\0\x01\0\x01";
const VISUAL_VOL: &[u8] = b"\0\0\x01\x20\x08\xd4\x8d\x08\0\x65\x05\x04\x0c\x14\x18\x3f";
const VISUAL_P: &[u8] = b"\0\0\x01\xb6\x53\xe0\xa4\x29";

#[test]
fn mp4v_h262_description_changes_never_reuse_references_or_an_unselected_sequence() {
    use analyzer_inputs::indexed_h262_sample;
    use mp4_formats::descriptors::ObjectTypeIndication::Mpeg2VisualMain;
    const SEQUENCE: &[u8] =
        b"\0\0\x01\xb3\x01\0\x10\x13\xff\xff\xe0\x18\0\0\x01\xb5\x14\x8a\0\x01\0\0";
    const INTRA:&[u8]=b"\0\0\x01\0\0\x0f\xff\xf8\0\0\x01\xb5\x8f\xff\xf3\x41\x80\0\0\x01\x01\x1b\xf8\xfd\xf4\x0b\xcf\xdf\x40\xbe\x66\xfa\x88";
    const PREDICTED:&[u8]=b"\0\0\x01\0\0\xd7\xff\xfb\x80\0\0\x01\xb5\x81\x1f\xf3\x41\x80\0\0\x01\x01\x1a\x98\0\x45\0\x11\x40\x04\x50\x01\x14\x02\x08\x01\xcc";
    let entry = |config| {
        let mut slot = mp4v_entry(Mpeg2VisualMain, config);
        if let SampleEntry::Mp4v { visual, .. } = &mut slot {
            *visual = VisualSampleEntryHeader::new(16, 16);
        }
        slot
    };
    for initialized in [false, true] {
        let s = video_file(entry(Some(SEQUENCE)), &[INTRA, PREDICTED, INTRA], |stbl| {
            alternate_slots(stbl, entry(initialized.then_some(SEQUENCE)))
        });
        let pictures = s
            .frames
            .iter()
            .filter(|f| f.kind != FrameKind::Config)
            .collect::<Vec<_>>();
        let [a, b, c] = pictures.as_slice() else {
            panic!()
        };
        for f in [a, c] {
            let input = indexed_h262_sample(&s, f.id).unwrap();
            assert_eq!(input.replay_anchor(), Some(f.id));
            assert!(input.configuration().is_some());
            let selected = s.mp4_record(f.id).unwrap().config.unwrap();
            assert_eq!(
                s.presentation()
                    .sample_for_record(f.id)
                    .unwrap()
                    .configuration
                    .map(|id| s.presentation().configuration(id).unwrap().record),
                Some(selected)
            );
        }
        assert_ne!(
            s.mp4_record(a.id).unwrap().config,
            s.mp4_record(c.id).unwrap().config
        );
        assert!(!b.is_corrupted, "{}", b.summary);
        if initialized {
            assert_eq!(b.kind, FrameKind::VideoDelta);
            assert!(
                indexed_h262_sample(&s, b.id)
                    .unwrap()
                    .replay_anchor()
                    .is_none()
            );
        } else {
            assert_eq!(b.kind, FrameKind::Unit);
            assert!(indexed_h262_sample(&s, b.id).is_none());
            assert!(
                s.presentation()
                    .sample_for_record(b.id)
                    .unwrap()
                    .configuration
                    .is_none()
            );
        }
    }
}

fn assert_vop_context(
    s: &analyzer_inputs::AnalysisSession,
    f: &analyzer_inputs::MediaFrame,
    active: bool,
) {
    assert_eq!(
        f.kind,
        if active {
            FrameKind::VideoDelta
        } else {
            FrameKind::Unit
        }
    );
    assert_eq!(
        s.presentation().displays_for_record(f.id).count(),
        usize::from(active)
    );
    if active {
        let input = analyzer_inputs::indexed_visual_sample(s, f.id).unwrap();
        assert!(input.replay_anchor().is_none());
        assert_eq!(
            input
                .timeline()
                .configuration()
                .unwrap()
                .combined()
                .dimensions(),
            (160, 96)
        );
    }
    assert_eq!(f.sub_units.len(), 1);
    let unit = s.sub_units_of(f.id)[0];
    assert_eq!(unit.byte_range, f.payload_range);
    for anchor in [EntityAnchor::Frame(f.id), EntityAnchor::SubUnit(unit.id)] {
        let node = s.resolve_lineage(anchor);
        let view = inspect_lineage_node(s, node.active_node().unwrap()).unwrap();
        assert!(view.error_message.is_none(), "{:?}", view.error_message);
        assert_eq!(view.raw_bytes.as_ref(), VISUAL_P);
        let field = |key: &str| view.tree.nodes.iter().find(|n| n.name() == key);
        if active {
            let tick = field("vop_time_increment").unwrap();
            assert_eq!(tick.value, wire_codec::SyntaxValue::UInt(3));
            assert_eq!(tick.span.start, wire_codec::BitPos::new(4, 4));
            assert_eq!(tick.span.wire_bits(), 4);
            assert_eq!(
                view.tree.node_at_bit(tick.span.start),
                wire_codec::BitHit::Node(tick.id)
            );
            assert!(field("unparsed_bits").is_none());
        } else {
            let tail = field("unparsed_bits").unwrap();
            assert!(tail.is_opaque());
            assert_eq!(tail.span.byte_range(), 4..8);
            assert!(field("vop_time_increment").is_none());
        }
    }
}

#[test]
fn mp4v_reinspection_replays_the_selected_input_not_the_latest_layer() {
    use mp4_formats::descriptors::ObjectTypeIndication::Mpeg4Visual;
    let malformed = &VISUAL_VOL[..9];
    let entry = mp4v_entry(Mpeg4Visual, Some(VISUAL_VOL));
    let s = video_file(
        entry,
        &[
            VISUAL_P, VISUAL_P, malformed, VISUAL_P, VISUAL_VOL, VISUAL_P,
        ],
        |_| {},
    );
    assert_eq!(s.frames.len(), 7);
    let cfg = &s.frames[0];
    assert_eq!(cfg.kind, FrameKind::Config);
    assert_eq!(
        s.source.slice(cfg.payload_range.clone()).unwrap(),
        VISUAL_VOL
    );
    let packet = s.resolve_lineage(EntityAnchor::Packet(cfg.packet_ids[0]));
    let moov = inspect_lineage_node(&s, packet.active_node().unwrap()).unwrap();
    let vol = moov
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "vop_time_increment_resolution")
        .unwrap();
    assert_eq!(vol.value, wire_codec::SyntaxValue::UInt(12));
    let start = s.packet(cfg.packet_ids[0]).unwrap().byte_range.start;
    assert_eq!(
        vol.span.byte_range().start + start,
        cfg.payload_range.start + 7
    );
    assert!(s.frames[3].is_corrupted);
    assert!(
        s.frames[3].summary.contains("mpeg_video") || s.frames[3].summary.contains("wire"),
        "{}",
        s.frames[3].summary
    );
    let bad = s.resolve_lineage(EntityAnchor::SubUnit(s.frames[3].sub_units[0]));
    let view = inspect_lineage_node(&s, bad.active_node().unwrap()).unwrap();
    assert!(view.error_message.is_some());
    assert!(!view.tree.diagnostics.is_empty());
    assert_eq!(view.raw_bytes.as_ref(), malformed);
    for i in [6, 4, 2, 1, 4] {
        let f = &s.frames[i];
        let rec = s.mp4_record(f.id).unwrap();
        assert_eq!(rec.config, Some(cfg.id));
        assert_eq!(f.pts_ms, (i as i64 - 1) * 40);
        assert!(!f.is_corrupted);
        assert_vop_context(&s, f, i != 4);
    }
    assert_eq!(s.presentation().pictures().len(), 3);
    assert!(
        s.presentation()
            .sample_for_record(s.frames[6].id)
            .unwrap()
            .configuration
            .is_none()
    );
}

#[test]
fn mp4v_empty_decoder_specific_info_is_a_damaged_record_not_an_absent_one() {
    use mp4_formats::descriptors::ObjectTypeIndication::{Mpeg2VisualMain, Mpeg4Visual};
    for (oti, sample) in [(Mpeg4Visual, VISUAL_P), (Mpeg2VisualMain, H262_SEQUENCE)] {
        let s = video_file(mp4v_entry(oti, Some(&[])), &[sample], |_| {});
        assert_eq!(s.frames.len(), 2);
        let cfg = &s.frames[0];
        assert_eq!(cfg.kind, FrameKind::Config);
        assert!(cfg.is_corrupted && cfg.byte_range.is_empty());
        assert_eq!(
            s.mp4_descriptions(s.tracks[0].id)[0].record,
            Some(cfg.byte_range.clone())
        );
        assert_eq!(s.mp4_record(s.frames[1].id).unwrap().config, Some(cfg.id));
        assert!(!s.frames[1].is_corrupted);
        for anchor in [
            EntityAnchor::Frame(cfg.id),
            EntityAnchor::SubUnit(cfg.sub_units[0]),
        ] {
            let stack = s.resolve_lineage(anchor);
            let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
            assert!(view.raw_bytes.is_empty());
            assert!(
                view.error_message.is_some() && !view.tree.diagnostics.is_empty(),
                "{oti:?} {anchor:?}"
            );
        }
    }
}

#[test]
fn mp4v_empty_sample_keeps_sample_metadata_and_diagnosis_at_both_anchors() {
    use mp4_formats::descriptors::ObjectTypeIndication::Mpeg4Visual;
    let s = video_file(
        mp4v_entry(Mpeg4Visual, Some(VISUAL_VOL)),
        &[VISUAL_P, &[], VISUAL_P],
        |_| {},
    );
    assert_vop_context(&s, &s.frames[1], true);
    let f = &s.frames[2];
    assert!(f.is_corrupted && f.byte_range.is_empty(), "{f:?}");
    assert_vop_context(&s, &s.frames[3], false);
    for anchor in [
        EntityAnchor::Frame(f.id),
        EntityAnchor::SubUnit(f.sub_units[0]),
    ] {
        let stack = s.resolve_lineage(anchor);
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert!(view.raw_bytes.is_empty());
        assert!(
            view.error_message.is_some() && !view.tree.diagnostics.is_empty(),
            "{anchor:?}"
        );
        if matches!(anchor, EntityAnchor::Frame(_)) {
            assert!(view.tree.find_by_path("sample_description_index").is_some());
        }
    }
}

#[test]
fn mp4v_h262_repeated_description_headers_report_the_actual_picture_limit() {
    let entry = mp4v_entry(ObjectTypeIndication::Mpeg2VisualMain, None);
    let s = video_file(entry.clone(), &[H262_SEQUENCE, H262_SEQUENCE], |table| {
        alternate_slots(table, entry)
    });
    let caps = s.track_capabilities(s.tracks[0].id).unwrap();
    assert!(caps.demux_supported && caps.syntax_inspectable);
    assert!(!caps.indexed && !caps.preview_compatible);
    assert!(
        matches!(&caps.reason,Some(TrackCapabilityReason::PreviewLimit(limit)) if limit.kind().as_str()=="h262_no_picture"),
        "{:?}",
        caps.reason
    );
}

#[test]
fn mp4v_preserves_hard_limits_but_replaces_a_provisional_header_only_status() {
    use analyzer_inputs::codecs::{AV2, MPEG4_VISUAL};
    use mp4_formats::boxes::Av2SampleEntryKind::Au02;
    use mp4_formats::descriptors::ObjectTypeIndication::{Mpeg2VisualMain, Mpeg4Visual};
    let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
    for (a, p, codec) in [
        (av2_entry(Au02, vec![0, 0]), &gray[2..], AV2),
        (
            mp4v_entry(Mpeg2VisualMain, None),
            H262_SEQUENCE,
            MPEG4_VISUAL,
        ),
    ] {
        let b = mp4v_entry(Mpeg4Visual, Some(VISUAL_VOL));
        let s = video_file(a, &[p, VISUAL_P], |stbl| {
            alternate_slots(stbl, b);
        });
        let t = s.tracks[0].id;
        let caps = s.track_capabilities(t).unwrap();
        assert_eq!(s.indexed_samples(t), 1 + usize::from(codec == AV2));
        if codec == AV2 {
            assert!(!caps.preview_compatible);
            assert_eq!(
                caps.reason,
                Some(TrackCapabilityReason::NoPreviewDecoder { codec })
            );
        } else {
            assert!(caps.preview_compatible);
            assert!(caps.reason.is_none());
        }
    }
}

#[test]
fn mp4v_descriptions_remain_inspectable_without_media() {
    use mp4_formats::descriptors::ObjectTypeIndication::Mpeg4Visual;
    for declared in [false, true] {
        let samples = [VISUAL_P];
        let (movie, _) = video_layout(
            mp4v_entry(Mpeg4Visual, Some(VISUAL_VOL)),
            &samples[..usize::from(declared)],
            |_| {},
        );
        let s =
            analyzer_inputs::Inputs::from_bytes("empty.mp4", build_mp4(&movie, &[]), None).unwrap();
        let caps = s.track_capabilities(s.tracks[0].id).unwrap();
        assert!(
            caps.demux_supported
                && caps.syntax_inspectable
                && !caps.indexed
                && !caps.preview_compatible,
            "{caps:?}"
        );
        if declared {
            assert!(
                matches!(&caps.reason,Some(TrackCapabilityReason::PreviewLimit(limit)) if limit.kind().as_str()=="mpeg4_no_picture")
            );
        } else {
            assert_eq!(caps.reason, Some(TrackCapabilityReason::EmptyTrack));
        }
    }
}

#[test]
fn mp4v_an_in_band_vol_cannot_cross_a_no_dsi_slot_or_its_reselection() {
    use mp4_formats::descriptors::ObjectTypeIndication::Mpeg4Visual;
    let entry = || mp4v_entry(Mpeg4Visual, None);
    let s = video_file(entry(), &[VISUAL_VOL, VISUAL_P, VISUAL_P], |stbl| {
        alternate_slots(stbl, entry());
    });
    assert_eq!(s.frames.len(), 3);
    let mut generation = 0;
    for (i, f) in s.frames.iter().enumerate() {
        let rec = s.mp4_record(f.id).unwrap();
        assert!(rec.config.is_none());
        assert!(rec.source.generation > generation);
        generation = rec.source.generation;
        assert!(!f.is_corrupted);
        if i != 0 {
            assert_vop_context(&s, f, false);
        }
    }
}

#[test]
fn mp4v_picture_slots_keep_independent_preview_and_reference_contexts() {
    use mp4_formats::descriptors::ObjectTypeIndication::Mpeg4Visual;
    let idr = len_prefixed_idr();
    for first in [true, false] {
        let entry = mp4v_entry(Mpeg4Visual, Some(VISUAL_VOL));
        let (a, b, p, q) = if first {
            (entry, avc_entry(), VISUAL_P, idr.as_slice())
        } else {
            (avc_entry(), entry, idr.as_slice(), VISUAL_P)
        };
        let s = video_file(a, &[p, q, p], |stbl| alternate_slots(stbl, b));
        let t = s.tracks[0].id;
        let caps = s.track_capabilities(t).unwrap();
        assert!(
            caps.indexed && caps.preview_compatible && caps.syntax_inspectable,
            "{caps:?}"
        );
        assert!(caps.reason.is_none());
        assert_eq!(s.indexed_samples(t), 3);
        for f in s.frames.iter().filter(|f| {
            f.codec == analyzer_inputs::codecs::MPEG4_VISUAL && f.kind != FrameKind::Config
        }) {
            assert_vop_context(&s, f, true);
        }
    }
}

#[test]
fn mp4v_keeps_family_and_initialization_per_selected_slot() {
    use analyzer_inputs::codecs::{MPEG2_VIDEO, MPEG4_VISUAL};
    use mp4_formats::descriptors::ObjectTypeIndication::{Mpeg2VisualMain, Mpeg4Visual};
    let dsi = VISUAL_VOL;
    let first = H262_SEQUENCE;
    let second: &[u8] = b"\0\0\x01\xb3\0\x10\x07";
    for swap in [false, true] {
        let m2 = mp4v_entry(Mpeg2VisualMain, None);
        let m4 = mp4v_entry(Mpeg4Visual, Some(dsi));
        let (a, b, p, q, expected, other, oti) = if swap {
            (m4, m2, second, first, MPEG4_VISUAL, MPEG2_VIDEO, 0x20)
        } else {
            (m2, m4, first, second, MPEG2_VIDEO, MPEG4_VISUAL, 0x61)
        };
        let s = video_file(a, &[p, q, p], |stbl| alternate_slots(stbl, b));
        let t = &s.tracks[0];
        let info = t.container_info.as_ref().unwrap();
        assert_eq!(t.codec, expected);
        assert_eq!((t.width, t.height), (Some(160), Some(96)));
        assert_eq!(info.sample_entry_fourcc.as_deref(), Some("mp4v"));
        assert_eq!(info.esds_object_type_indication, Some(oti));
        let caps = s.track_capabilities(t.id).unwrap();
        assert!(
            caps.discovered
                && caps.syntax_inspectable
                && caps.demux_supported
                && !caps.indexed
                && !caps.preview_compatible,
            "{caps:?}"
        );
        let expected_limit = if swap {
            "mpeg4_no_picture"
        } else {
            "h262_no_picture"
        };
        assert!(
            matches!(&caps.reason, Some(TrackCapabilityReason::PreviewLimit(limit)) if limit.kind().as_str()==expected_limit),
            "{caps:?}"
        );
        assert_eq!(s.indexed_samples(t.id), 0);
        let desc = s.mp4_descriptions(t.id);
        assert_eq!(desc.len(), 2);
        let m2 = &desc[usize::from(swap)];
        let m4 = &desc[usize::from(!swap)];
        assert!(
            desc.iter()
                .all(|d| d.status == Mp4DescriptionStatus::Supported
                    && d.es.unwrap().stream_type == StreamType::VisualStream)
        );
        assert_eq!(m2.es.unwrap().object_type, Mpeg2VisualMain);
        assert!(m2.record.is_none());
        assert_eq!(m4.es.unwrap().object_type, Mpeg4Visual);
        let range = m4.record.clone().unwrap();
        assert!(m4.range.start <= range.start && m4.range.end >= range.end);
        assert_eq!(s.source.slice(range.clone()).unwrap(), dsi);
        assert_eq!(s.frames.len(), if swap { 5 } else { 4 });
        assert_eq!(s.presentation().actions().len(), if swap { 2 } else { 1 });
        assert!(s.presentation().actions().iter().all(|a| matches!(
            a.kind,
            analyzer_inputs::presentation::ActionKind::Configure(_)
        )));
        assert!(s.presentation().pictures().is_empty());
        assert!(s.presentation().displays().is_empty());
        let samples: Vec<_> = s
            .frames
            .iter()
            .filter(|f| f.kind != FrameKind::Config)
            .collect();
        let mut previous = None;
        for (i, (codec, payload)) in [(&expected, p), (&other, q), (&expected, p)]
            .into_iter()
            .enumerate()
        {
            let f = samples[i];
            let r = s.mp4_record(f.id).unwrap();
            assert_eq!(r.source.description_index, if i == 1 { 2 } else { 1 });
            assert!(r.source.generation > previous.unwrap_or(0));
            previous = Some(r.source.generation);
            if *codec == MPEG4_VISUAL {
                let cfg = s.frame(r.config.unwrap()).unwrap();
                assert_eq!(cfg.kind, FrameKind::Config);
                assert_eq!(cfg.payload_range, range);
                assert_eq!(cfg.codec, MPEG4_VISUAL);
                assert_eq!(
                    s.mp4_record(cfg.id).unwrap().source.generation,
                    r.source.generation
                );
                assert_eq!(cfg.sub_units.len(), 1);
                assert!(s.mp4_config(f.id).is_none());
            } else {
                assert!(r.config.is_none());
            }
            assert_eq!(&f.codec, codec);
            assert_eq!(f.pts_ms, 40 * i as i64);
            assert_eq!(f.kind, FrameKind::Unit);
            assert_eq!(f.sub_units.len(), 1);
            assert!(!f.is_corrupted, "{}", f.summary);
            let u = s.sub_units_of(f.id)[0];
            assert_eq!(u.byte_range, f.payload_range);
            let node = s.resolve_lineage(EntityAnchor::SubUnit(u.id));
            let view = inspect_lineage_node(&s, node.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            if *codec == MPEG2_VIDEO {
                let w = view
                    .tree
                    .find_by_path("unit[0].sequence_header.horizontal_size_value")
                    .unwrap();
                assert_eq!(w.span.wire_bits(), 12);
                assert_eq!(w.value, wire_codec::SyntaxValue::UInt(160));
            } else {
                assert!(
                    view.tree
                        .find_by_path("unit[0].group_of_vop.time_code_seconds")
                        .is_some()
                );
            }
            assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), payload);
        }
    }
}

#[test]
fn mp4v_invalid_and_external_slots_cannot_steal_their_neighbours_configuration() {
    use analyzer_inputs::codecs::MPEG2_VIDEO;
    let sample: &[u8] = b"\0\0\x01\xb3";
    let a = mp4v_entry(ObjectTypeIndication::Mpeg2VisualMain, None);
    let mut b = mp4v_entry(ObjectTypeIndication::Mpeg4Visual, Some(b"\0\0\x01\xb0"));
    let (movie, payload) = video_layout(a.clone(), &[sample; 3], |stbl| {
        alternate_slots(stbl, b.clone())
    });
    let mut data = build_mp4(&movie, &payload).to_vec();
    let second = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"esds")
        .nth(1)
        .unwrap()
        .0;
    data[second + 8] = 0; // Not an ES_Descriptor.
    let s = analyzer_inputs::Inputs::from_bytes("bad-slot.mp4", data.into(), None).unwrap();
    let desc = s.mp4_descriptions(s.tracks[0].id);
    assert_eq!(desc.len(), 2);
    assert_eq!(desc[1].status, Mp4DescriptionStatus::Invalid);
    assert!(desc[1].es.is_none() && desc[1].record.is_none());
    assert_eq!(s.frames.len(), 3);
    assert_eq!(s.frames[0].codec, MPEG2_VIDEO);
    assert!(matches!(s.frames[1].codec, CodecKind::Unknown(_)));
    assert_eq!(s.frames[2].codec, MPEG2_VIDEO);
    let SampleEntry::Mp4v { visual, .. } = &mut b else {
        unreachable!()
    };
    visual.data_reference_index = 2;
    let s = video_file(a, &[sample; 3], |stbl| alternate_slots(stbl, b));
    let desc = s.mp4_descriptions(s.tracks[0].id);
    assert_eq!(desc[1].status, Mp4DescriptionStatus::NonLocal);
    assert_eq!(s.frames.len(), 2);
    assert!(s.frames.iter().all(|f| f.codec == MPEG2_VIDEO));
    assert_eq!(s.frames[1].pts_ms, 80);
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
            alternate_slots(stbl, b);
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

mod duration_evidence {
    use super::*;
    use analyzer_inputs::{
        ByteSource, SessionBuilder, SessionOrigin, formats,
        ingest::{
            IngestDraft,
            mp4::{Mp4DurationSource, Mp4Stream, push_box},
        },
    };
    use mp4_formats::{
        boxes::{MovieFragmentBox, TrackRunBox, TrunSample},
        header::parse_child_boxes,
    };

    fn fixture(default: Option<u32>) -> (Vec<u8>, MovieFragmentBox) {
        let wire = audio_fragment(aac_entry(2, &[0x11, 0x90]));
        let boxes = parse_child_boxes(wire.into()).unwrap();
        let payload = |kind| {
            boxes
                .iter()
                .find(|b| b.header.box_type == kind)
                .unwrap()
                .payload
                .clone()
        };
        let mut movie = MovieBox::decode_exact(payload(FourCC::MOOV)).unwrap();
        let trex = &mut movie.mvex.as_mut().unwrap().trexs;
        if let Some(ticks) = default {
            trex[0].default_sample_duration = ticks;
        } else {
            trex.clear();
        }
        let moof = MovieFragmentBox::decode_exact(payload(FourCC::MOOF)).unwrap();
        (build_mp4(&movie, &[]).to_vec(), moof)
    }

    fn run(offset: i32, durations: &[Option<u32>]) -> TrackRunBox {
        TrackRunBox {
            full_header: FullBoxHeader::new(0, 0),
            data_offset: Some(offset),
            first_sample_flags: None,
            sample_count: durations.len() as u32,
            samples: durations
                .iter()
                .map(|&duration| TrunSample {
                    duration,
                    size: Some(4),
                    ..Default::default()
                })
                .collect(),
        }
    }

    fn append(bytes: &mut Vec<u8>, mut moof: MovieFragmentBox, count: usize) {
        // Test vectors specify offsets relative to the mdat payload.
        let base = encode_box(FourCC::MOOF, &moof).unwrap().len() as i32 + 8;
        for traf in &mut moof.trafs {
            for run in &mut traf.truns {
                *run.data_offset.as_mut().unwrap() += base;
            }
        }
        bytes.extend(encode_box(FourCC::MOOF, &moof).unwrap());
        bytes
            .extend(encode_raw_box(FourCC::MDAT, &[0x21, 0x10, 0x04, 0x60].repeat(count)).unwrap());
    }

    #[test]
    fn equal_values_keep_the_actual_declaration_across_sorting_skips_and_reinitialization() {
        use Mp4DurationSource::{Tfhd, Trex, Trun};
        let (init, mut moof) = fixture(Some(1024));
        let mut wire = init.clone();
        let mut inherited = moof.trafs[0].clone();
        inherited.truns = vec![run(16, &[None])];
        let mut skipped = inherited.clone();
        skipped.tfhd.track_id += 10;
        skipped.truns = vec![run(0, &[Some(1024)])];
        let mut later = inherited.clone();
        later.tfdt.as_mut().unwrap().base_media_decode_time = 2048;
        later.tfhd.default_sample_duration = Some(1024);
        later.truns = vec![
            run(4, &[None]),
            run(8, &[Some(0), Some(1024)]),
            run(-1, &[None]), // Starts inside the mdat header and never becomes a frame.
        ];
        moof.trafs = vec![skipped, later, inherited.clone()];
        append(&mut wire, moof.clone(), 5);
        inherited.truns = vec![run(0, &[None])];
        moof.trafs = vec![inherited];
        append(&mut wire, moof.clone(), 1);
        wire.extend(init);
        append(&mut wire, moof, 1);
        let session =
            analyzer_inputs::Inputs::from_bytes("choices.mp4", wire.into(), None).unwrap();
        let index = session.mp4_durations().unwrap();
        assert_eq!(index.omitted(), 0);
        let rows: Vec<_> = index.rows().collect();
        assert_eq!(rows.len(), 7);
        let moof = rows[0].moof;
        assert_eq!(index.fragment(moof).len(), 5);
        assert!(index.row(moof, 0, 0, 0).is_none());
        let tfhd = Tfhd { moof, traf: 1 };
        let trex = Trex {
            init: rows[0].init,
            trex: 0,
        };
        assert_eq!(rows[0].source, Some(tfhd));
        assert_eq!(rows[0].ticks, Some(1024));
        assert_eq!(rows[1].ticks, Some(0));
        assert_eq!(rows[1].dts_ticks, rows[2].dts_ticks);
        assert_eq!(rows[2].ticks, Some(1024));
        for sample in 0..2 {
            let source = Trun {
                moof,
                traf: 1,
                run: 1,
                sample,
            };
            assert_eq!(index.uses(source).collect::<Vec<_>>(), [rows[sample + 1]]);
        }
        assert_eq!(
            index
                .uses(Trun {
                    moof,
                    traf: 1,
                    run: 0,
                    sample: 0
                })
                .count(),
            0
        );
        assert_eq!(index.uses(tfhd).collect::<Vec<_>>(), [rows[0], rows[3]]);
        assert_eq!(
            index.users(tfhd).collect::<Vec<_>>(),
            [rows[0].frame.unwrap()]
        );
        assert_eq!(rows[3].layout_error, None);
        assert_eq!(rows[3].frame, None);
        assert_eq!(rows[4].ticks, Some(1024));
        assert!(rows[4].frame.unwrap() < rows[0].frame.unwrap());
        assert_ne!(rows[4].moof, rows[5].moof);
        assert_eq!(index.uses(trex).collect::<Vec<_>>(), [rows[4], rows[5]]);
        assert_ne!(rows[6].init, rows[5].init);
        assert_eq!(
            index.uses(rows[6].source.unwrap()).collect::<Vec<_>>(),
            [rows[6]]
        );
        for row in rows {
            assert_eq!(
                index.row(row.moof, row.traf, row.run, row.sample),
                Some(row)
            );
            if let Some(id) = row.frame {
                assert_eq!(index.sample(id), Some(row));
                let record = session.mp4_record(id).unwrap();
                assert_eq!(record.init, row.init);
                assert_eq!(record.clock().unwrap().duration, row.ticks.unwrap());
                assert_eq!(
                    session.frame(id).unwrap().payload_range.start as u64,
                    row.file_offset.unwrap()
                );
            }
        }
        for frame in session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Config)
        {
            assert!(index.sample(frame.id).is_none());
        }
    }

    #[test]
    fn non_local_rows_and_reversed_mdat_arrivals_keep_their_original_positions() {
        use mp4_formats::boxes::{DataEntryUrlBox, DataInformationBox, DataReferenceEntry};
        let (init, mut moof) = fixture(Some(1024));
        let moov = parse_child_boxes(init.into()).unwrap().pop().unwrap();
        let mut movie = MovieBox::decode_exact(moov.payload).unwrap();
        let minf = &mut movie.tracks[0].mdia.minf;
        let mut refs = DataInformationBox::self_contained();
        refs.dref
            .entries
            .push(DataReferenceEntry::Url(DataEntryUrlBox {
                full_header: FullBoxHeader::new(0, 0),
                location: "alternate.m4a".into(),
            }));
        minf.dinf = Some(refs);
        let mut external = minf.stbl.stsd.entries[0].clone();
        let SampleEntry::Mp4a { audio, .. } = &mut external else {
            unreachable!()
        };
        audio.data_reference_index = 2;
        minf.stbl.stsd.entries.push(external);

        let mut wire = build_mp4(&movie, &[]).to_vec();
        let mut remote = moof.trafs[0].clone();
        remote.tfhd.sample_description_index = Some(2);
        remote.truns = vec![run(0, &[None])];
        // The first local sample belongs to the second mdat. The second
        // shares a byte coordinate with the excluded external sample.
        moof.trafs[0].truns = vec![run(12, &[None]), run(0, &[None])];
        moof.trafs.insert(0, remote);
        append(&mut wire, moof, 1);
        wire.extend(encode_raw_box(FourCC::MDAT, &[0x21, 0x10, 0x04, 0x60]).unwrap());
        let session = analyzer_inputs::Inputs::from_bytes("split.mp4", wire.into(), None).unwrap();
        let index = session.mp4_durations().unwrap();
        let rows: Vec<_> = index.rows().collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].file_offset, rows[2].file_offset);
        assert_eq!(rows[0].layout_error, None);
        assert_eq!(rows[0].frame, None);
        let first = rows[1].frame.unwrap();
        let second = rows[2].frame.unwrap();
        assert!(second < first);
        assert_eq!(index.sample(first), Some(rows[1]));
        assert_eq!(index.sample(second), Some(rows[2]));
        let source = rows[0].source.unwrap();
        assert_eq!(index.uses(source).count(), 3);
        assert_eq!(index.users(source).collect::<Vec<_>>(), [first, second]);
    }

    #[test]
    fn missing_duration_and_lost_clock_retain_distinct_rows_until_tfdt_recovers() {
        let (mut wire, mut moof) = fixture(None);
        let first = &mut moof.trafs[0];
        first.truns = vec![run(0, &[None]), run(4, &[Some(0)])];
        let mut recovered = first.clone();
        recovered.tfdt.as_mut().unwrap().base_media_decode_time = 200;
        recovered.tfhd.default_sample_duration = Some(0);
        recovered.truns = vec![run(8, &[None])];
        moof.trafs.push(recovered);
        append(&mut wire, moof, 3);
        let session = analyzer_inputs::Inputs::from_bytes("lost.mp4", wire.into(), None).unwrap();
        let index = session.mp4_durations().unwrap();
        let rows: Vec<_> = index.rows().collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].source, None);
        assert_eq!(rows[0].ticks, None);
        assert_eq!(rows[0].layout_error, Some("missing sample duration"));
        assert_eq!(rows[1].ticks, Some(0));
        assert_eq!(rows[1].dts_ticks, None);
        assert_eq!(
            rows[1].layout_error,
            Some("unresolved or overflowing decode time")
        );
        let source = rows[1].source.unwrap();
        assert_eq!(index.uses(source).collect::<Vec<_>>(), [rows[1]]);
        assert_eq!(index.users(source).count(), 0);
        assert!(rows[..2].iter().all(|row| row.frame.is_none()));
        assert_eq!(rows[2].dts_ticks, Some(200));
        assert_eq!(rows[2].ticks, Some(0));
        assert_eq!(index.sample(rows[2].frame.unwrap()), Some(rows[2]));
    }

    #[test]
    fn a_late_file_only_configuration_is_never_the_duration_consumer() {
        // The AAC payload is invalid for this dec3, but a physical sample
        // still exists and gets a separate record after the configuration.
        let session = analyzer_inputs::Inputs::from_bytes(
            "damaged.mp4",
            audio_fragment(eac3_entry()).into(),
            None,
        )
        .unwrap();
        let index = session.mp4_durations().unwrap();
        let frames = session.track_frames(TrackId(0));
        assert_eq!(frames.len(), 2);
        let (config, sample) = (frames[0], frames[1]);
        assert_eq!(session.frame(config).unwrap().kind, FrameKind::Config);
        assert!(session.frame(sample).unwrap().is_corrupted);
        assert!(index.sample(config).is_none());
        assert_eq!(index.rows().len(), 1);
        let row = index.sample(sample).unwrap();
        assert_eq!(row.frame, Some(sample));
        assert_eq!(row.layout_error, None);
        assert_eq!(
            index.users(row.source.unwrap()).collect::<Vec<_>>(),
            [sample]
        );
    }

    #[test]
    fn appending_mdat_and_another_moof_preserves_previously_published_evidence() {
        let (mut wire, mut moof) = fixture(Some(1024));
        moof.trafs[0].truns = vec![run(0, &[None])];
        append(&mut wire, moof.clone(), 1);
        append(&mut wire, moof, 1);
        let bytes = Bytes::from(wire);
        let mut stream = Mp4Stream::default();
        let mut builder = SessionBuilder::new(formats::MP4, SessionOrigin::LiveTransport);
        let mut snapshots = Vec::new();
        let mut draft = IngestDraft::default();
        let mut start = 0;
        for child in parse_child_boxes(bytes.clone()).unwrap() {
            let kind = child.header.box_type;
            let end = start + child.encode_to_bytes().unwrap().len();
            let source = ByteSource::from_bytes("live", bytes.slice(..end));
            let id = push_box(&mut draft, kind.0, start..end, 0);
            stream
                .index_box(&mut draft, &source, id, None, &mut ())
                .unwrap();
            start = end;
            if kind == FourCC::MDAT {
                // The new frame also links back to an already published moof.
                builder.mark_prefix_changed();
            }
            snapshots.push(builder.snapshot_appended(source, &mut draft).unwrap());
        }
        let [_, init, before, first, second, complete] = snapshots.as_slice() else {
            panic!()
        };
        assert!(init.mp4_durations().is_none());
        let pending = before.mp4_durations().unwrap().rows().next().unwrap();
        let source = pending.source.unwrap();
        assert_eq!(pending.frame, None);
        assert_eq!(before.mp4_durations().unwrap().users(source).count(), 0);
        let first = first.mp4_durations().unwrap();
        let second = second.mp4_durations().unwrap();
        let complete = complete.mp4_durations().unwrap();
        assert_eq!(first.uses(source).count(), 1);
        assert_eq!(first.users(source).count(), 1);
        assert_eq!(second.uses(source).count(), 2);
        assert_eq!(second.users(source).count(), 1);
        assert_eq!(complete.users(source).count(), 2);
        let new = complete.users(source).last().unwrap();
        assert!(first.sample(new).is_none());
        assert!(second.sample(new).is_none());
        assert_eq!(complete.sample(new), complete.rows().last());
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
    for entry in [aac_entry(2, &[0x11, 0x90]), eac3_entry()] {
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

fn quicktime_movie(
    entry: SampleEntry,
    handler: HandlerType,
    samples: &[&[u8]],
) -> analyzer_inputs::AnalysisSession {
    let SampleEntry::QuickTimeVideo { visual, .. } = &entry else {
        panic!()
    };
    let payload = samples.concat();
    let sizes = samples.iter().map(|s| s.len() as u32).collect();
    let duration = 40 * samples.len() as u64;
    let mut movie = MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_video(1, visual.width, visual.height, duration),
            handler,
            "QuickTime Video",
            *b"und",
            1000,
            duration,
            single_stbl(entry, sizes, 40, 0),
        )],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let start = build_mp4(&movie, &payload).len() - payload.len();
    movie.tracks[0].mdia.minf.stbl.stco.offsets[0] = start as u64;
    analyzer_inputs::Inputs::from_bytes("movie.mov", build_mp4(&movie, &payload), None).unwrap()
}

#[test]
fn mjpeg_samples_keep_their_own_extent_through_truncation_and_extra_images() {
    use mp4_formats::boxes::QuickTimeVideoKind;
    let sample = include_bytes!("../../../codec/jpeg/tests/data/sequential_422.jpg").as_slice();
    let entry = SampleEntry::QuickTimeVideo {
        kind: QuickTimeVideoKind::Jpeg,
        visual: VisualSampleEntryHeader::new(19, 11),
        quicktime: Default::default(),
        pasp: None,
        btrt: None,
        visual_ext: Default::default(),
    };
    let double = [sample, sample].concat();
    let samples = [&sample[..sample.len() - 2], double.as_slice(), sample];
    let s = quicktime_movie(entry.clone(), HandlerType::Video, &samples);
    let t = &s.tracks[0];
    assert_eq!(t.codec, analyzer_inputs::codecs::MJPEG);
    assert!(t.decoder_config.is_none());
    assert_eq!(s.frames.len(), 3);
    let caps = s.track_capabilities(t.id).unwrap();
    assert!(
        caps.demux_supported && caps.indexed && caps.syntax_inspectable,
        "{caps:?}"
    );
    assert!(caps.preview_compatible && caps.reason.is_none(), "{caps:?}");
    for (i, raw) in samples.into_iter().enumerate() {
        let f = &s.frames[i];
        assert_eq!(f.is_corrupted, i != 2);
        assert_eq!(f.pts_ms, (i * 40) as i64);
        assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), raw);
        assert_eq!(
            s.presentation().displays_for_record(f.id).count(),
            usize::from(i == 2)
        );
        let desc = s.mp4_description(f.id).unwrap();
        assert_eq!(desc.status, Mp4DescriptionStatus::Supported);
        assert_eq!(desc.format, *b"jpeg");
        assert!(desc.record.is_none());
        let units = s.sub_units_of(f.id);
        assert_eq!(units.len(), 1);
        let unit = units[0];
        assert_eq!(unit.byte_range, f.payload_range);
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(unit.id));
        let inspect = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(inspect.error_message.is_some(), i != 2);
        let width = inspect.tree.find_by_path("segment[4].body.width").unwrap();
        assert_eq!(width.span.byte_range(), 165..167);
        assert_eq!(width.value, wire_codec::SyntaxValue::UInt(19));
    }
    assert_eq!(s.frames[2].kind, FrameKind::VideoKey);
    assert!(!s.frames[2].is_error_propagated);
    assert!(
        !s.diagnostics
            .iter()
            .any(|d| d.code == "MISSING_DECODER_CONFIG")
    );
    let wrong = quicktime_movie(entry.clone(), HandlerType::Audio, &[sample]);
    assert!(wrong.frames.iter().all(|f| f.kind == FrameKind::Unit));
    let mut foreign = entry;
    let SampleEntry::QuickTimeVideo { visual, .. } = &mut foreign else {
        panic!()
    };
    visual.data_reference_index = 2;
    let remote = quicktime_movie(foreign, HandlerType::Video, &[sample]);
    assert_eq!(
        remote.mp4_descriptions(TrackId(0))[0].status,
        Mp4DescriptionStatus::NonLocal
    );
    assert!(remote.frames.is_empty());
}

#[test]
fn prores_uses_frame_headers_without_synthesizing_a_configuration_or_hiding_a_damaged_picture() {
    use mp4_formats::boxes::{
        ColourInformationBox, ColourType, ProResSampleEntryKind, QuickTimeVideoKind,
    };
    let sample: &[u8] = &[
        0, 0, 0, 50, b'i', b'c', b'p', b'f', 0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16,
        0x80, 0x13, 1, 1, 1, 0, 0, 0, 0x40, 0, 0, 0, 22, 0, 1, 0x30, 0, 12, 0x30, 5, 0, 2, 0, 2,
        0x82, 0x30, 0x82, 0, 0x82, 0,
    ];
    let entry = SampleEntry::QuickTimeVideo {
        kind: QuickTimeVideoKind::ProRes(ProResSampleEntryKind::Apcn),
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
    let create = |entry, handler| quicktime_movie(entry, handler, &[sample, &sample[..20], sample]);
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
    let SampleEntry::QuickTimeVideo { visual, .. } = &mut foreign else {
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
        assert_eq!(r.audible_samples, Some(0..1536));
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

mod parameter_coverage {
    use analyzer_inputs::{DecoderParameters, Inputs, ParameterCoverage};
    use mp4_adapter::cenc::{CencKey, CencProtectionConfig};
    use mp4_formats::boxes::SampleGroupDescriptionBox;

    use super::*;

    fn protected(entry: &SampleEntry) -> SampleEntry {
        let protection = CencProtectionConfig::cenc(CencKey::new([1; 16], [2; 16]));
        let video = !matches!(entry, SampleEntry::Mp4a { .. });
        entry
            .into_encrypted(FourCC::CENC, 0x0001_0000, protection.to_tenc(video))
            .unwrap()
    }

    #[test]
    fn protected_video_reports_actual_samples_without_claiming_a_decoder_or_changes() {
        let (hev1, _, _) = hev1_fixture();
        for entry in [avc_entry(), hev1] {
            let session = single_video_file(protected(&entry), &[b"a", b"b", b"c"]);
            assert!(session.tracks[0].codec.id().is_none());
            assert_eq!(session.indexed_samples(TrackId(0)), 0);
            assert_eq!(session.frames.len(), 3);
            for frame in &session.frames {
                assert_eq!(
                    session.mp4_description(frame.id).unwrap().status,
                    Mp4DescriptionStatus::Encrypted
                );
                assert!(session.parameter_changes(frame.id).is_empty());
                assert!(session.parameter_declarations(frame.id).is_none());
            }
            let gaps = session.parameter_coverage();
            assert_eq!(
                gaps,
                ParameterCoverage {
                    uninterpreted_samples: 3,
                    ..Default::default()
                }
            );
            assert!(!gaps.changes_complete());
            assert!(!gaps.is_complete());
        }
    }

    #[test]
    fn only_selected_protected_slots_limit_known_slice_users() {
        let (clear, _, _, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let encrypted = protected(&clear);
        for selected in [false, true] {
            let session = video_file(clear.clone(), &[&idr, &idr], |table| {
                table.stsd.entries.push(encrypted.clone());
                if selected {
                    table.stsc.entries[0].samples_per_chunk = 1;
                    table.stsc.entries.push(StscEntry {
                        first_chunk: NonZeroU32::new(2).unwrap(),
                        sample_description_index: NonZeroU32::new(2).unwrap(),
                        samples_per_chunk: 1,
                    });
                    table.stco.offsets.push(idr.len() as u64);
                }
            });
            let gaps = session.parameter_coverage();
            assert_eq!(gaps.uninterpreted_samples, u64::from(selected));
            assert_eq!(gaps.changes_complete(), !selected);
            assert_eq!(gaps.is_complete(), !selected);
            let slice = session.frames[1].sub_units[0];
            let pps = session.parameter_activation(slice).unwrap().pps.unwrap();
            let users = session.parameter_users(pps).unwrap();
            assert_eq!(users.len(), if selected { 1 } else { 2 });
            assert_eq!(users[0], slice);
        }
    }

    #[test]
    fn invalid_descriptions_and_rejected_transactions_have_different_coverage() {
        let (mut invalid, _, _, idr) = avc3_fixture();
        let SampleEntry::Avc { avcc, .. } = &mut invalid else {
            unreachable!()
        };
        *avcc = Bytes::from_static(&[1]);
        let opaque = single_video_file(invalid, &[&prefixed(&idr)]);
        assert_eq!(opaque.parameter_coverage().uninterpreted_samples, 1);
        assert!(!opaque.parameter_coverage().changes_complete());

        let rejected = single_video_file(avc3_fixture().0, &[&[0, 0]]);
        let gaps = rejected.parameter_coverage();
        assert_eq!(gaps.uninterpreted_samples, 0);
        assert_eq!(gaps.failed_pictures, 1);
        assert!(gaps.changes_complete());
        assert!(!gaps.is_complete());
    }

    #[test]
    fn protected_audio_and_unused_video_descriptions_have_no_parameter_gap() {
        let audio = audio_fragment(protected(&aac_entry(2, &[0x11, 0x90])));
        let session = Inputs::from_bytes("audio.mp4", audio.into(), None).unwrap();
        assert_eq!(session.frames.len(), 1);
        assert!(session.parameter_coverage().is_complete());
        let init = single_video_file(protected(&avc_entry()), &[]);
        assert!(init.frames.is_empty());
        assert!(init.parameter_coverage().is_complete());
    }

    #[test]
    fn protected_formats_are_scoped_to_the_selected_description() {
        let av1 = protected(&SampleEntry::Av1 {
            visual: VisualSampleEntryHeader::new(64, 64),
            av1c: Bytes::from_static(&[0x81, 0x08, 0x0c, 0]),
            pasp: None,
            btrt: None,
            visual_ext: Default::default(),
        });
        // Both stsd slots are encv. Track-level encryption metadata may
        // describe the unused first slot, which must not affect the second.
        let session = video_file(protected(&avc_entry()), &[b"opaque"], |table| {
            table.stsd.entries.push(av1);
            table.stsc.entries[0].sample_description_index = NonZeroU32::new(2).unwrap();
        });
        assert_eq!(session.frames.len(), 1);
        assert!(session.parameter_coverage().is_complete());
    }

    #[test]
    fn nonlocal_avc_samples_count_once_without_binding_local_bytes() {
        let mut external = avc_entry();
        let SampleEntry::Avc { visual, .. } = &mut external else {
            unreachable!()
        };
        visual.data_reference_index = 2;
        let session = single_video_file(external, &[b"not local"]);
        assert!(session.frames.is_empty());
        assert_eq!(session.parameter_coverage().uninterpreted_samples, 1);
    }

    fn essential_group() -> SampleGroupDescriptionBox {
        SampleGroupDescriptionBox::decode_exact(
            &b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd"[..],
        )
        .unwrap()
    }

    #[test]
    fn blocked_tables_require_samples_and_unambiguous_video_formats() {
        let blocked = |samples: &[&[u8]], second: SampleEntry| {
            video_file(avc_entry(), samples, |table| {
                table.sgpd.push(essential_group());
                table.stsd.entries.push(second);
                table.stsc.entries[0].sample_description_index = NonZeroU32::new(2).unwrap();
            })
        };
        let hevc = protected(&hev1_fixture().0);
        let session = blocked(&[b"a", b"b"], hevc.clone());
        assert!(session.frames.is_empty());
        assert_eq!(session.parameter_coverage().uninterpreted_samples, 2);
        assert!(!session.parameter_coverage().changes_complete());
        let mixed = blocked(&[b"a"], opaque_entry());
        assert!(mixed.parameter_coverage().is_complete());
        let init = video_file(hevc, &[], |table| table.sgpd.push(essential_group()));
        assert!(init.parameter_coverage().is_complete());
    }

    #[test]
    fn blocked_fragments_count_each_traf_but_preserve_earlier_successes() {
        use mp4_adapter::{demux::Mp4Demuxer, mux::Fmp4Muxer};
        use mp4_formats::{boxes::MovieFragmentBox, header::parse_child_boxes};
        use std::io::Cursor;

        let (entry, _, _, idr) = avc3_fixture();
        let idr = prefixed(&idr);
        let (movie, payload) = video_layout(entry, &[&idr, &idr, &idr], |_| {});
        let source = Cursor::new(build_mp4(&movie, &payload));
        let mut demux = Mp4Demuxer::open(source, Default::default()).unwrap();
        let mut fragments = Vec::new();
        let mut mux = Fmp4Muxer::new(&mut fragments, Default::default());
        while let Some(frame) = demux.next_frame().unwrap() {
            mux.write_frame(&frame).unwrap();
        }
        assert_eq!(mux.finish().unwrap().fragments_written, 3);

        // Keep the first successful fragment, then introduce an essential
        // group. Its exclusion persists even without a repeated declaration.
        let mut boxes = parse_child_boxes(fragments.into()).unwrap();
        let second = boxes
            .iter_mut()
            .filter(|child| child.header.box_type == FourCC::MOOF)
            .nth(1)
            .unwrap();
        let mut moof = MovieFragmentBox::decode_exact(second.payload.clone()).unwrap();
        let traf = &mut moof.trafs[0];
        let mut group = essential_group();
        group.default_sample_description_index = Some(0x10001);
        let extra = encode_box(FourCC::SGPD, &group).unwrap().len() as i32;
        traf.sgpd.push(group);
        *traf.truns[0].data_offset.as_mut().unwrap() += extra;
        second.payload = moof.encode_to_bytes().unwrap();
        let mut wire = Vec::new();
        for child in boxes {
            wire.extend(child.encode_to_bytes().unwrap());
        }
        let session = Inputs::from_bytes("blocked.mp4", wire.into(), None).unwrap();
        assert_eq!(session.indexed_samples(TrackId(0)), 1);
        assert_eq!(session.parameter_coverage().uninterpreted_samples, 2);
        assert!(!session.parameter_coverage().changes_complete());
    }
}
