//! Read-only MP4 track inventory regression tests independent of playback selection.

use mp4_adapter::inventory::{
    Mp4MoovTrackInventory, Mp4TrackCapabilityReason, Mp4TrackCodec, Mp4TrackKind,
    inventory_moov_tracks,
};
use mp4_formats::{
    boxes::{
        HandlerType, OriginalFormatBox, ProtectionSchemeInfoBox, SchemeTypeBox, TrackHeaderFlags,
    },
    descriptors::{DecoderConfigDescriptor, EsDescriptor, ObjectTypeIndication, StreamType},
};

use super::*;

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

fn mpeg_audio_entry(oti: ObjectTypeIndication) -> SampleEntry {
    SampleEntry::Mp4a {
        // v0 AudioSampleEntry carries a channel_count=2 placeholder per ISO 14496-14.
        audio: AudioSampleEntryHeader::new(
            2,
            if oti == ObjectTypeIndication::Mpeg2Audio {
                24_000
            } else {
                48_000
            },
        ),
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
                    object_type_indication: oti,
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

fn aac_entry(channels: u16, asc: &'static [u8]) -> SampleEntry {
    SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(channels, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(asc), 96_000),
        btrt: None,
        chnl: None,
    }
}

fn ac3_entry() -> SampleEntry {
    let config = AudioConfig::from_inband_frame(
        AudioCodecCommon::AC3,
        Bytes::from_static(super::audio::AC3),
    )
    .unwrap();
    mp4_adapter::track::encode_audio_sample_entry(3, &config)
        .unwrap()
        .0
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

fn single_chunk_stbl(
    entry: SampleEntry,
    sample_sizes: Vec<u32>,
    delta: u32,
    offset: u64,
) -> SampleTableBox {
    if sample_sizes.is_empty() {
        return empty_stbl(entry);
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

fn wrap_mp4(moov: &MovieBox, mdat_payload: &[u8]) -> Vec<u8> {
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
        return [ftyp, moov_bytes].concat();
    }
    let mdat = encode_raw_box(FourCC::MDAT, mdat_payload).unwrap();
    [ftyp, moov_bytes, mdat].concat()
}

#[test]
fn mixed_track_inventory_lists_all_tracks_without_false_aac_or_placeholder_channels() {
    let v0 = len_prefixed_sample(TEST_IDR_NALU);
    let mp3 = super::audio::mp3(true);
    let ac3 = super::audio::AC3;
    let mdat_payload = [v0.as_slice(), &mp3, ac3].concat();

    let build_moov = |v_off: u64, m_off: u64, a_off: u64| MovieBox {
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
                "VideoHandler",
                *b"eng",
                30_000,
                1000,
                single_chunk_stbl(avc_entry(), vec![v0.len() as u32], 1000, v_off),
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 1000),
                HandlerType::Audio,
                "MP3 Audio",
                *b"und",
                48_000,
                1152,
                single_chunk_stbl(
                    mpeg_audio_entry(ObjectTypeIndication::Mpeg1Audio),
                    vec![mp3.len() as u32],
                    1152,
                    m_off,
                ),
            ),
            make_track(
                TrackHeaderBox::default_audio(3, 1000),
                HandlerType::Audio,
                "AC-3 Audio",
                [0x60, 0x60, 0x60], // raw 0x0000 unpacked
                48_000,
                1536,
                single_chunk_stbl(ac3_entry(), vec![ac3.len() as u32], 1536, a_off),
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };

    let dummy = wrap_mp4(&build_moov(0, 0, 0), &mdat_payload);
    let mdat_base = (dummy.len() - mdat_payload.len()) as u64;
    let file_bytes = wrap_mp4(
        &build_moov(
            mdat_base,
            mdat_base + v0.len() as u64,
            mdat_base + (v0.len() + mp3.len()) as u64,
        ),
        &mdat_payload,
    );

    let mut file = mp4_adapter::demux::Mp4File::scan(Cursor::new(&file_bytes)).unwrap();
    let inventories = file.inventory_tracks().unwrap();
    assert_eq!(inventories.len(), 1);
    let config = inventories[0].demux_config();
    assert!(config.include_video && config.include_audio);
    assert_eq!(config.video_track_id, Some(1));
    assert_eq!(config.audio_track_id, Some(2));
    let tracks = &inventories[0].tracks;
    assert_eq!(tracks.len(), 3);

    // Track 1: supported H.264
    assert_eq!(tracks[0].track_id, 1);
    assert_eq!(tracks[0].kind, Mp4TrackKind::Video);
    assert_eq!(tracks[0].handler_fourcc, *b"vide");
    assert_eq!(tracks[0].sample_entry_fourcc, Some(*b"avc1"));
    assert_eq!(tracks[0].codec, Mp4TrackCodec::H264);
    assert_eq!(tracks[0].language.as_deref(), Some("eng"));
    assert_eq!(tracks[0].sample_count, 1);
    assert!(tracks[0].capabilities.demux_supported);
    assert_eq!(tracks[0].capabilities.reason, None);

    // Track 2: 0x6B identifies MPEG-1 Audio. The header-only inventory has no layer evidence.
    assert_eq!(tracks[1].track_id, 2);
    assert_eq!(tracks[1].kind, Mp4TrackKind::Audio);
    assert_eq!(tracks[1].handler_fourcc, *b"soun");
    assert_eq!(tracks[1].sample_entry_fourcc, Some(*b"mp4a"));
    assert_eq!(tracks[1].esds_object_type_indication, Some(0x6B));
    assert_eq!(tracks[1].codec, Mp4TrackCodec::MpegAudio);
    assert_eq!(tracks[1].language, None);
    assert_eq!(tracks[1].sample_rate, Some(48_000));
    assert_eq!(tracks[1].channels, None);
    assert_eq!(tracks[1].sample_count, 1);
    assert!(tracks[1].capabilities.demux_supported);
    assert_eq!(tracks[1].capabilities.reason, None);

    // Track 3: dac3 defines the actual channel layout, raw 0x0000 language omitted.
    assert_eq!(tracks[2].track_id, 3);
    assert_eq!(tracks[2].kind, Mp4TrackKind::Audio);
    assert_eq!(tracks[2].handler_fourcc, *b"soun");
    assert_eq!(tracks[2].sample_entry_fourcc, Some(*b"ac-3"));
    assert_eq!(tracks[2].esds_object_type_indication, None);
    assert_eq!(tracks[2].codec, Mp4TrackCodec::Ac3);
    assert_eq!(tracks[2].language, None);
    assert_eq!(tracks[2].sample_rate, Some(48_000));
    assert_eq!(tracks[2].channels, Some(6));
    assert_eq!(tracks[2].sample_count, 1);
    assert!(tracks[2].capabilities.demux_supported);
    assert_eq!(tracks[2].capabilities.reason, None);

    // Verify exact scanned trak and stsd box ranges.
    for (idx, track) in tracks.iter().enumerate() {
        let trak = track.box_spans.trak_range.clone().expect("trak span");
        let stsd = track.box_spans.stsd_range.clone().expect("stsd span");
        assert_eq!(
            &file_bytes[trak.start as usize + 4..trak.start as usize + 8],
            b"trak",
            "track {idx}"
        );
        assert_eq!(
            &file_bytes[stsd.start as usize + 4..stsd.start as usize + 8],
            b"stsd",
            "track {idx}"
        );
        assert!(trak.start < stsd.start && stsd.end <= trak.end);
    }

    // Playback confirms Layer III from the first sample in track 2.
    let demux = file.demux(Mp4DemuxConfig::default()).unwrap();
    assert_eq!(demux.file_info().video_track_id, Some(1));
    assert_eq!(demux.file_info().audio_track_id, Some(2));
}

#[test]
fn usac_inventory_uses_the_configured_output_but_never_selects_aac() {
    // exhale 44.1 kHz, 5.1. The v0 mp4a placeholders are deliberately wrong.
    const USAC: &[u8] = &[
        0xf9, 0x48, 0x04, 0x26, 0x4c, 0xc0, 0x15, 0x5a, 0x14, 0x80, 0x08, 0x00, 0x29, 0x16, 0x11,
        0x00, 0x2e, 0x00, 0x00,
    ];
    let audio = |id, asc| {
        make_track(
            TrackHeaderBox::default_audio(id, 0),
            HandlerType::Audio,
            "Audio",
            *b"und",
            44_100,
            0,
            empty_stbl(aac_entry(2, asc)),
        )
    };
    let moov = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![audio(1, USAC), audio(2, &USAC[..3])],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let tracks = inventory_moov_tracks(&moov);
    assert_eq!(tracks[0].codec, Mp4TrackCodec::Usac);
    assert_eq!(
        (tracks[0].sample_rate, tracks[0].channels),
        (Some(44_100), Some(6))
    );
    assert!(!tracks[0].capabilities.demux_supported);
    assert!(matches!(
        tracks[0].capabilities.reason,
        Some(Mp4TrackCapabilityReason::UnsupportedSampleEntry {
            fourcc: FourCC::MP4A
        })
    ));
    assert_eq!((tracks[1].sample_rate, tracks[1].channels), (None, None));
    assert!(matches!(
        tracks[1].capabilities.reason,
        Some(Mp4TrackCapabilityReason::InvalidDecoderConfig { .. })
    ));
}

#[test]
fn inventory_uses_audio_object_evidence_and_demuxes_only_supported_descriptions() {
    let aac = || aac_entry(2, &[0x11, 0x90]); // AAC-LC, 48 kHz, stereo
    let twin_vq = || aac_entry(2, &[0x39, 0x90]); // AOT 7, same rate and channel fields
    let audio = |id, entry| {
        make_track(
            TrackHeaderBox::default_audio(id, 0),
            HandlerType::Audio,
            "Audio",
            *b"und",
            48_000,
            0,
            empty_stbl(entry),
        )
    };
    let mut mixed = audio(5, aac());
    mixed.mdia.minf.stbl.stsd.entries.push(twin_vq());
    let mut disabled = audio(6, aac());
    disabled.tkhd.full_header.flags = 0;
    let moov = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![
            audio(1, mpeg_audio_entry(ObjectTypeIndication::Mpeg2Audio)),
            audio(2, aac_entry(2, &[])),
            audio(3, twin_vq()),
            audio(4, aac_entry(2, &[0xf8, 0x26, 0x40])), // escaped AOT 33 (Layer II)
            mixed,
            disabled,
            audio(7, aac_entry(2, &[0x2b, 0x11, 0x88, 0x00])), // explicit SBR, AAC-LC core
            audio(8, aac()),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let mut inventory = Mp4MoovTrackInventory {
        init_box: 1,
        is_fragmented: false,
        tracks: inventory_moov_tracks(&moov),
    };
    let tracks = &inventory.tracks;
    assert_eq!(tracks[0].codec, Mp4TrackCodec::MpegAudio);
    assert_eq!(tracks[0].esds_object_type_indication, Some(0x69));
    assert_eq!(
        tracks[1].codec,
        Mp4TrackCodec::Unknown("MPEG-4 Audio".into())
    );
    assert!(matches!(
        tracks[1].capabilities.reason,
        Some(Mp4TrackCapabilityReason::InvalidDecoderConfig { .. })
    ));
    for (track, aot) in [(&tracks[2], 7), (&tracks[3], 33)] {
        assert_eq!(track.esds_object_type_indication, Some(0x40));
        assert_eq!(
            track.codec,
            Mp4TrackCodec::Unknown(format!("MPEG-4 Audio (AOT {aot})"))
        );
        assert_eq!((track.sample_rate, track.channels), (None, None));
    }
    assert_eq!(tracks[4].codec, Mp4TrackCodec::Aac);
    for track in &tracks[2..5] {
        assert_eq!(
            track.capabilities.reason,
            Some(Mp4TrackCapabilityReason::UnsupportedSampleEntry {
                fourcc: FourCC::MP4A
            })
        );
    }
    assert!(tracks[0].capabilities.demux_supported);
    assert_eq!(
        tracks[0].capabilities.reason,
        Some(Mp4TrackCapabilityReason::EmptyTrack)
    );
    assert!(tracks[1..5].iter().all(|t| !t.capabilities.demux_supported));
    assert!(
        tracks[5..]
            .iter()
            .all(|t| t.codec == Mp4TrackCodec::Aac && t.capabilities.demux_supported)
    );
    inventory.tracks.remove(0);
    let config = inventory.demux_config();
    assert_eq!(config.audio_track_id, Some(7));
    assert!(config.include_audio && !config.include_video);
    assert_eq!(config.video_track_id, None);
    inventory.tracks.truncate(5);
    assert_eq!(inventory.demux_config().audio_track_id, Some(6));
    inventory.tracks.truncate(4);
    let config = inventory.demux_config();
    assert!(!config.include_audio && !config.include_video);
    assert_eq!(config.audio_track_id, None);
}

#[test]
fn flac_remains_discoverable_without_a_transport_decoder() {
    use mp4_formats::boxes::FlacSpecificBox;
    let mut metadata = vec![
        0x80, 0, 0, 34, 0, 65, 0, 65, 0, 0, 15, 0, 0, 15, 0x0b, 0xb8, 2, 0xf0, 0, 0, 0, 65,
    ];
    metadata.extend([0; 16]);
    let entry = SampleEntry::Flac {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        dfla: FlacSpecificBox::try_new(metadata.into()).unwrap(),
        btrt: None,
        chnl: None,
    };
    assert_file_only_audio_inventory(entry, Mp4TrackCodec::Flac, FourCC::DFLA);
}

#[test]
fn alac_remains_discoverable_without_a_transport_decoder() {
    use mp4_formats::boxes::AlacSpecificBox;

    let cookie = Bytes::from_static(&[
        0, 0, 16, 0, 0, 16, 40, 10, 14, 3, 0, 255, 0, 0, 0x14, 0x44, 0, 5, 1, 0xdc, 0, 0, 0xbb,
        0x80,
    ]);
    let entry = SampleEntry::Alac {
        audio: AudioSampleEntryHeader::new(2, 44_100),
        alac: AlacSpecificBox::try_new(cookie).unwrap(),
        chan: None,
        btrt: None,
        chnl: None,
    };
    assert_file_only_audio_inventory(entry, Mp4TrackCodec::Alac, FourCC::ALAC);
}

fn assert_file_only_audio_inventory(entry: SampleEntry, expected: Mp4TrackCodec, record: FourCC) {
    use mp4_formats::boxes::moov::MovieInventory;
    let code = entry.format();
    assert_eq!(
        mp4_adapter::track::rfc6381_codec_string(&entry).as_deref(),
        Some(code.to_string().as_str())
    );
    let audio = |id, entry| {
        make_track(
            TrackHeaderBox::default_audio(id, 0),
            HandlerType::Audio,
            "Audio",
            *b"und",
            48_000,
            0,
            empty_stbl(entry),
        )
    };
    let movie = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![audio(1, entry), audio(2, aac_entry(2, &[0x11, 0x90]))],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let content = encode_box(FourCC::MOOV, &movie).unwrap();
    let inventory = Mp4MoovTrackInventory::from_moov_box(0, 0, content.clone()).unwrap();
    let track = &inventory.tracks[0];
    assert_eq!(track.codec, expected);
    assert_eq!(
        track.capabilities.reason,
        Some(Mp4TrackCapabilityReason::UnsupportedSampleEntry { fourcc: code })
    );
    assert_eq!(inventory.demux_config().audio_track_id, Some(2));

    // Corrupt only the inner decoder box version. Strict decoding rejects it, while the
    // analysis inventory retains both descriptions in their original slots.
    let mut bad = content.to_vec();
    let version = bad
        .windows(4)
        .rposition(|w| w == record.as_bytes())
        .unwrap()
        + 4;
    bad[version] = 1;
    let bad = Bytes::from(bad);
    assert!(Mp4MoovTrackInventory::from_moov_box(0, 0, bad.clone()).is_err());
    let kept = MovieInventory::read(bad.slice(8..)).unwrap();
    assert_eq!(kept.tracks.len(), 2);
    assert!(matches!(
        kept.tracks[0].entries[0].error,
        Some(mp4_formats::errors::Mp4FormatError::UnsupportedVersion {
            box_type,
            version: 1
        }) if box_type == record
    ));
    assert!(kept.tracks[1].entries[0].error.is_none());
    let tracks = inventory_moov_tracks(&kept.movie);
    assert_eq!(tracks[0].codec, expected);
    assert_eq!(tracks[1].codec, Mp4TrackCodec::Aac);
}

#[test]
fn inventory_handles_encrypted_disabled_alternate_and_unknown_handlers() {
    let mut disabled_tkhd = TrackHeaderBox::default_video(1, 320, 240, 0);
    disabled_tkhd.full_header.flags = TrackHeaderFlags::IN_PREVIEW;
    disabled_tkhd.alternate_group = 7;

    let encrypted_entry = SampleEntry::Encrypted {
        format: FourCC::ENCV,
        visual: Some(VisualSampleEntryHeader::new(320, 240)),
        audio: None,
        sinf: ProtectionSchemeInfoBox {
            frma: OriginalFormatBox {
                data_format: FourCC::AVC1,
            },
            schm: Some(SchemeTypeBox {
                full_header: FullBoxHeader::new(0, 0),
                scheme_type: FourCC::new(*b"cenc"),
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi: Some(mp4_formats::boxes::SchemeInformationBox {
                tenc: None,
                children: Vec::new(),
            }),
            children: Vec::new(),
        },
        children: Vec::new(),
    };
    let meta_entry = SampleEntry::Unknown {
        format: FourCC::new(*b"mett"),
        data_reference_index: 1,
        payload: Bytes::from_static(&[0; 8]),
    };

    let moov = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![
            make_track(
                disabled_tkhd,
                HandlerType::Video,
                "Encrypted Video",
                *b"eng",
                90_000,
                0,
                empty_stbl(encrypted_entry),
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 0),
                HandlerType::Other(FourCC::new(*b"xxxx")),
                "Custom",
                *b"und",
                1000,
                0,
                empty_stbl(meta_entry),
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };

    let tracks = inventory_moov_tracks(&moov);
    assert_eq!(tracks.len(), 2);

    assert!(!tracks[0].flags.enabled);
    assert!(!tracks[0].flags.in_movie);
    assert!(tracks[0].flags.in_preview);
    assert_eq!(tracks[0].alternate_group, 7);
    assert!(tracks[0].encrypted);
    assert_eq!(
        tracks[0].codec,
        Mp4TrackCodec::Encrypted {
            original_format: FourCC::AVC1
        }
    );
    assert_eq!(tracks[0].width, Some(320));
    assert_eq!(tracks[0].height, Some(240));
    assert_eq!(
        tracks[0].capabilities.reason,
        Some(Mp4TrackCapabilityReason::Encrypted {
            sample_entry: FourCC::ENCV,
            original_format: Some(FourCC::AVC1),
        })
    );

    assert_eq!(tracks[1].kind, Mp4TrackKind::Unknown);
    assert_eq!(tracks[1].handler_fourcc, *b"xxxx");
    assert_eq!(tracks[1].sample_entry_fourcc, Some(*b"mett"));
    assert_eq!(
        tracks[1].capabilities.reason,
        Some(Mp4TrackCapabilityReason::UnknownHandler {
            handler: FourCC::new(*b"xxxx"),
        })
    );
}

#[test]
fn captured_fragment_counts_validate_the_exact_box_boundary() {
    use mp4_adapter::{errors::Mp4AdapterError, inventory::fragment_sample_counts};
    use mp4_formats::errors::Mp4FormatError;

    let fragment = Bytes::from(make_fmp4_fragment_default_base_moof(
        1,
        0,
        &[],
        0,
        &[vec![0x0b, 0x77]],
    ));
    let (header, _) = mp4_formats::header::BoxHeader::decode_prefix(fragment.clone()).unwrap();
    let size = header.total_size().unwrap() as usize;
    assert_eq!(
        fragment_sample_counts(fragment.slice(..size)).unwrap(),
        [(1, 0), (2, 1)]
    );
    assert!(matches!(
        fragment_sample_counts(fragment.slice(..size - 1)),
        Err(Mp4AdapterError::Format(Mp4FormatError::BoxTruncated {
            box_type: FourCC::MOOF,
            ..
        }))
    ));
    assert!(matches!(
        fragment_sample_counts(fragment.slice(size..)),
        Err(Mp4AdapterError::Format(Mp4FormatError::UnexpectedBoxType {
            expected: FourCC::MOOF,
            actual: FourCC::MDAT,
        }))
    ));
    assert!(matches!(
        fragment_sample_counts(fragment),
        Err(Mp4AdapterError::Format(Mp4FormatError::Wire(
            wire_codec::WireCodecError::TrailingBytes(10)
        )))
    ));
}

#[test]
fn inventory_counts_fragments_for_each_track_and_initialization_including_unselected_audio() {
    let moov = MovieBox {
        mvhd: MovieHeaderBox::default(),
        tracks: vec![
            make_track(
                TrackHeaderBox::default_video(1, 640, 360, 0),
                HandlerType::Video,
                "Video",
                *b"und",
                90_000,
                0,
                empty_stbl(avc_entry()),
            ),
            make_track(
                TrackHeaderBox::default_audio(2, 0),
                HandlerType::Audio,
                "AC-3",
                *b"eng",
                48_000,
                0,
                empty_stbl(ac3_entry()),
            ),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: vec![],
    };
    let init = wrap_mp4(&moov, &[]);
    let video = [(len_prefixed_sample(TEST_IDR_NALU), 0, true)];
    let audio = [vec![0x0b, 0x77], vec![0x0b, 0x77]];
    let first = make_fmp4_fragment_default_base_moof(1, 0, &video, 0, &audio);
    let second = make_fmp4_fragment_default_base_moof(2, 3000, &video, 1920, &audio[..1]);
    let bytes = [&init[..], &first, &second, &init, &first].concat();
    let mut file = mp4_adapter::demux::Mp4File::scan(Cursor::new(bytes)).unwrap();
    let inventory = file.inventory_tracks().unwrap();
    assert_eq!(inventory.len(), 2);
    for (period, counts) in inventory.iter().zip([[2, 3], [1, 2]]) {
        assert!(period.is_fragmented);
        assert!(period.demux_config().include_audio);
        assert_eq!(period.tracks[0].sample_count, counts[0]);
        assert_eq!(period.tracks[1].sample_count, counts[1]);
    }
}

#[test]
fn inventory_preserves_two_supported_audio_tracks_and_fragmented_init_only() {
    let a0 = [0x21u8, 0x10, 0x04, 0x60];
    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(48_000).unwrap(),
            duration: 0,
            next_track_id: 3,
            ..Default::default()
        },
        tracks: vec![
            make_track(
                TrackHeaderBox::default_audio(10, 0),
                HandlerType::Audio,
                "Stereo",
                *b"eng",
                48_000,
                0,
                empty_stbl(aac_entry(2, &[0x11, 0x90])),
            ),
            make_track(
                TrackHeaderBox::default_audio(20, 0),
                HandlerType::Audio,
                "Mono",
                *b"spa",
                48_000,
                0,
                empty_stbl(aac_entry(1, &[0x11, 0x88])),
            ),
        ],
        mvex: Some(MovieExtendsBox {
            mehd: None,
            trexs: vec![
                TrackExtendsBox {
                    full_header: FullBoxHeader::new(0, 0),
                    track_id: 10,
                    default_sample_description_index: 1,
                    default_sample_duration: 1024,
                    default_sample_size: a0.len() as u32,
                    default_sample_flags: SampleFlags::default(),
                },
                TrackExtendsBox {
                    full_header: FullBoxHeader::new(0, 0),
                    track_id: 20,
                    default_sample_description_index: 1,
                    default_sample_duration: 1024,
                    default_sample_size: a0.len() as u32,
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
    let tracks = inventory_moov_tracks(&moov);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].track_id, 10);
    assert_eq!(tracks[0].channels, Some(2));
    assert_eq!(tracks[1].track_id, 20);
    assert_eq!(tracks[1].channels, Some(1));
    for track in &tracks {
        assert_eq!(track.sample_count, 0);
        assert!(track.capabilities.demux_supported);
        assert_eq!(
            track.capabilities.reason,
            Some(Mp4TrackCapabilityReason::NoMediaFragmentsYet)
        );
    }
}
