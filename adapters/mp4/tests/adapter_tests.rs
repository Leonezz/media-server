use std::{
    io::{self, Cursor, Read},
    num::NonZeroU32,
};

use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::{HevcDecoderConfigurationRecord, HevcNaluLengthSize},
    nalu::HevcNalUnit,
    params::{HevcPps, HevcSps, HevcVps},
};
use codec_opus::dops::OpusSpecificBox;
use media_core::MediaFrame;
use mp4_adapter::{
    cmaf::{CmafEvent, CmafSegmenter, CmafSegmenterConfig},
    demux::{Mp4DemuxConfig, Mp4Demuxer},
    live::{
        Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine,
    },
    mux::{Fmp4MuxConfig, Fmp4Muxer, Mp4Muxer},
    stream::Fmp4StreamDemuxer,
    track::rfc6381_codec_string,
};
use mp4_formats::{
    boxes::{
        AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, CompositionOffsetBox,
        CttsEntries, CttsEntryV1, EditBox, EditListBox, EditListEntry, FileTypeBox, HandlerBox,
        HevcSampleEntryKind, MediaBox, MediaHeaderBox, MediaInformationBox, MovieBox,
        MovieExtendsBox, MovieExtendsHeaderBox, MovieFragmentBox, MovieFragmentHeaderBox,
        MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleFlags, SampleSizeBox,
        SampleSizeMode, SampleTableBox, SampleToChunkBox, StscEntry, SttsEntry, SyncSampleBox,
        TfhdFlags, TimeToSampleBox, TrackBox, TrackExtendsBox, TrackFragmentBox,
        TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox, TrackHeaderBox, TrackRunBox, TrunFlags,
        TrunSample, VisualSampleEntryHeader, VisualSampleExtensions,
    },
    descriptors::EsdsBox,
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box, encode_raw_box},
};
use wire_codec::{WireDecode, WireEncode};

const TEST_SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const TEST_PPS_NALU: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

fn len_prefixed_sample(nalu: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + nalu.len());
    out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
    out.extend_from_slice(nalu);
    out
}

fn avcc_bytes() -> Bytes {
    let sps = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let rec = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    rec.encode_to_bytes().unwrap()
}

fn hvcc_bytes() -> Bytes {
    let sps = HevcSps::minimal_main(
        NonZeroU32::new(640).unwrap(),
        NonZeroU32::new(360).unwrap(),
        Default::default(),
    );
    let mut rec = HevcDecoderConfigurationRecord::from_parameter_sets(
        vec![
            HevcNalUnit::from(&HevcVps::default())
                .encode_to_bytes()
                .unwrap(),
        ],
        vec![HevcNalUnit::from(&sps).encode_to_bytes().unwrap()],
        vec![
            HevcNalUnit::from(&HevcPps::default())
                .encode_to_bytes()
                .unwrap(),
        ],
        &sps,
    );
    rec.length_size = HevcNaluLengthSize::FourBytes;
    rec.encode_to_bytes().unwrap()
}

#[test]
fn h264_aac_mdat_before_moov_with_ctts_v1_elst_interleaving_and_rewind() {
    let v0 = len_prefixed_sample(TEST_IDR_NALU);
    let v1 = len_prefixed_sample(TEST_NON_IDR_NALU);
    let a0 = vec![0x21u8, 0x00, 0x49, 0x90];
    let a1 = vec![0x21u8, 0x00, 0x49, 0x91];

    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM, FourCC::ISO2, FourCC::MP41],
        },
    )
    .unwrap();

    // Place mdat BEFORE moov intentionally; layout samples chunk-by-chunk.
    let mut mdat_payload = Vec::new();
    let v_chunk0_off = (ftyp.len() + 8) as u64;
    mdat_payload.extend_from_slice(&v0);
    mdat_payload.extend_from_slice(&v1);
    let a_chunk0_off = (ftyp.len() + 8 + mdat_payload.len()) as u64;
    mdat_payload.extend_from_slice(&a0);
    mdat_payload.extend_from_slice(&a1);
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let v_entry = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        avcc: avcc_bytes(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let a_entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(1, Bytes::from_static(&[0x11, 0x90]), 96_000),
        btrt: None,
        chnl: None,
    };

    // Video: timescale=30_000, step=1000 (33.33ms), ctts v1 sample 0 = -1000, sample 1 = +2000;
    // elst starts at media_time=1000 so sample 0 dts = -33.33ms -> normalized to >= 0!
    let v_track = TrackBox {
        tkhd: TrackHeaderBox::default_video(1, 640, 360, 200),
        tref: None,
        edts: Some(EditBox {
            elst: EditListBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![EditListEntry {
                    segment_duration: 200,
                    media_time: 1000,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                }],
            },
        }),
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(30_000).unwrap(),
                duration: 2000,
                ..Default::default()
            },
            hdlr: HandlerBox::video("VideoHandler"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: SampleTableBox {
                    stsd: SampleDescriptionBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![v_entry],
                    },
                    stts: TimeToSampleBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![SttsEntry {
                            sample_count: 2,
                            sample_delta: 1000,
                        }],
                    },
                    ctts: Some(CompositionOffsetBox {
                        full_header: FullBoxHeader::new(1, 0),
                        entries: CttsEntries::V1(vec![
                            CttsEntryV1 {
                                sample_count: 1,
                                sample_offset: -1000,
                            },
                            CttsEntryV1 {
                                sample_count: 1,
                                sample_offset: 2000,
                            },
                        ]),
                    }),
                    stsc: SampleToChunkBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![StscEntry {
                            first_chunk: NonZeroU32::new(1).unwrap(),
                            samples_per_chunk: 2,
                            sample_description_index: NonZeroU32::new(1).unwrap(),
                        }],
                    },
                    stsz: SampleSizeBox {
                        full_header: FullBoxHeader::new(0, 0),
                        mode: SampleSizeMode::Variable(vec![v0.len() as u32, v1.len() as u32]),
                    },
                    stco: ChunkOffsetBox {
                        full_header: FullBoxHeader::new(0, 0),
                        offsets: vec![v_chunk0_off],
                    },
                    stss: Some(SyncSampleBox {
                        full_header: FullBoxHeader::new(0, 0),
                        sample_numbers: vec![NonZeroU32::new(1).unwrap()],
                    }),
                    sdtp: None,
                    sbgp: Vec::new(),
                    sgpd: Vec::new(),
                },
            },
        },
        udta: None,
        meta: None,
    };

    // Audio: timescale=48_000, step=1024 (~21.33ms), 2 samples
    let a_track = TrackBox {
        tkhd: TrackHeaderBox::default_audio(2, 200),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: 2048,
                ..Default::default()
            },
            hdlr: HandlerBox::audio("AudioHandler"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: SampleTableBox {
                    stsd: SampleDescriptionBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![a_entry],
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
                        entries: vec![StscEntry {
                            first_chunk: NonZeroU32::new(1).unwrap(),
                            samples_per_chunk: 2,
                            sample_description_index: NonZeroU32::new(1).unwrap(),
                        }],
                    },
                    stsz: SampleSizeBox {
                        full_header: FullBoxHeader::new(0, 0),
                        mode: SampleSizeMode::Variable(vec![a0.len() as u32, a1.len() as u32]),
                    },
                    stco: ChunkOffsetBox {
                        full_header: FullBoxHeader::new(0, 0),
                        offsets: vec![a_chunk0_off],
                    },
                    stss: None,
                    sdtp: None,
                    sbgp: Vec::new(),
                    sgpd: Vec::new(),
                },
            },
        },
        udta: None,
        meta: None,
    };

    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 200,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![v_track, a_track],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&mdat);
    file_bytes.extend_from_slice(&moov);

    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    let info = demux.file_info().clone();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::AAC));
    assert_eq!(info.width, Some(256));
    assert!(info.height.is_some_and(|h| h > 0));
    assert_eq!(info.total_video_samples, 2);
    assert_eq!(info.total_audio_samples, 2);
    assert!(info.has_b_frames);

    let mut frames = Vec::new();
    while let Some(f) = demux.next_frame().unwrap() {
        frames.push(f);
    }
    // Startup: Metadata + VideoConfig + AudioConfig + 4 coded media frames
    assert_eq!(frames.len(), 7);
    assert!(matches!(frames[0], MediaFrame::Metadata { .. }));
    assert!(matches!(
        frames[1],
        MediaFrame::VideoConfig {
            config: ref cfg,
            ..
        } if matches!(cfg.as_ref(), VideoConfig::H264(_))
    ));
    assert!(matches!(
        frames[2],
        MediaFrame::AudioConfig {
            config: ref cfg,
            ..
        } if matches!(cfg.as_ref(), AudioConfig::AAC(_))
    ));

    // Coded frames must be emitted in non-decreasing DTS order, with v0 shifted to DTS=33_333_333, PTS=0.
    let mut prev_dts = 0u64;
    let mut video_keyflags = Vec::new();
    for f in &frames[3..] {
        let dts = match f {
            MediaFrame::Video { frame_info, .. } => frame_info.timestamp.dts(),
            MediaFrame::Audio { frame_info, .. } => frame_info.timestamp_nano,
            _ => unreachable!("unexpected non-media frame"),
        };
        assert!(dts >= prev_dts, "DTS decreased: {prev_dts} -> {dts}");
        prev_dts = dts;
        if let MediaFrame::Video { frame_info, .. } = f {
            video_keyflags.push(frame_info.frame_type);
        }
    }
    assert_eq!(
        video_keyflags,
        vec![FrameType::KeyFrame, FrameType::CodedFrames]
    );

    // Rewind re-queues startup frames and replays identical frame count
    demux.rewind().unwrap();
    let mut replayed = 0usize;
    while demux.next_frame().unwrap().is_some() {
        replayed += 1;
    }
    assert_eq!(replayed, 7);
}

#[test]
fn hevc_and_opus_demux_and_empty_stss_defaults_to_sync() {
    // Valid 4-byte length-prefixed HEVC slice sample (header 0x26 0x01 = IDR_W_RADL + dummy RBSP)
    let v0 = len_prefixed_sample(&[0x26, 0x01, 0xAF, 0x08, 0x80]);
    let a0 = vec![0xF8u8, 0xFF, 0xFE];

    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM],
        },
    )
    .unwrap();

    let dops_box = OpusSpecificBox::from(
        &codec_opus::head::OpusHead::with_channels_and_sample_rate(2, 48_000, 312).unwrap(),
    );
    let dops_bytes = dops_box.encode_to_bytes().unwrap();

    // Compute moov size first, then patch chunk offsets cleanly.
    let build_moov = |v_off: u64, a_off: u64| {
        encode_box(
            FourCC::MOOV,
            &MovieBox {
                mvhd: MovieHeaderBox::default(),
                tracks: vec![
                    TrackBox {
                        tkhd: TrackHeaderBox::default_video(1, 640, 360, 100),
                        tref: None,
                        edts: None,
                        mdia: MediaBox {
                            mdhd: MediaHeaderBox::default(),
                            hdlr: HandlerBox::video("Video"),
                            minf: MediaInformationBox {
                                media_header: None,
                                dinf: None,
                                stbl: SampleTableBox {
                                    stsd: SampleDescriptionBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SampleEntry::Hevc {
                                            kind: HevcSampleEntryKind::Hvc1,
                                            visual: VisualSampleEntryHeader::new(640, 360),
                                            hvcc: hvcc_bytes(),
                                            pasp: None,
                                            btrt: None,
                                            visual_ext: VisualSampleExtensions::default(),
                                        }],
                                    },
                                    stts: TimeToSampleBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SttsEntry {
                                            sample_count: 1,
                                            sample_delta: 3000,
                                        }],
                                    },
                                    ctts: None,
                                    stsc: SampleToChunkBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![StscEntry {
                                            first_chunk: NonZeroU32::new(1).unwrap(),
                                            samples_per_chunk: 1,
                                            sample_description_index: NonZeroU32::new(1).unwrap(),
                                        }],
                                    },
                                    stsz: SampleSizeBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        mode: SampleSizeMode::Variable(vec![v0.len() as u32]),
                                    },
                                    stco: ChunkOffsetBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        offsets: vec![v_off],
                                    },
                                    stss: None, // absent => sync sample
                                    sdtp: None,
                                    sbgp: Vec::new(),
                                    sgpd: Vec::new(),
                                },
                            },
                        },
                        udta: None,
                        meta: None,
                    },
                    TrackBox {
                        tkhd: TrackHeaderBox::default_audio(2, 100),
                        tref: None,
                        edts: None,
                        mdia: MediaBox {
                            mdhd: MediaHeaderBox {
                                timescale: NonZeroU32::new(48_000).unwrap(),
                                ..Default::default()
                            },
                            hdlr: HandlerBox::audio("Audio"),
                            minf: MediaInformationBox {
                                media_header: None,
                                dinf: None,
                                stbl: SampleTableBox {
                                    stsd: SampleDescriptionBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SampleEntry::Opus {
                                            audio: AudioSampleEntryHeader::new(2, 48_000),
                                            dops: dops_bytes.clone(),
                                            btrt: None,
                                            chnl: None,
                                        }],
                                    },
                                    stts: TimeToSampleBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SttsEntry {
                                            sample_count: 1,
                                            sample_delta: 960,
                                        }],
                                    },
                                    ctts: None,
                                    stsc: SampleToChunkBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![StscEntry {
                                            first_chunk: NonZeroU32::new(1).unwrap(),
                                            samples_per_chunk: 1,
                                            sample_description_index: NonZeroU32::new(1).unwrap(),
                                        }],
                                    },
                                    stsz: SampleSizeBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        mode: SampleSizeMode::Variable(vec![a0.len() as u32]),
                                    },
                                    stco: ChunkOffsetBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        offsets: vec![a_off],
                                    },
                                    stss: None,
                                    sdtp: None,
                                    sbgp: Vec::new(),
                                    sgpd: Vec::new(),
                                },
                            },
                        },
                        udta: None,
                        meta: None,
                    },
                ],
                mvex: None,
                udta: None,
                meta: None,
                pssh: Vec::new(),
            },
        )
        .unwrap()
    };

    let dummy_moov = build_moov(0, 0);
    let mdat_base = (ftyp.len() + dummy_moov.len() + 8) as u64;
    let real_moov = build_moov(mdat_base, mdat_base + v0.len() as u64);
    assert_eq!(real_moov.len(), dummy_moov.len());

    let mut mdat_payload = Vec::new();
    mdat_payload.extend_from_slice(&v0);
    mdat_payload.extend_from_slice(&a0);
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&real_moov);
    file_bytes.extend_from_slice(&mdat);

    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    let info = demux.file_info().clone();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::HEVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));

    let mut seen_hevc_cfg = false;
    let mut seen_opus_cfg = false;
    let mut seen_hevc_frame = false;
    let mut seen_opus_frame = false;
    while let Some(frame) = demux.next_frame().unwrap() {
        match frame {
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Hevc(_)) =>
            {
                seen_hevc_cfg = true;
            }
            MediaFrame::AudioConfig { config, .. }
                if matches!(config.as_ref(), AudioConfig::Opus(_)) =>
            {
                seen_opus_cfg = true;
            }
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Hevc { .. },
            } => {
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                seen_hevc_frame = true;
            }
            MediaFrame::Audio { frame_info, .. }
                if frame_info.codec_id == AudioCodecCommon::OPUS =>
            {
                seen_opus_frame = true;
            }
            _ => {}
        }
    }
    assert!(seen_hevc_cfg && seen_opus_cfg && seen_hevc_frame && seen_opus_frame);
}

struct NoSeek<R>(R);

impl<R: Read> Read for NoSeek<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

fn empty_stbl(entry: SampleEntry) -> SampleTableBox {
    SampleTableBox {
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
    }
}

fn make_fmp4_fragment_default_base_moof(
    seq: u32,
    v_dts: u64,
    v_samples: &[(Vec<u8>, i64, bool)],
    a_dts: u64,
    a_samples: &[Vec<u8>],
) -> Vec<u8> {
    let mut mdat_payload = Vec::new();
    let v_trun_samples: Vec<TrunSample> = v_samples
        .iter()
        .map(|(data, cts, sync)| {
            mdat_payload.extend_from_slice(data);
            TrunSample {
                duration: None,
                size: Some(data.len() as u32),
                flags: Some(if *sync {
                    SampleFlags::keyframe()
                } else {
                    SampleFlags::non_sync()
                }),
                composition_time_offset: Some(*cts),
            }
        })
        .collect();
    let v_total_bytes: usize = v_samples.iter().map(|(d, _, _)| d.len()).sum();
    let a_trun_samples: Vec<TrunSample> = a_samples
        .iter()
        .map(|data| {
            mdat_payload.extend_from_slice(data);
            TrunSample {
                duration: None,
                size: Some(data.len() as u32),
                flags: None,
                composition_time_offset: None,
            }
        })
        .collect();

    let build_moof = |v_data_offset: i32, a_data_offset: i32| {
        encode_box(
            FourCC::MOOF,
            &MovieFragmentBox {
                mfhd: MovieFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sequence_number: seq,
                },
                pssh: Vec::new(),
                trafs: vec![
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TfhdFlags::DEFAULT_BASE_IS_MOOF
                                    | TfhdFlags::DEFAULT_SAMPLE_DURATION_PRESENT,
                            ),
                            track_id: 1,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: Some(3000),
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: Some(TrackFragmentDecodeTimeBox {
                            full_header: FullBoxHeader::new(1, 0),
                            base_media_decode_time: v_dts,
                        }),
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(
                                1,
                                TrunFlags::DATA_OFFSET_PRESENT
                                    | TrunFlags::SAMPLE_SIZE_PRESENT
                                    | TrunFlags::SAMPLE_FLAGS_PRESENT
                                    | TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT,
                            ),
                            sample_count: v_trun_samples.len() as u32,
                            data_offset: Some(v_data_offset),
                            first_sample_flags: None,
                            samples: v_trun_samples.clone(),
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TfhdFlags::DEFAULT_BASE_IS_MOOF
                                    | TfhdFlags::DEFAULT_SAMPLE_DURATION_PRESENT,
                            ),
                            track_id: 2,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: Some(960),
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: Some(TrackFragmentDecodeTimeBox {
                            full_header: FullBoxHeader::new(1, 0),
                            base_media_decode_time: a_dts,
                        }),
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                            ),
                            sample_count: a_trun_samples.len() as u32,
                            data_offset: Some(a_data_offset),
                            first_sample_flags: None,
                            samples: a_trun_samples.clone(),
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                ],
            },
        )
        .unwrap()
    };

    let dummy_moof = build_moof(0, 0);
    let mdat_header = 8usize;
    let v_off = (dummy_moof.len() + mdat_header) as i32;
    let a_off = v_off + v_total_bytes as i32;
    let real_moof = build_moof(v_off, a_off);
    assert_eq!(real_moof.len(), dummy_moof.len());

    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();
    let mut frag = Vec::with_capacity(real_moof.len() + mdat.len());
    frag.extend_from_slice(&real_moof);
    frag.extend_from_slice(&mdat);
    frag
}

#[test]
fn seekable_fmp4_multi_fragment_bframes_and_rewind() {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISO5,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISO5, FourCC::CMFC],
        },
    )
    .unwrap();

    let v_track = TrackBox {
        tkhd: TrackHeaderBox::default_video(1, 256, 144, 0),
        tref: None,
        edts: Some(EditBox {
            elst: EditListBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![EditListEntry {
                    segment_duration: 0,
                    media_time: 1000,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                }],
            },
        }),
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(90_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::video("Video"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Avc {
                    kind: AvcSampleEntryKind::Avc1,
                    visual: VisualSampleEntryHeader::new(256, 144),
                    avcc: avcc_bytes(),
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                }),
            },
        },
        udta: None,
        meta: None,
    };
    let a_track = TrackBox {
        tkhd: TrackHeaderBox::default_audio(2, 0),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::audio("Sound"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Opus {
                    audio: AudioSampleEntryHeader::new(2, 48_000),
                    dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 0]),
                    btrt: None,
                    chnl: None,
                }),
            },
        },
        udta: None,
        meta: None,
    };

    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 0,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![v_track, a_track],
            mvex: Some(MovieExtendsBox {
                mehd: Some(MovieExtendsHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    fragment_duration: 120,
                }),
                trexs: vec![
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 1,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    },
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 2,
                        default_sample_description_index: 1,
                        default_sample_duration: 960,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                ],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let frag1 = make_fmp4_fragment_default_base_moof(
        1,
        0,
        &[
            (len_prefixed_sample(TEST_IDR_NALU), 3000, true),
            (len_prefixed_sample(TEST_NON_IDR_NALU), -1500, false),
        ],
        0,
        &[vec![0xFC, 0x01], vec![0xFC, 0x02]],
    );
    let frag2 = make_fmp4_fragment_default_base_moof(
        2,
        6000,
        &[(len_prefixed_sample(TEST_IDR_NALU), 0, true)],
        1920,
        &[vec![0xFC, 0x03]],
    );

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&moov);
    file_bytes.extend_from_slice(&frag1);
    file_bytes.extend_from_slice(&frag2);

    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    let info = demux.file_info().clone();
    assert!(info.is_fragmented);
    assert_eq!(info.duration_ns, 120_000_000);
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));

    let mut pass1 = Vec::new();
    while let Some(frame) = demux.next_frame().unwrap() {
        pass1.push(frame);
    }
    let video_frames: Vec<_> = pass1
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(video_frames.len(), 3);
    assert_eq!(video_frames[0].frame_type, FrameType::KeyFrame);
    assert_eq!(video_frames[1].frame_type, FrameType::CodedFrames);
    assert_eq!(video_frames[2].frame_type, FrameType::KeyFrame);
    assert!(
        video_frames
            .iter()
            .all(|v| v.timestamp.pts() != v.timestamp.dts() || v.timestamp.dts() > 0)
    );
    let audio_count = pass1
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    assert_eq!(audio_count, 3);

    // Verify rewind replays exact same sequence
    demux.rewind().unwrap();
    let mut pass2 = Vec::new();
    while let Some(frame) = demux.next_frame().unwrap() {
        pass2.push(frame);
    }
    assert_eq!(pass2.len(), pass1.len());
}

#[test]
fn non_seekable_fmp4_stream_with_prev_traf_end_and_unselected_track() {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::DASH,
            minor_version: 0,
            compatible_brands: vec![FourCC::ISO5],
        },
    )
    .unwrap();

    let v_track = TrackBox {
        tkhd: TrackHeaderBox::default_video(2, 256, 144, 0),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(90_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::video("Video"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Avc {
                    kind: AvcSampleEntryKind::Avc1,
                    visual: VisualSampleEntryHeader::new(256, 144),
                    avcc: avcc_bytes(),
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                }),
            },
        },
        udta: None,
        meta: None,
    };
    let a_track = TrackBox {
        tkhd: TrackHeaderBox::default_audio(3, 0),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::audio("Sound"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Opus {
                    audio: AudioSampleEntryHeader::new(2, 48_000),
                    dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 0]),
                    btrt: None,
                    chnl: None,
                }),
            },
        },
        udta: None,
        meta: None,
    };
    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 0,
                next_track_id: 4,
                ..Default::default()
            },
            tracks: vec![v_track, a_track],
            mvex: Some(MovieExtendsBox {
                mehd: None,
                trexs: vec![
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 2,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    },
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 3,
                        default_sample_description_index: 1,
                        default_sample_duration: 960,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                ],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    // Put an unselected track (id=99, 5 bytes) BEFORE video (id=2) and audio (id=3)
    // WITHOUT `default_base_is_moof`, verifying `prev_traf_end` offset accumulation!
    let un_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x99];
    let v_bytes = len_prefixed_sample(TEST_IDR_NALU);
    let a_bytes = vec![0xF8, 0x01, 0x02];
    let mut mdat_payload = Vec::new();
    mdat_payload.extend_from_slice(&un_bytes);
    mdat_payload.extend_from_slice(&v_bytes);
    mdat_payload.extend_from_slice(&a_bytes);

    let build_no_default_base_moof = |first_data_off: i32| {
        encode_box(
            FourCC::MOOF,
            &MovieFragmentBox {
                mfhd: MovieFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sequence_number: 1,
                },
                pssh: Vec::new(),
                trafs: vec![
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            track_id: 99,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: None,
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: None,
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                            ),
                            sample_count: 1,
                            data_offset: Some(first_data_off),
                            first_sample_flags: None,
                            samples: vec![TrunSample {
                                duration: None,
                                size: Some(un_bytes.len() as u32),
                                flags: None,
                                composition_time_offset: None,
                            }],
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            track_id: 2,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: None,
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: Some(TrackFragmentDecodeTimeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            base_media_decode_time: 0,
                        }),
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TrunFlags::SAMPLE_SIZE_PRESENT | TrunFlags::SAMPLE_FLAGS_PRESENT,
                            ),
                            sample_count: 1,
                            data_offset: None,
                            first_sample_flags: None,
                            samples: vec![TrunSample {
                                duration: None,
                                size: Some(v_bytes.len() as u32),
                                flags: Some(SampleFlags::keyframe()),
                                composition_time_offset: None,
                            }],
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            track_id: 3,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: None,
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: Some(TrackFragmentDecodeTimeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            base_media_decode_time: 0,
                        }),
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(0, TrunFlags::SAMPLE_SIZE_PRESENT),
                            sample_count: 1,
                            data_offset: None,
                            first_sample_flags: None,
                            samples: vec![TrunSample {
                                duration: None,
                                size: Some(a_bytes.len() as u32),
                                flags: None,
                                composition_time_offset: None,
                            }],
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                ],
            },
        )
        .unwrap()
    };

    let dummy_moof = build_no_default_base_moof(0);
    let moof = build_no_default_base_moof((dummy_moof.len() + 8) as i32);
    assert_eq!(moof.len(), dummy_moof.len());
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let mut stream_bytes = Vec::new();
    stream_bytes.extend_from_slice(&ftyp);
    stream_bytes.extend_from_slice(&moov);
    stream_bytes.extend_from_slice(&encode_raw_box(FourCC::FREE, &[0; 4]).unwrap());
    stream_bytes.extend_from_slice(&moof);
    stream_bytes.extend_from_slice(&mdat);

    let mut stream =
        Fmp4StreamDemuxer::open(NoSeek(Cursor::new(stream_bytes)), Mp4DemuxConfig::default())
            .unwrap();
    assert!(stream.file_info().is_fragmented);
    assert_eq!(stream.file_info().video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(stream.file_info().audio_codec, Some(AudioCodecCommon::OPUS));

    let mut v_count = 0usize;
    let mut a_count = 0usize;
    while let Some(frame) = stream.next_frame().unwrap() {
        match frame {
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::H264 { nal_units },
            } => {
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                assert_eq!(nal_units.len(), 1);
                v_count += 1;
            }
            MediaFrame::Audio { payload, .. } => {
                assert_eq!(payload.as_ref(), &a_bytes[..]);
                a_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(v_count, 1);
    assert_eq!(a_count, 1);
    assert!(stream.bytes_read() > 0);
}

#[test]
fn hybrid_mp4_with_stbl_samples_followed_by_moof_fragment() {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::MP42,
            minor_version: 0,
            compatible_brands: vec![FourCC::ISOM, FourCC::ISO5],
        },
    )
    .unwrap();

    let s0 = len_prefixed_sample(TEST_IDR_NALU);
    let s1 = len_prefixed_sample(TEST_NON_IDR_NALU);
    let initial_mdat = encode_raw_box(FourCC::MDAT, &s0).unwrap();

    let build_moov = |s0_offset: u64| {
        encode_box(
            FourCC::MOOV,
            &MovieBox {
                mvhd: MovieHeaderBox {
                    timescale: NonZeroU32::new(1000).unwrap(),
                    duration: 33,
                    next_track_id: 2,
                    ..Default::default()
                },
                tracks: vec![TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 256, 144, 33),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(90_000).unwrap(),
                            duration: 3000,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("Video"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Avc {
                                        kind: AvcSampleEntryKind::Avc1,
                                        visual: VisualSampleEntryHeader::new(256, 144),
                                        avcc: avcc_bytes(),
                                        pasp: None,
                                        btrt: None,
                                        visual_ext: VisualSampleExtensions::default(),
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: 1,
                                        sample_delta: 3000,
                                    }],
                                },
                                ctts: None,
                                stsc: SampleToChunkBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![StscEntry {
                                        first_chunk: NonZeroU32::new(1).unwrap(),
                                        samples_per_chunk: 1,
                                        sample_description_index: NonZeroU32::new(1).unwrap(),
                                    }],
                                },
                                stsz: SampleSizeBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    mode: SampleSizeMode::Variable(vec![s0.len() as u32]),
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![s0_offset],
                                },
                                stss: Some(SyncSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    sample_numbers: vec![NonZeroU32::new(1).unwrap()],
                                }),
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                            },
                        },
                    },
                    udta: None,
                    meta: None,
                }],
                mvex: Some(MovieExtendsBox {
                    mehd: None,
                    trexs: vec![TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 1,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    }],
                    leva: None,
                    treps: Vec::new(),
                }),
                udta: None,
                meta: None,
                pssh: Vec::new(),
            },
        )
        .unwrap()
    };

    let dummy_moov = build_moov(0);
    let s0_off = (ftyp.len() + dummy_moov.len() + 8) as u64;
    let real_moov = build_moov(s0_off);
    assert_eq!(real_moov.len(), dummy_moov.len());

    // Fragment without tfdt — should seamlessly continue from stbl_end_dts_ticks (3000)
    let build_frag_moof = |data_off: i32| {
        encode_box(
            FourCC::MOOF,
            &MovieFragmentBox {
                mfhd: MovieFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sequence_number: 1,
                },
                pssh: Vec::new(),
                trafs: vec![TrackFragmentBox {
                    tfhd: TrackFragmentHeaderBox {
                        full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                        track_id: 1,
                        base_data_offset: None,
                        sample_description_index: None,
                        default_sample_duration: None,
                        default_sample_size: None,
                        default_sample_flags: None,
                    },
                    tfdt: None,
                    truns: vec![TrackRunBox {
                        full_header: FullBoxHeader::new(
                            0,
                            TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                        ),
                        sample_count: 1,
                        data_offset: Some(data_off),
                        first_sample_flags: None,
                        samples: vec![TrunSample {
                            duration: None,
                            size: Some(s1.len() as u32),
                            flags: None,
                            composition_time_offset: None,
                        }],
                    }],
                    sdtp: None,
                    sbgp: Vec::new(),
                    sgpd: Vec::new(),
                    saiz: Vec::new(),
                    saio: Vec::new(),
                    senc: None,
                }],
            },
        )
        .unwrap()
    };
    let dummy_frag_moof = build_frag_moof(0);
    let frag_moof = build_frag_moof((dummy_frag_moof.len() + 8) as i32);
    let frag_mdat = encode_raw_box(FourCC::MDAT, &s1).unwrap();

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&real_moov);
    file_bytes.extend_from_slice(&initial_mdat);
    file_bytes.extend_from_slice(&frag_moof);
    file_bytes.extend_from_slice(&frag_mdat);

    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    assert!(demux.file_info().is_fragmented);
    assert_eq!(demux.file_info().total_video_samples, 1);

    let mut dts_list = Vec::new();
    while let Some(frame) = demux.next_frame().unwrap() {
        if let MediaFrame::Video { frame_info, .. } = frame {
            dts_list.push((frame_info.frame_type, frame_info.timestamp.dts()));
        }
    }
    assert_eq!(dts_list.len(), 2);
    assert_eq!(dts_list[0], (FrameType::KeyFrame, 0));
    assert_eq!(dts_list[1].0, FrameType::CodedFrames);
    assert!(dts_list[1].1 > 0);
}

fn build_h264_and_opus_test_frames() -> Vec<MediaFrame> {
    let rec = AvcDecoderConfigurationRecord::decode_exact(avcc_bytes()).unwrap();
    let vcfg = VideoConfig::from(rec);
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = acfg.audio_format().unwrap();

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        },
        // Frame 0: IDR, B-frame reorder CTS = +66.667ms
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(66_666_667, 0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x02]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(33_333_333, 33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(100_000_000, 66_666_667),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(100_000_000, 100_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                40_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x03]),
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                60_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x04]),
        },
    ]
}

#[test]
fn mux_and_demux_standard_mp4_h264_bframes_and_opus_roundtrip() {
    let frames = build_h264_and_opus_test_frames();
    let mut cursor = Cursor::new(Vec::new());
    let mut muxer = Mp4Muxer::new(&mut cursor);
    for frame in &frames {
        muxer.write_frame(frame).unwrap();
    }
    let stats = muxer.finish().unwrap();
    assert_eq!(stats.video_frames, 4);
    assert_eq!(stats.audio_frames, 4);
    assert_eq!(stats.fragments_written, 0);

    let bytes = cursor.into_inner();
    let mut demuxer = Mp4Demuxer::open(Cursor::new(bytes), Mp4DemuxConfig::default()).unwrap();
    assert!(!demuxer.file_info().is_fragmented);
    assert_eq!(demuxer.file_info().total_video_samples, 4);
    assert_eq!(demuxer.file_info().total_audio_samples, 4);

    let mut video_out = Vec::new();
    let mut audio_out = 0usize;
    let mut saw_vcfg = false;
    let mut saw_acfg = false;
    while let Some(frame) = demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::VideoConfig { config, .. } => {
                assert!(matches!(*config, VideoConfig::H264(_)));
                saw_vcfg = true;
            }
            MediaFrame::AudioConfig { config, .. } => {
                assert!(matches!(*config, AudioConfig::Opus(_)));
                saw_acfg = true;
            }
            MediaFrame::Video { frame_info, .. } => {
                video_out.push((
                    frame_info.frame_type,
                    frame_info.timestamp.dts(),
                    frame_info.timestamp.pts(),
                ));
            }
            MediaFrame::Audio { .. } => {
                audio_out += 1;
            }
            MediaFrame::Metadata { .. } => {}
        }
    }
    assert!(saw_vcfg && saw_acfg);
    assert_eq!(video_out.len(), 4);
    assert_eq!(audio_out, 4);
    assert_eq!(video_out[0].0, FrameType::KeyFrame);
    assert!(video_out[0].2 > video_out[0].1); // CTS > 0 preserved
    assert_eq!(video_out[1].0, FrameType::CodedFrames);
    assert_eq!(video_out[2].0, FrameType::KeyFrame);
}

#[test]
fn mux_and_demux_fmp4_non_seekable_roundtrip() {
    let frames = build_h264_and_opus_test_frames();
    let mut out = Vec::new();
    let mut muxer = Fmp4Muxer::new(&mut out, Fmp4MuxConfig::default());
    for frame in &frames {
        muxer.write_frame(frame).unwrap();
    }
    let stats = muxer.finish().unwrap();
    assert_eq!(stats.video_frames, 4);
    assert_eq!(stats.audio_frames, 4);
    assert_eq!(stats.fragments_written, 2);
    assert!(!out.is_empty());

    // Stream demuxer over sequential non-seekable reader.
    let mut stream_demuxer =
        Fmp4StreamDemuxer::open(Cursor::new(&out), Mp4DemuxConfig::default()).unwrap();
    let mut stream_video = 0usize;
    let mut stream_audio = 0usize;
    while let Some(frame) = stream_demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::Video { .. } => stream_video += 1,
            MediaFrame::Audio { .. } => stream_audio += 1,
            _ => {}
        }
    }
    assert_eq!(stream_video, 4);
    assert_eq!(stream_audio, 4);

    // Seekable demuxer over the same fMP4 bytes.
    let mut seek_demuxer = Mp4Demuxer::open(Cursor::new(&out), Mp4DemuxConfig::default()).unwrap();
    assert!(seek_demuxer.file_info().is_fragmented);
    let mut seek_video = 0usize;
    let mut seek_audio = 0usize;
    while let Some(frame) = seek_demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::Video { .. } => seek_video += 1,
            MediaFrame::Audio { .. } => seek_audio += 1,
            _ => {}
        }
    }
    assert_eq!(seek_video, 4);
    assert_eq!(seek_audio, 4);
}

#[test]
fn sans_io_live_fmp4_mux_and_byte_by_byte_demux_roundtrip() {
    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();

    let mut wire = Vec::new();
    for frame in &frames {
        if let Some(chunk) = mux.push_frame(frame).unwrap() {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        wire.extend_from_slice(&tail);
    }
    assert!(mux.init_emitted());
    assert!(mux.stats().fragments_written >= 2);

    // Feed byte-by-byte plus auxiliary `styp` & `free` boxes into Sans-I/O demux engine.
    let styp = encode_box(
        FourCC::STYP,
        &FileTypeBox {
            major_brand: FourCC::MSDH,
            minor_version: 0,
            compatible_brands: vec![FourCC::MSDH, FourCC::ISO5],
        },
    )
    .unwrap();
    let free = encode_raw_box(FourCC::FREE, &[0u8; 8]).unwrap();
    let mut full_wire = Vec::new();
    full_wire.extend_from_slice(&wire);
    full_wire.extend_from_slice(&styp);
    full_wire.extend_from_slice(&free);

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_frames = Vec::new();
    let mut seen_boxes = Vec::new();
    for byte in full_wire.chunks(1) {
        demux
            .push_bytes_with_boxes(byte, &mut out_frames, |fourcc, raw| {
                seen_boxes.push((fourcc, raw.len()));
            })
            .unwrap();
    }
    demux.finish_eof().unwrap();

    let info = demux.file_info().unwrap();
    assert!(info.is_fragmented);
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::FTYP));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::MOOV));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::MOOF));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::MDAT));

    let v_count = out_frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Video { .. }))
        .count();
    let a_count = out_frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    assert_eq!(v_count, 4);
    assert_eq!(a_count, 4);

    // Reject truncated trailing box and oversized box pre-allocation.
    let mut trunc_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut tmp = Vec::new();
    trunc_demux
        .push_bytes(&wire[..wire.len() - 3], &mut tmp)
        .unwrap();
    assert!(trunc_demux.finish_eof().is_err());

    let small_cfg = Fmp4StreamDemuxConfig {
        max_box_size: 64,
        ..Default::default()
    };
    let mut capped = Fmp4StreamDemuxEngine::new(small_cfg);
    assert!(capped.push_bytes(&wire[..40], &mut tmp).is_err());
}

#[test]
fn rfc6381_codec_strings_cover_supported_sample_entries() {
    use mp4_formats::{boxes::VisualSampleExtensions, descriptors::EsdsBox, header::FullBoxHeader};

    let avc = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(1280, 720),
        avcc: Bytes::from_static(&[1, 0x64, 0x00, 0x1F, 0xFF, 0xE1]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&avc).as_deref(), Some("avc1.64001f"));

    let hevc = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hvc1,
        visual: VisualSampleEntryHeader::new(1920, 1080),
        hvcc: hvcc_bytes(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let hevc_str = rfc6381_codec_string(&hevc).unwrap();
    assert!(hevc_str.starts_with("hvc1."), "got {hevc_str}");

    let av1 = SampleEntry::Av1 {
        visual: VisualSampleEntryHeader::new(1280, 720),
        av1c: Bytes::from_static(&[0x81, 0x08, 0x0C, 0x00]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&av1).as_deref(), Some("av01.0.08M.08"));

    let vp9 = SampleEntry::Vp9 {
        visual: VisualSampleEntryHeader::new(1280, 720),
        vpcc: Bytes::from_static(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x1F, 0x80]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&vp9).as_deref(), Some("vp09.00.31.08"));

    let aac = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(
            1,
            Bytes::from_static(&[0x11, 0x90]),
            128_000,
        ),
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&aac).as_deref(), Some("mp4a.40.2"));

    let opus = SampleEntry::Opus {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        dops: Bytes::new(),
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&opus).as_deref(), Some("Opus"));
    let _ = FullBoxHeader::new(0, 0);
}

#[test]
fn cmaf_segmenter_parts_and_segments_demux_roundtrip() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr_payload = match &base[2] {
        MediaFrame::Video { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };
    let p_payload = base
        .iter()
        .find_map(|f| match f {
            MediaFrame::Video {
                frame_info,
                payload,
            } if frame_info.frame_type != FrameType::KeyFrame => Some(payload.clone()),
            _ => None,
        })
        .unwrap();

    let mut feed = vec![vcfg, acfg];
    let step_ns = 100_000_000u64;
    for idx in 0..14u64 {
        let ts_ns = idx * step_ns;
        let is_idr = idx % 6 == 0;
        feed.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_idr {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts_ns),
            ),
            payload: if is_idr {
                idr_payload.clone()
            } else {
                p_payload.clone()
            },
        });
        feed.push(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ns,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x05]),
        });
    }

    let mut segmenter = CmafSegmenter::new(CmafSegmenterConfig {
        min_segment_duration_ns: 450_000_000,
        target_segment_duration_ns: 1_000_000_000,
        part_target_duration_ns: 180_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut init_seg = None;
    let mut parts = Vec::new();
    let mut segments = Vec::new();
    for frame in &feed {
        for ev in segmenter.push_frame(frame).unwrap() {
            match ev {
                CmafEvent::Init(i) => init_seg = Some(i),
                CmafEvent::Part(p) => parts.push(p),
                CmafEvent::Segment(s) => segments.push(s),
            }
        }
    }
    for ev in segmenter.finish().unwrap() {
        match ev {
            CmafEvent::Init(i) => init_seg = Some(i),
            CmafEvent::Part(p) => parts.push(p),
            CmafEvent::Segment(s) => segments.push(s),
        }
    }

    let init = init_seg.expect("expected CMAF init segment");
    assert!(init.has_video && init.has_audio);
    assert_eq!(init.video_dimensions, Some((256, 240)));
    assert!(
        init.codecs_attr()
            .as_deref()
            .is_some_and(|c| c.starts_with("avc1.") && c.ends_with(",Opus"))
    );
    assert!(parts.len() >= 4);
    assert!(segments.len() >= 2);
    assert!(parts.iter().any(|p| p.independent));
    assert!(parts.iter().any(|p| !p.independent));
    assert_eq!(
        segments.iter().map(|s| s.msn).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(segments[0].start_ns, 0);
    assert!(
        segments
            .windows(2)
            .all(|w| w[1].start_ns == w[0].start_ns + w[0].duration_ns)
    );

    // 1. Demux init + all low-latency parts
    let mut parts_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_part_frames = Vec::new();
    parts_demux
        .push_bytes(&init.bytes, &mut out_part_frames)
        .unwrap();
    for p in &parts {
        parts_demux
            .push_bytes(&p.bytes, &mut out_part_frames)
            .unwrap();
    }
    parts_demux.finish_eof().unwrap();
    let p_videos: Vec<u64> = out_part_frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
            _ => None,
        })
        .collect();
    let p_audios = out_part_frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    assert_eq!(p_videos.len(), 14);
    assert_eq!(p_audios, 14);
    assert!(p_videos.windows(2).all(|w| w[1] >= w[0]));

    // 2. Demux init + all completed segments
    let mut seg_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_seg_frames = Vec::new();
    seg_demux
        .push_bytes(&init.bytes, &mut out_seg_frames)
        .unwrap();
    for s in &segments {
        seg_demux.push_bytes(&s.bytes, &mut out_seg_frames).unwrap();
    }
    seg_demux.finish_eof().unwrap();
    assert_eq!(
        out_seg_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        14
    );
    assert_eq!(
        out_seg_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        14
    );
}

#[test]
fn traced_demux_reports_exact_frames_per_box_and_codec_support_helpers() {
    use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
    use mp4_adapter::track::{supports_audio_codec, supports_video_codec};

    assert!(supports_video_codec(VideoCodecCommon::AVC));
    assert!(supports_video_codec(VideoCodecCommon::HEVC));
    assert!(supports_audio_codec(AudioCodecCommon::AAC));
    assert!(supports_audio_codec(AudioCodecCommon::OPUS));

    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();
    let mut stream_bytes = Vec::new();
    for frame in &frames {
        if let Some(out) = mux.push_frame(frame).unwrap() {
            stream_bytes.extend_from_slice(&out);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        stream_bytes.extend_from_slice(&tail);
    }

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded = Vec::new();
    let mut box_events: Vec<(mp4_formats::fourcc::FourCC, usize)> = Vec::new();
    demux
        .push_bytes_traced(&stream_bytes, &mut decoded, |fourcc, _raw, box_frames| {
            box_events.push((fourcc, box_frames.len()));
        })
        .unwrap();
    demux.finish_eof().unwrap();

    assert!(
        box_events
            .iter()
            .any(|(cc, count)| *cc == mp4_formats::fourcc::FourCC::MOOV && *count >= 2)
    );
    assert!(
        box_events
            .iter()
            .all(|(cc, count)| *cc != mp4_formats::fourcc::FourCC::MOOF || *count == 0)
    );
    let mdat_frames: usize = box_events
        .iter()
        .filter(|(cc, _)| *cc == mp4_formats::fourcc::FourCC::MDAT)
        .map(|(_, count)| *count)
        .sum();
    let total_box_frames: usize = box_events.iter().map(|(_, count)| *count).sum();
    assert!(mdat_frames > 0);
    assert_eq!(total_box_frames, decoded.len());
}

fn extract_top_level_boxes(raw: &[u8]) -> Vec<(FourCC, Bytes)> {
    use mp4_formats::header::BoxHeader;
    use wire_codec::ByteReader;

    let mut out = Vec::new();
    let mut reader = ByteReader::from_slice(raw);
    while reader.has_remaining() {
        let hdr = BoxHeader::decode(&mut reader).unwrap();
        let len = usize::try_from(hdr.payload_size.unwrap()).unwrap();
        let payload = reader.read_bytes(len).unwrap();
        out.push((hdr.box_type, payload));
    }
    out
}

#[test]
fn nalu_4byte_normalization_and_parameter_set_validation_across_all_muxers() {
    use codec_common::video::H264VideoConfig;
    use mp4_adapter::track::encode_video_sample_entry;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();

    // Build a >255-byte IDR NALU (512 bytes) that would overflow 1-byte NALU length prefixes!
    let mut large_idr_bytes = vec![0x65u8; 512];
    large_idr_bytes[1] = 0x88;
    large_idr_bytes[2] = 0x84;
    let large_idr = NalUnit::decode_exact(Bytes::from(large_idr_bytes.clone())).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    for len_minus_one in [0u8, 1u8] {
        let mut avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        avcc.length_size_minus_one = len_minus_one;
        let vcfg = VideoConfig::from(avcc);

        let (entry, _, _, nalu_len) = encode_video_sample_entry(&vcfg).unwrap();
        assert_eq!(nalu_len, Some(4));
        if let SampleEntry::Avc { avcc: raw_avcc, .. } = &entry {
            let parsed = AvcDecoderConfigurationRecord::decode_exact(raw_avcc.clone()).unwrap();
            assert_eq!(parsed.length_size_minus_one, 3);
        } else {
            panic!("expected Avc sample entry");
        }

        let pre_cfg_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![large_idr.clone()],
            },
        };
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg.clone()),
            layer_id: None,
        };
        let post_cfg_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        };

        // 1. Mp4Muxer (including pre-config buffered frame!)
        let mut mp4_cur = Cursor::new(Vec::new());
        let mut mp4_mux = Mp4Muxer::new(&mut mp4_cur);
        mp4_mux.write_frame(&pre_cfg_frame).unwrap();
        mp4_mux.write_frame(&cfg_frame).unwrap();
        mp4_mux.write_frame(&post_cfg_frame).unwrap();
        mp4_mux.finish().unwrap();

        let mp4_bytes = mp4_cur.into_inner();
        let boxes = extract_top_level_boxes(&mp4_bytes);
        let (_, mdat_payload) = boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&mdat_payload[..4], &512u32.to_be_bytes());
        assert_eq!(&mdat_payload[4..516], &large_idr_bytes[..]);

        let mut demux =
            Mp4Demuxer::open(Cursor::new(mp4_bytes), Mp4DemuxConfig::default()).unwrap();
        let mut decoded_video_sizes = Vec::new();
        while let Some(f) = demux.next_frame().unwrap() {
            if let MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units },
                ..
            } = f
            {
                decoded_video_sizes.push(nal_units[0].encoded_len());
            }
        }
        assert_eq!(decoded_video_sizes, vec![512, TEST_NON_IDR_NALU.len()]);

        // 2. Fmp4Muxer, Fmp4StreamMuxEngine, and CmafSegmenter
        let mut fmp4_out = Vec::new();
        let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_out, Fmp4MuxConfig::default());
        fmp4_mux.write_frame(&cfg_frame).unwrap();
        fmp4_mux.write_frame(&pre_cfg_frame).unwrap();
        fmp4_mux.write_frame(&post_cfg_frame).unwrap();
        fmp4_mux.finish().unwrap();
        let fmp4_boxes = extract_top_level_boxes(&fmp4_out);
        let (_, fmp4_mdat) = fmp4_boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&fmp4_mdat[..4], &512u32.to_be_bytes());

        let mut live_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        live_mux.push_frame(&cfg_frame).unwrap();
        let live_chunk = live_mux.push_frame(&pre_cfg_frame).unwrap().unwrap();
        let live_boxes = extract_top_level_boxes(&live_chunk);
        let (_, live_mdat) = live_boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&live_mdat[..4], &512u32.to_be_bytes());

        let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut cmaf_events = cmaf.push_frame(&cfg_frame).unwrap();
        cmaf_events.extend(cmaf.push_frame(&pre_cfg_frame).unwrap());
        cmaf_events.extend(cmaf.finish().unwrap());
        let part = cmaf_events
            .iter()
            .find_map(|e| match e {
                CmafEvent::Part(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let part_boxes = extract_top_level_boxes(&part.raw_moof_mdat);
        let (_, part_mdat) = part_boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&part_mdat[..4], &512u32.to_be_bytes());
    }

    // HEVC 1-byte hvcC normalized to 4-byte hvcC
    let mut hvcc = HevcDecoderConfigurationRecord::decode_exact(hvcc_bytes()).unwrap();
    hvcc.length_size = HevcNaluLengthSize::OneByte;
    let hevc_cfg = VideoConfig::from(hvcc);
    let (hevc_entry, _, _, hevc_nalu_len) = encode_video_sample_entry(&hevc_cfg).unwrap();
    assert_eq!(hevc_nalu_len, Some(4));
    if let SampleEntry::Hevc { hvcc: raw_hvcc, .. } = hevc_entry {
        let parsed = HevcDecoderConfigurationRecord::decode_exact(raw_hvcc).unwrap();
        assert_eq!(parsed.length_size, HevcNaluLengthSize::FourBytes);
    } else {
        panic!("expected Hevc sample entry");
    }

    // Parameter-set validation rejects mismatched PPS -> SPS ID
    let mut bad_pps = pps.clone();
    bad_pps.seq_parameter_set_id = sps.seq_parameter_set_id + 1;
    let bad_cfg = VideoConfig::from(H264VideoConfig {
        sps: Some(sps),
        pps: Some(bad_pps),
        sps_ext: None,
        avc_decoder_configuration_record: None,
    });
    assert!(encode_video_sample_entry(&bad_cfg).is_err());
}

#[test]
fn negative_cts_bframe_and_tkhd_delay_duration_and_esds_es_id_zero() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let vcfg = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());

    let asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let acfg = AudioConfig::from(asc);
    let afmt = acfg.audio_format().unwrap();

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let bframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    // Audio starts at 0ms; Video starts 200ms later with negative CTS on B-frame (dts=233.333ms, pts=166.667ms < first_dts 200ms!)
    let frames = vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(266_666_667, 200_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                // pts = 166.667ms < dts = 233.333ms AND < track_start 200ms => CTS = -6000 ticks
                MediaFrameTimestamp::new(166_666_667, 233_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![bframe],
            },
        },
    ];

    // 1. Standard Mp4Muxer: ctts v1 negative offset, tkhd.duration = delay + media_duration, esds es_id = 0
    let mut mp4_cur = Cursor::new(Vec::new());
    let mut mp4_mux = Mp4Muxer::new(&mut mp4_cur);
    for f in &frames {
        mp4_mux.write_frame(f).unwrap();
    }
    mp4_mux.finish().unwrap();

    let mp4_boxes = extract_top_level_boxes(&mp4_cur.into_inner());
    let (_, moov_raw) = mp4_boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov = MovieBox::decode_exact(moov_raw.clone()).unwrap();
    let v_trak = &moov.tracks[0];
    let a_trak = &moov.tracks[1];

    // Video media duration = 2 * 3000 ticks = 6000 ticks @ 90kHz => (6000 * 1000) / 90000 = 66 movie ticks;
    // start delay = 200ms = 200 movie ticks => tkhd.duration = 266!
    assert_eq!(v_trak.tkhd.duration, 266);
    let elst_sum: u64 = v_trak
        .edts
        .as_ref()
        .unwrap()
        .elst
        .entries
        .iter()
        .map(|e| e.segment_duration)
        .sum();
    assert_eq!(v_trak.tkhd.duration, elst_sum);

    match &v_trak.mdia.minf.stbl.ctts.as_ref().unwrap().entries {
        CttsEntries::V1(entries) => {
            assert_eq!(entries[0].sample_offset, 6000);
            assert_eq!(entries[1].sample_offset, -6000);
        }
        other => panic!("expected ctts v1, got {other:?}"),
    }

    match &a_trak.mdia.minf.stbl.stsd.entries[0] {
        SampleEntry::Mp4a { esds, .. } => {
            assert_eq!(esds.es_descriptor.es_id, 0);
        }
        other => panic!("expected Mp4a sample entry, got {other:?}"),
    }

    // 2. Fmp4Muxer: trun v1 preserves negative composition_time_offset
    let mut fmp4_out = Vec::new();
    let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_out, Fmp4MuxConfig::default());
    for f in &frames {
        fmp4_mux.write_frame(f).unwrap();
    }
    fmp4_mux.finish().unwrap();
    let fmp4_boxes = extract_top_level_boxes(&fmp4_out);
    let (_, moof_raw) = fmp4_boxes.iter().find(|(t, _)| *t == FourCC::MOOF).unwrap();
    let moof = MovieFragmentBox::decode_exact(moof_raw.clone()).unwrap();
    let v_trun = &moof.trafs[0].truns[0];
    assert_eq!(v_trun.full_header.version, 1);
    assert_eq!(v_trun.samples[0].composition_time_offset, Some(6000));
    assert_eq!(v_trun.samples[1].composition_time_offset, Some(-6000));
}

#[test]
fn sixty_fps_single_frame_flush_and_aac_1024_tfdt_continuity() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use mp4_adapter::live::FragmentMode;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let vcfg = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());

    let asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let acfg = AudioConfig::from(asc);
    let afmt = acfg.audio_format().unwrap();

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::LowLatency {
            max_fragment_duration_ns: 200_000_000,
            flush_on_video_frame: true,
        },
        ..Default::default()
    })
    .unwrap();

    let mut wire = Vec::new();
    mux.push_frame(&MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(vcfg),
        layer_id: None,
    })
    .unwrap();
    mux.push_frame(&MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: afmt,
        config: Box::new(acfg),
    })
    .unwrap();

    // Interleave 6 frames of 60fps video (1500 ticks @ 90kHz) and 5 frames of 48kHz AAC (1024 ticks @ 48kHz).
    for i in 0..6u64 {
        if i < 5 {
            let a_ts = (i * 1_024 * 1_000_000_000 + 24_000) / 48_000;
            if let Some(chunk) = mux
                .push_frame(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::AAC,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        a_ts,
                    ),
                    payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
                })
                .unwrap()
            {
                wire.extend_from_slice(&chunk);
            }
        }
        let v_ts = (i * 1_500 * 1_000_000_000 + 45_000) / 90_000;
        if let Some(chunk) = mux
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if i == 0 {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(v_ts),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![if i == 0 { idr.clone() } else { pframe.clone() }],
                },
            })
            .unwrap()
        {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        wire.extend_from_slice(&tail);
    }

    let boxes = extract_top_level_boxes(&wire);
    let (_, moov_raw) = boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov = MovieBox::decode_exact(moov_raw.clone()).unwrap();
    let audio_trex = moov
        .mvex
        .as_ref()
        .unwrap()
        .trexs
        .iter()
        .find(|t| t.track_id == 2)
        .unwrap();
    assert_eq!(audio_trex.default_sample_duration, 1_024);

    let mut video_tfdts = Vec::new();
    let mut video_durs = Vec::new();
    let mut audio_segments: Vec<(u64, u64)> = Vec::new();

    for (t, payload) in &boxes {
        if *t == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                let tfdt = traf.tfdt.unwrap().base_media_decode_time;
                let dur_sum: u64 = traf.truns[0]
                    .samples
                    .iter()
                    .map(|s| u64::from(s.duration.unwrap()))
                    .sum();
                if traf.tfhd.track_id == 1 {
                    video_tfdts.push(tfdt);
                    video_durs.extend(traf.truns[0].samples.iter().map(|s| s.duration.unwrap()));
                } else if traf.tfhd.track_id == 2 {
                    audio_segments.push((tfdt, dur_sum));
                }
            }
        }
    }

    // 60fps video tfdts MUST advance by 1500 ticks (0, 1500, 3000, 4500, 6000, 7500), never clamped to 3000!
    assert_eq!(video_tfdts, vec![0, 1_500, 3_000, 4_500, 6_000, 7_500]);
    assert!(video_durs[1..].iter().all(|&d| d == 1_500));

    // AAC 48kHz audio tfdts MUST be strictly continuous with 1024-tick steps (zero 64-tick gaps)!
    assert_eq!(audio_segments.len(), 5);
    for win in audio_segments.windows(2) {
        assert_eq!(win[0].0 + win[0].1, win[1].0);
    }
    assert!(audio_segments.iter().all(|(_, dur)| *dur == 1_024));
}

#[test]
fn cmaf_pre_video_audio_hold_keyframeless_force_cut_and_live_mux_audio_fallback_and_traced() {
    use mp4_adapter::live::FragmentMode;

    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr_payload = match &base[2] {
        MediaFrame::Video { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };
    let p_payload = match &base[5] {
        MediaFrame::Video { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };

    // 1. CmafSegmenter holds pre-first-video-sample audio so part_0 of seg_0 starts with IDR (independent=true),
    //    and force-cuts non-independent segment when keyframeless video exceeds max_segment_duration_ns!
    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        min_segment_duration_ns: 200_000_000,
        target_segment_duration_ns: 400_000_000,
        part_target_duration_ns: 100_000_000,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    events.extend(seg.push_frame(&acfg).unwrap());

    // Push 10 audio frames (0..180ms, exceeding part_target_duration_ns=100ms) BEFORE first video IDR!
    for i in 0..10u64 {
        let evs = seg
            .push_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    i * 20_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap();
        assert!(
            !evs.iter().any(|e| matches!(e, CmafEvent::Part(_))),
            "must hold pre-video audio until initial video frame arrives"
        );
        events.extend(evs);
    }

    // Now push initial IDR at 200ms, followed ONLY by non-IDR P-frames up to 900ms (> max_segment_duration_ns=500ms)
    for i in 0..8u64 {
        let ts = 200_000_000 + i * 100_000_000;
        let is_idr = i == 0;
        events.extend(
            seg.push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_idr {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(ts),
                ),
                payload: if is_idr {
                    idr_payload.clone()
                } else {
                    p_payload.clone()
                },
            })
            .unwrap(),
        );
    }
    events.extend(seg.finish().unwrap());

    let cmaf_segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(cmaf_segments.len() >= 2);
    assert!(
        cmaf_segments[0].independent,
        "seg_0 must start on initial IDR"
    );
    assert!(cmaf_segments[0].parts[0].independent);
    assert!(
        !cmaf_segments[1].independent,
        "keyframeless ceiling force-cut segment must be marked independent=false"
    );

    // 2. Fmp4StreamMuxEngine audio-only fallback when expect_video=true never receives VideoConfig
    let mut fallback_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_pending_frames: 3,
        ..Default::default()
    })
    .unwrap();
    let cfg_trace = fallback_mux.push_frame_traced(&acfg).unwrap();
    assert!(cfg_trace.accepted);
    let dup_cfg_trace = fallback_mux.push_frame_traced(&acfg).unwrap();
    assert!(!dup_cfg_trace.accepted);

    let mut emitted_chunks = Vec::new();
    for i in 0..4u64 {
        let tr = fallback_mux
            .push_frame_traced(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    i * 20_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap();
        assert!(tr.accepted);
        emitted_chunks.extend(tr.into_chunks());
    }
    assert!(fallback_mux.init_emitted());
    assert_eq!(emitted_chunks.len(), 2);
    assert!(emitted_chunks[0].is_init);
    assert!(!emitted_chunks[1].is_init);
    assert_eq!(emitted_chunks[1].video_samples, 0);
    assert_eq!(emitted_chunks[1].audio_samples, 3);

    let tail = fallback_mux.flush_traced().unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].audio_samples, 1);

    // 3. Fmp4StreamMuxEngine EveryKeyframe separates chunks_before_frame on IDR cut
    let mut gop_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        ..Default::default()
    })
    .unwrap();
    // Video frame before VideoConfig is ignored (accepted = false)
    assert!(!gop_mux.push_frame_traced(&base[2]).unwrap().accepted);
    assert!(gop_mux.push_frame_traced(&vcfg).unwrap().accepted);
    let t0 = gop_mux.push_frame_traced(&base[2]).unwrap();
    assert!(t0.accepted && t0.chunks_before_frame.is_empty() && t0.chunks_after_frame.is_empty());
    let t1 = gop_mux.push_frame_traced(&base[5]).unwrap();
    assert!(t1.accepted && t1.chunks_before_frame.is_empty());
    // Next IDR flushes previous 2-sample GOP in chunks_before_frame!
    let t2 = gop_mux.push_frame_traced(&base[6]).unwrap();
    assert!(t2.accepted);
    assert_eq!(t2.chunks_before_frame.len(), 2); // [Init, Fragment(2 video)]
    assert!(t2.chunks_before_frame[0].is_init);
    assert_eq!(t2.chunks_before_frame[1].video_samples, 2);
    assert!(t2.chunks_after_frame.is_empty());
}

#[test]
fn midstream_codec_reconfig_and_rfc6381_regressions() {
    use mp4_formats::descriptors::ObjectTypeIndication;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();

    let mut avcc_1b = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    avcc_1b.length_size_minus_one = 0;
    let vcfg_1b = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(avcc_1b)),
        layer_id: None,
    };
    let avcc_4b = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    let vcfg_4b_equiv = MediaFrame::VideoConfig {
        timestamp_nano: 33_333_333,
        config: Box::new(VideoConfig::from(avcc_4b)),
        layer_id: None,
    };

    let mut sps_new = sps.clone();
    sps_new.level_idc = sps.level_idc + 1;
    let avcc_incompat = AvcDecoderConfigurationRecord::try_from((&sps_new, &pps)).unwrap();
    let vcfg_incompat = MediaFrame::VideoConfig {
        timestamp_nano: 66_666_667,
        config: Box::new(VideoConfig::from(avcc_incompat)),
        layer_id: None,
    };

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let mk_video = |ts| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(ts),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr.clone()],
        },
    };

    // 1. Mp4Muxer: ignores byte-equivalent config (after 4-byte normalization) and adds stsd[1] + stsc[1] on new SPS!
    let mut mp4_cur = Cursor::new(Vec::new());
    let mut mp4_mux = Mp4Muxer::new(&mut mp4_cur);
    mp4_mux.write_frame(&vcfg_1b).unwrap();
    mp4_mux.write_frame(&mk_video(0)).unwrap();
    mp4_mux.write_frame(&vcfg_4b_equiv).unwrap();
    mp4_mux.write_frame(&mk_video(33_333_333)).unwrap();
    mp4_mux.write_frame(&vcfg_incompat).unwrap();
    mp4_mux.write_frame(&mk_video(66_666_667)).unwrap();
    mp4_mux.finish().unwrap();

    let mp4_boxes = extract_top_level_boxes(&mp4_cur.into_inner());
    let (_, moov_raw) = mp4_boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov = MovieBox::decode_exact(moov_raw.clone()).unwrap();
    let stbl = &moov.tracks[0].mdia.minf.stbl;
    assert_eq!(stbl.stsd.entries.len(), 2);
    assert_eq!(stbl.stsc.entries.len(), 2);
    assert_eq!(stbl.stsc.entries[0].first_chunk.get(), 1);
    assert_eq!(stbl.stsc.entries[0].sample_description_index.get(), 1);
    assert_eq!(stbl.stsc.entries[1].first_chunk.get(), 3);
    assert_eq!(stbl.stsc.entries[1].sample_description_index.get(), 2);

    // 2. Fmp4Muxer, Fmp4StreamMuxEngine, and CmafSegmenter: ignore equivalent duplicate, error on incompatible!
    let mut fmp4_out = Vec::new();
    let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_out, Fmp4MuxConfig::default());
    fmp4_mux.write_frame(&vcfg_1b).unwrap();
    fmp4_mux.write_frame(&mk_video(0)).unwrap();
    fmp4_mux.write_frame(&mk_video(33_333_333)).unwrap(); // flushes init + frag 1
    fmp4_mux.write_frame(&vcfg_4b_equiv).unwrap(); // equivalent duplicate OK!
    assert!(fmp4_mux.write_frame(&vcfg_incompat).is_err());

    let mut live_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    live_mux.push_frame(&vcfg_1b).unwrap();
    live_mux.push_frame(&mk_video(0)).unwrap();
    live_mux.push_frame(&vcfg_4b_equiv).unwrap();
    assert!(live_mux.push_frame(&vcfg_incompat).is_err());

    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    cmaf.push_frame(&vcfg_1b).unwrap();
    cmaf.push_frame(&mk_video(0)).unwrap();
    cmaf.push_frame(&vcfg_4b_equiv).unwrap();
    assert!(cmaf.push_frame(&vcfg_incompat).is_err());

    // 3. RFC 6381 strings: HEVC all-zero constraint bytes stripped, VP8 full string, MP4A non-0x40 OTI
    let mut hvcc_zero_constraints = hvcc_bytes().to_vec();
    hvcc_zero_constraints[6..12].fill(0);
    let hevc_zero = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hvc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        hvcc: Bytes::from(hvcc_zero_constraints.clone()),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let hevc_zero_str = rfc6381_codec_string(&hevc_zero).unwrap();
    assert!(
        !hevc_zero_str.ends_with(".00"),
        "HEVC must strip all trailing zero constraint bytes, got {hevc_zero_str}"
    );

    hvcc_zero_constraints[6] = 0xB0;
    let hevc_b0 = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hvc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        hvcc: Bytes::from(hvcc_zero_constraints),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert!(rfc6381_codec_string(&hevc_b0).unwrap().ends_with(".B0"));

    let vp8 = SampleEntry::Vp8 {
        visual: VisualSampleEntryHeader::new(640, 360),
        vpcc: Bytes::from_static(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x0A, 0x80]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&vp8).as_deref(), Some("vp08.00.10.08"));

    let mut mp3_esds = EsdsBox::from_aac_audio_specific_config(0, Bytes::new(), 128_000);
    mp3_esds
        .es_descriptor
        .decoder_config
        .as_mut()
        .unwrap()
        .object_type_indication = ObjectTypeIndication::Mp3Mpeg1;
    let mp3_entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 44_100),
        esds: mp3_esds,
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&mp3_entry).as_deref(), Some("mp4a.6b"));
}

#[test]
fn fmp4_stream_demux_traced_rollback_boundary_max_samples_reinit_and_empty_moof() {
    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&frames[0]).unwrap();
    let init_and_frag1 = mux.push_frame(&frames[2]).unwrap().unwrap();
    let top_boxes = extract_top_level_boxes(&init_and_frag1);
    let ftyp_box = encode_raw_box(FourCC::FTYP, &top_boxes[0].1).unwrap();
    let moov_box = encode_raw_box(FourCC::MOOV, &top_boxes[1].1).unwrap();
    let moof_box = encode_raw_box(FourCC::MOOF, &top_boxes[2].1).unwrap();
    let mdat_box = encode_raw_box(FourCC::MDAT, &top_boxes[3].1).unwrap();

    // 1. is_at_box_boundary + 0-sample moof does not set awaiting_mdat
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    assert!(demux.is_at_box_boundary());
    let mut out = Vec::new();
    demux.push_bytes(&ftyp_box[..4], &mut out).unwrap();
    assert!(!demux.is_at_box_boundary());
    demux.push_bytes(&ftyp_box[4..], &mut out).unwrap();
    assert!(demux.is_at_box_boundary());
    demux.push_bytes(&moov_box, &mut out).unwrap();
    assert!(demux.is_at_box_boundary());

    let empty_moof = encode_box(
        FourCC::MOOF,
        &MovieFragmentBox {
            mfhd: MovieFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                sequence_number: 1,
            },
            pssh: Vec::new(),
            trafs: vec![TrackFragmentBox {
                tfhd: TrackFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                    track_id: 1,
                    base_data_offset: None,
                    sample_description_index: None,
                    default_sample_duration: None,
                    default_sample_size: None,
                    default_sample_flags: None,
                },
                tfdt: None,
                truns: Vec::new(),
                sdtp: None,
                sbgp: Vec::new(),
                sgpd: Vec::new(),
                saiz: Vec::new(),
                saio: Vec::new(),
                senc: None,
            }],
        },
    )
    .unwrap();
    demux.push_bytes(&empty_moof, &mut out).unwrap();
    assert!(
        demux.is_at_box_boundary(),
        "0-sample moof must not leave awaiting_mdat=true"
    );
    demux.finish_eof().unwrap();
    // Optional empty 8-byte mdat right after 0-sample moof is also accepted cleanly
    let empty_mdat = encode_raw_box(FourCC::MDAT, &[]).unwrap();
    demux.push_bytes(&empty_mdat, &mut out).unwrap();
    assert!(demux.is_at_box_boundary());

    // Normal non-empty moof sets awaiting_mdat=true until mdat arrives
    demux.push_bytes(&moof_box, &mut out).unwrap();
    assert!(!demux.is_at_box_boundary());
    demux.push_bytes(&mdat_box, &mut out).unwrap();
    assert!(demux.is_at_box_boundary());

    // 2. max_samples_per_fragment rejects 1,000,000 zero-field trun amplification
    let mut raw_trun = Vec::new();
    raw_trun.extend_from_slice(&[0, 0, 0, 0]); // version=0, flags=0 (0 per-sample bytes)
    raw_trun.extend_from_slice(&1_000_000u32.to_be_bytes());
    let trun_box = encode_raw_box(FourCC::TRUN, &raw_trun).unwrap();
    let tfhd_box = encode_box(
        FourCC::TFHD,
        &TrackFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
            track_id: 1,
            base_data_offset: None,
            sample_description_index: None,
            default_sample_duration: None,
            default_sample_size: None,
            default_sample_flags: None,
        },
    )
    .unwrap();
    let mut traf_payload = Vec::new();
    traf_payload.extend_from_slice(&tfhd_box);
    traf_payload.extend_from_slice(&trun_box);
    let traf_box = encode_raw_box(FourCC::TRAF, &traf_payload).unwrap();
    let mfhd_box = encode_box(
        FourCC::MFHD,
        &MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: 99,
        },
    )
    .unwrap();
    let mut bomb_moof_payload = Vec::new();
    bomb_moof_payload.extend_from_slice(&mfhd_box);
    bomb_moof_payload.extend_from_slice(&traf_box);
    let bomb_moof = encode_raw_box(FourCC::MOOF, &bomb_moof_payload).unwrap();

    let mut capped_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut capped_out = Vec::new();
    capped_demux.push_bytes(&ftyp_box, &mut capped_out).unwrap();
    capped_demux.push_bytes(&moov_box, &mut capped_out).unwrap();
    assert!(
        capped_demux
            .push_bytes(&bomb_moof, &mut capped_out)
            .is_err()
    );

    // 3. push_bytes_traced rolls back partial frames from a failing mdat AND still calls on_box(MDAT, &raw_box, &[])
    let s1 = len_prefixed_sample(TEST_IDR_NALU);
    let mut bad_s2 = vec![0, 0, 0, 99]; // truncated NALU length inside sample 2!
    bad_s2.extend_from_slice(&[0x41, 0x9A]);
    let mut two_sample_mdat_payload = Vec::new();
    two_sample_mdat_payload.extend_from_slice(&s1);
    two_sample_mdat_payload.extend_from_slice(&bad_s2);
    let bad_mdat = encode_raw_box(FourCC::MDAT, &two_sample_mdat_payload).unwrap();

    // Build matching 2-sample moof with exact data_offset (moof_len + 8)
    let mut moof_2 = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: 2,
        },
        pssh: Vec::new(),
        trafs: vec![TrackFragmentBox {
            tfhd: TrackFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                track_id: 1,
                base_data_offset: None,
                sample_description_index: None,
                default_sample_duration: Some(3000),
                default_sample_size: None,
                default_sample_flags: Some(SampleFlags::keyframe()),
            },
            tfdt: Some(TrackFragmentDecodeTimeBox {
                full_header: FullBoxHeader::new(1, 0),
                base_media_decode_time: 0,
            }),
            truns: vec![TrackRunBox {
                full_header: FullBoxHeader::new(
                    0,
                    TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                ),
                sample_count: 2,
                data_offset: Some(0),
                first_sample_flags: None,
                samples: vec![
                    TrunSample {
                        duration: None,
                        size: Some(s1.len() as u32),
                        flags: None,
                        composition_time_offset: None,
                    },
                    TrunSample {
                        duration: None,
                        size: Some(bad_s2.len() as u32),
                        flags: None,
                        composition_time_offset: None,
                    },
                ],
            }],
            sdtp: None,
            sbgp: Vec::new(),
            sgpd: Vec::new(),
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        }],
    };
    let dummy_len = encode_box(FourCC::MOOF, &moof_2).unwrap().len();
    moof_2.trafs[0].truns[0].data_offset = Some((dummy_len + 8) as i32);
    let moof_2_bytes = encode_box(FourCC::MOOF, &moof_2).unwrap();

    let mut rollback_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut rollback_out = Vec::new();
    rollback_demux
        .push_bytes(&ftyp_box, &mut rollback_out)
        .unwrap();
    rollback_demux
        .push_bytes(&moov_box, &mut rollback_out)
        .unwrap();
    let count_before_frag = rollback_out.len();
    let mut traced_callbacks: Vec<(FourCC, usize, usize)> = Vec::new();
    let mut bad_frag = Vec::new();
    bad_frag.extend_from_slice(&moof_2_bytes);
    bad_frag.extend_from_slice(&bad_mdat);
    let err = rollback_demux.push_bytes_traced(
        &bad_frag,
        &mut rollback_out,
        |cc, raw_bytes: &Bytes, box_frames| {
            traced_callbacks.push((cc, raw_bytes.len(), box_frames.len()));
        },
    );
    assert!(err.is_err());
    assert_eq!(
        rollback_out.len(),
        count_before_frag,
        "partial sample 1 frame from failing mdat must be rolled back"
    );
    assert_eq!(
        traced_callbacks,
        vec![
            (FourCC::MOOF, moof_2_bytes.len(), 0),
            (FourCC::MDAT, bad_mdat.len(), 0),
        ]
    );

    // 4. Second moov re-initialization (allow_reinit_moov = true vs false)
    let new_ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::CMFC,
            minor_version: 0,
            compatible_brands: vec![FourCC::CMFC, FourCC::ISO6],
        },
    )
    .unwrap();

    let mut reinit_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig {
        allow_reinit_moov: true,
        ..Default::default()
    });
    let mut reinit_out = Vec::new();
    reinit_demux.push_bytes(&ftyp_box, &mut reinit_out).unwrap();
    reinit_demux.push_bytes(&moov_box, &mut reinit_out).unwrap();
    // Leave a stale pending moof without mdat, then re-init with new_ftyp + moov + valid fragment!
    reinit_demux.push_bytes(&moof_box, &mut reinit_out).unwrap();
    assert!(!reinit_demux.is_at_box_boundary());
    reinit_demux.push_bytes(&new_ftyp, &mut reinit_out).unwrap();
    reinit_demux.push_bytes(&moov_box, &mut reinit_out).unwrap();
    assert!(reinit_demux.is_at_box_boundary());
    assert_eq!(
        reinit_demux.file_info().unwrap().major_brand.as_deref(),
        Some("cmfc")
    );
    reinit_demux.push_bytes(&moof_box, &mut reinit_out).unwrap();
    reinit_demux.push_bytes(&mdat_box, &mut reinit_out).unwrap();
    reinit_demux.finish_eof().unwrap();

    let mut strict_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig {
        allow_reinit_moov: false,
        ..Default::default()
    });
    let mut strict_out = Vec::new();
    strict_demux.push_bytes(&ftyp_box, &mut strict_out).unwrap();
    strict_demux.push_bytes(&moov_box, &mut strict_out).unwrap();
    assert!(strict_demux.push_bytes(&moov_box, &mut strict_out).is_err());
}

#[test]
fn fmp4_track_plan_late_audio_late_video_and_pre_init_config_update() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();

    let mk_video_idr = |ts_ns: u64| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr.clone()],
        },
    };
    let mk_opus_audio = |ts_ns: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    // 1. Late audio samples in Fmp4Muxer: VideoConfig + AudioConfig -> 2 video IDRs (flushes init + frag 1)
    //    -> 4 Opus audio frames -> finish() -> demux verifies BOTH tracks and 2 video + 4 audio frames!
    let mut out_late_audio = Vec::new();
    let mut mux_late_audio = Fmp4Muxer::new(&mut out_late_audio, Fmp4MuxConfig::default());
    mux_late_audio.write_frame(&vcfg).unwrap();
    mux_late_audio.write_frame(&acfg).unwrap();
    mux_late_audio.write_frame(&mk_video_idr(0)).unwrap();
    mux_late_audio
        .write_frame(&mk_video_idr(33_333_333))
        .unwrap(); // triggers flush_fragment #1 before any audio sample arrives!
    for i in 0..4u64 {
        mux_late_audio
            .write_frame(&mk_opus_audio(60_000_000 + i * 20_000_000))
            .unwrap();
    }
    let stats_late_audio = mux_late_audio.finish().unwrap();
    assert_eq!(stats_late_audio.video_frames, 2);
    assert_eq!(stats_late_audio.audio_frames, 4);

    let mut demux1 = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded1 = Vec::new();
    demux1.push_bytes(&out_late_audio, &mut decoded1).unwrap();
    demux1.finish_eof().unwrap();
    let info1 = demux1.file_info().unwrap();
    assert_eq!(info1.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info1.audio_codec, Some(AudioCodecCommon::OPUS));
    assert_eq!(
        decoded1
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        2
    );
    assert_eq!(
        decoded1
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        4
    );

    // 2. Late video samples in Fmp4Muxer: VideoConfig + AudioConfig -> audio frames exceeding fragment
    //    threshold -> video IDR -> finish() -> demux verifies BOTH tracks and all frames!
    let mut out_late_video = Vec::new();
    let mut mux_late_video = Fmp4Muxer::new(
        &mut out_late_video,
        Fmp4MuxConfig {
            fragment_duration_ns: Some(40_000_000),
            max_fragment_duration_ns: 60_000_000,
            max_fragment_bytes: 12,
        },
    );
    mux_late_video.write_frame(&vcfg).unwrap();
    mux_late_video.write_frame(&acfg).unwrap();
    for i in 0..5u64 {
        mux_late_video
            .write_frame(&mk_opus_audio(i * 20_000_000))
            .unwrap();
    }
    mux_late_video
        .write_frame(&mk_video_idr(100_000_000))
        .unwrap();
    let stats_late_video = mux_late_video.finish().unwrap();
    assert_eq!(stats_late_video.video_frames, 1);
    assert_eq!(stats_late_video.audio_frames, 5);

    let mut demux2 = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded2 = Vec::new();
    demux2.push_bytes(&out_late_video, &mut decoded2).unwrap();
    demux2.finish_eof().unwrap();
    let info2 = demux2.file_info().unwrap();
    assert_eq!(info2.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info2.audio_codec, Some(AudioCodecCommon::OPUS));
    assert_eq!(
        decoded2
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        1
    );
    assert_eq!(
        decoded2
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        5
    );

    // 3. Uninitialized track arriving AFTER init_written in Fmp4Muxer must return an explicit Err.
    let mut out_uninit = Vec::new();
    let mut mux_uninit = Fmp4Muxer::new(&mut out_uninit, Fmp4MuxConfig::default());
    mux_uninit.write_frame(&vcfg).unwrap();
    mux_uninit.write_frame(&mk_video_idr(0)).unwrap();
    mux_uninit.write_frame(&mk_video_idr(33_333_333)).unwrap(); // writes video-only init
    assert!(mux_uninit.write_frame(&acfg).is_err());
    assert!(mux_uninit.write_frame(&mk_opus_audio(40_000_000)).is_err());

    // 4. Pre-init VideoConfig update before init / samples are committed succeeds across Fmp4Muxer,
    //    Fmp4StreamMuxEngine, and CmafSegmenter!
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let mut sps_updated = sps.clone();
    sps_updated.level_idc = sps.level_idc + 1;
    let updated_avcc = AvcDecoderConfigurationRecord::try_from((&sps_updated, &pps)).unwrap();
    let vcfg_updated = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(updated_avcc)),
        layer_id: None,
    };

    let mut pre_fmp4_out = Vec::new();
    let mut pre_fmp4 = Fmp4Muxer::new(&mut pre_fmp4_out, Fmp4MuxConfig::default());
    pre_fmp4.write_frame(&vcfg).unwrap();
    pre_fmp4.write_frame(&vcfg_updated).unwrap();
    pre_fmp4.write_frame(&mk_video_idr(0)).unwrap();
    assert_eq!(pre_fmp4.finish().unwrap().video_frames, 1);

    let mut pre_live = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    assert!(pre_live.push_frame_traced(&vcfg).unwrap().accepted);
    assert!(pre_live.push_frame_traced(&vcfg_updated).unwrap().accepted);
    assert!(pre_live.push_frame(&mk_video_idr(0)).unwrap().is_some());

    let mut pre_cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    pre_cmaf.push_frame(&vcfg).unwrap();
    pre_cmaf.push_frame(&vcfg_updated).unwrap();
    pre_cmaf.push_frame(&mk_video_idr(0)).unwrap();
    let cmaf_tail = pre_cmaf.finish().unwrap();
    assert!(cmaf_tail.iter().any(|e| matches!(e, CmafEvent::Segment(_))));

    // 5. Fmp4StreamMuxEngine and CmafSegmenter: when both configs are present, BOTH tracks are included
    //    in moov/mvex even when fragment #1 / part #0 only has samples for one track!
    let mut live_dual = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    let mut live_dual_bytes = Vec::new();
    live_dual.push_frame(&vcfg).unwrap();
    live_dual.push_frame(&acfg).unwrap();
    if let Some(b) = live_dual.push_frame(&mk_video_idr(0)).unwrap() {
        live_dual_bytes.extend_from_slice(&b);
    }
    for i in 0..4u64 {
        if let Some(b) = live_dual
            .push_frame(&mk_opus_audio(40_000_000 + i * 20_000_000))
            .unwrap()
        {
            live_dual_bytes.extend_from_slice(&b);
        }
    }
    if let Some(b) = live_dual.finish_eof().unwrap() {
        live_dual_bytes.extend_from_slice(&b);
    }
    let mut demux_dual = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded_dual = Vec::new();
    demux_dual
        .push_bytes(&live_dual_bytes, &mut decoded_dual)
        .unwrap();
    demux_dual.finish_eof().unwrap();
    assert_eq!(
        decoded_dual
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        1
    );
    assert_eq!(
        decoded_dual
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        4
    );

    // Pre-init conflicting config AFTER a sample was already buffered under the old config must error.
    let mut conflict_pre_init = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    conflict_pre_init.push_frame(&vcfg).unwrap();
    conflict_pre_init.push_frame(&mk_video_idr(0)).unwrap(); // buffered while waiting for AudioConfig
    assert!(!conflict_pre_init.init_emitted());
    assert!(conflict_pre_init.push_frame(&vcfg_updated).is_err());
}

#[test]
fn cmaf_silent_video_audio_fallback_cut_pause_resume_and_eos_duration() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ns: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ns: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    // 1. 1 video IDR at 0 ms + audio every 20 ms up to 1000 ms (0..=50 -> 0..1000 ms DTS, 1020 ms end)
    //    with max_segment_duration_ns = 500 ms -> emits complete segment(s) before EOS including forced
    //    non-independent fallback segment (independent == false), and finish() total duration ~1000..1020 ms!
    let mut seg1 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        min_segment_duration_ns: 250_000_000,
        target_segment_duration_ns: 500_000_000,
        part_target_duration_ns: 200_000_000,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut pre_eos_events = Vec::new();
    pre_eos_events.extend(seg1.push_frame(&vcfg).unwrap());
    pre_eos_events.extend(seg1.push_frame(&acfg).unwrap());
    pre_eos_events.extend(seg1.push_frame(&mk_video(0, true)).unwrap());
    for i in 0..50u64 {
        pre_eos_events.extend(seg1.push_frame(&mk_opus_audio(i * 20_000_000)).unwrap());
    }
    let pre_eos_segments: Vec<_> = pre_eos_events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !pre_eos_segments.is_empty(),
        "must emit at least one segment around 500 ms before EOS when video goes silent"
    );

    let mut all_events1 = pre_eos_events;
    all_events1.extend(seg1.finish().unwrap());
    let segments1: Vec<_> = all_events1
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(segments1.len() >= 2);
    assert!(segments1[0].independent);
    assert!(
        segments1[1..].iter().any(|s| !s.independent),
        "silent-video fallback segment without IDR must have independent == false"
    );
    let total_dur1: u64 = segments1.iter().map(|s| s.duration_ns).sum();
    assert!(
        (980_000_000..=1_040_000_000).contains(&total_dur1),
        "expected ~1000 ms total duration, got {total_dur1} ns"
    );

    // 2. Video pause then resume: IDR at 0 ms -> audio only for 600 ms -> video IDR resumes at 600..1200 ms.
    let mut seg2 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        min_segment_duration_ns: 300_000_000,
        target_segment_duration_ns: 500_000_000,
        part_target_duration_ns: 200_000_000,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();
    let mut events2 = Vec::new();
    events2.extend(seg2.push_frame(&vcfg).unwrap());
    events2.extend(seg2.push_frame(&acfg).unwrap());
    events2.extend(seg2.push_frame(&mk_video(0, true)).unwrap());
    for i in 0..30u64 {
        // 0..580 ms audio while video is paused
        events2.extend(seg2.push_frame(&mk_opus_audio(i * 20_000_000)).unwrap());
    }
    // Resume video at 600 ms..1200 ms (IDRs at 600 ms and 900 ms) + interleaved audio 600..1180 ms
    for step in 0..30u64 {
        let a_ts = 600_000_000 + step * 20_000_000;
        events2.extend(seg2.push_frame(&mk_opus_audio(a_ts)).unwrap());
        if step % 3 == 0 {
            let v_ts = 600_000_000 + (step / 3) * 60_000_000;
            let is_idr = v_ts == 600_000_000 || v_ts == 900_000_000;
            events2.extend(seg2.push_frame(&mk_video(v_ts, is_idr)).unwrap());
        }
    }
    events2.extend(seg2.finish().unwrap());

    let parts2: Vec<_> = events2
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Part(p) => Some(p),
            _ => None,
        })
        .collect();
    let segments2: Vec<_> = events2
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    // Every emitted part and segment must have real duration (no 1 ms clamping glitches!)
    for p in &parts2 {
        assert!(
            p.duration_ns >= 20_000_000,
            "part duration glitch detected: msn={} part={} duration_ns={}",
            p.msn,
            p.part_index,
            p.duration_ns
        );
    }
    assert!(
        segments2
            .windows(2)
            .all(|w| w[1].start_ns == w[0].start_ns + w[0].duration_ns)
    );
    // Resumed segments starting at >= 600 ms must recover video keyframe independence!
    assert!(
        segments2
            .iter()
            .filter(|s| s.start_ns >= 600_000_000)
            .all(|s| s.independent),
        "resumed video segments must be IDR-aligned independent=true: {segments2:?}"
    );
    let total_dur2: u64 = segments2.iter().map(|s| s.duration_ns).sum();
    assert!(
        (1_180_000_000..=1_260_000_000).contains(&total_dur2),
        "expected ~1200 ms total duration, got {total_dur2} ns"
    );

    // 3. Direct EOS after 1 IDR at 0 ms + 400 ms audio (20 frames * 20 ms) -> finish() duration ~400 ms!
    let mut seg3 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();
    let mut events3 = Vec::new();
    events3.extend(seg3.push_frame(&vcfg).unwrap());
    events3.extend(seg3.push_frame(&acfg).unwrap());
    events3.extend(seg3.push_frame(&mk_video(0, true)).unwrap());
    for i in 0..20u64 {
        events3.extend(seg3.push_frame(&mk_opus_audio(i * 20_000_000)).unwrap());
    }
    events3.extend(seg3.finish().unwrap());
    let segments3: Vec<_> = events3
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(segments3.len(), 1);
    assert_eq!(segments3[0].duration_ns, 400_000_000);
}

#[test]
fn fmp4_stream_mux_engine_flush_deadlines_for_low_latency_and_every_keyframe() {
    use std::time::{Duration, Instant};

    use mp4_adapter::live::FragmentMode;

    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ns: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ns: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    // 1. LowLatency mode with max_fragment_duration_ns = 200ms:
    //    poll_flush_delay() is None when empty, Some(200ms) (NOT 50ms!) when audio/samples are pending,
    //    poll_deadline at +50ms does NOT flush, and poll_deadline / poll_timeout at +200ms flushes!
    let mut ll_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::LowLatency {
            max_fragment_duration_ns: 200_000_000,
            flush_on_video_frame: false,
        },
        ..Default::default()
    })
    .unwrap();
    assert_eq!(ll_mux.poll_flush_delay(), None);
    ll_mux.push_frame(&vcfg).unwrap();
    ll_mux.push_frame(&acfg).unwrap();
    assert_eq!(ll_mux.poll_flush_delay(), None);

    let t0 = Instant::now();
    assert!(ll_mux.push_frame(&mk_opus_audio(0)).unwrap().is_none());
    assert_eq!(ll_mux.pending_samples(), 1);
    assert_eq!(ll_mux.poll_flush_delay(), Some(Duration::from_millis(200)));
    assert_eq!(
        ll_mux.next_deadline(t0),
        Some(t0 + Duration::from_millis(200))
    );

    // At +50ms, must NOT flush prematurely!
    assert!(
        ll_mux
            .poll_deadline(t0, t0 + Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
    assert_eq!(ll_mux.pending_samples(), 1);

    // At +200ms, flushes init + fragment!
    let flushed_ll = ll_mux
        .poll_deadline_traced(t0, t0 + Duration::from_millis(200))
        .unwrap();
    assert_eq!(flushed_ll.len(), 2);
    assert!(flushed_ll[0].is_init);
    assert_eq!(flushed_ll[1].audio_samples, 1);
    assert_eq!(ll_mux.pending_samples(), 0);
    assert_eq!(ll_mux.poll_flush_delay(), None);

    // 2. EveryKeyframe mode:
    //    - With default 10s safety ceiling: poll_flush_delay() is Some(10s), so 50ms / 200ms timers
    //      NEVER cut non-keyframe fragments!
    let mut kf_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 10_000_000_000,
        ..Default::default()
    })
    .unwrap();
    kf_mux.push_frame(&vcfg).unwrap();
    assert!(kf_mux.push_frame(&mk_video(0, true)).unwrap().is_none());
    assert!(
        kf_mux
            .push_frame(&mk_video(33_333_333, false))
            .unwrap()
            .is_none()
    );
    assert_eq!(kf_mux.poll_flush_delay(), Some(Duration::from_secs(10)));
    assert!(
        kf_mux
            .poll_deadline(t0, t0 + Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
    assert!(
        kf_mux
            .poll_deadline(t0, t0 + Duration::from_millis(200))
            .unwrap()
            .is_none()
    );
    assert_eq!(kf_mux.pending_samples(), 2);

    // Next IDR cuts the 2-frame GOP cleanly; remaining IDR is drained only by finish_eof() (or 10s ceiling).
    let idr2_trace = kf_mux
        .push_frame_traced(&mk_video(1_000_000_000, true))
        .unwrap();
    assert_eq!(idr2_trace.chunks_before_frame.len(), 2);
    assert_eq!(idr2_trace.chunks_before_frame[1].video_samples, 2);
    assert_eq!(kf_mux.pending_samples(), 1);

    // When max_fragment_duration_ns == 0 in EveryKeyframe, poll_flush_delay() is None and poll_timeout() is a no-op,
    // while finish_eof() still drains at EOF!
    let mut strict_kf = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 0,
        ..Default::default()
    })
    .unwrap();
    strict_kf.push_frame(&vcfg).unwrap();
    strict_kf.push_frame(&mk_video(0, true)).unwrap();
    assert_eq!(strict_kf.poll_flush_delay(), None);
    assert!(strict_kf.poll_timeout().unwrap().is_none());
    assert_eq!(strict_kf.pending_samples(), 1);
    assert!(strict_kf.finish_eof().unwrap().is_some());
    assert_eq!(strict_kf.pending_samples(), 0);
}

#[test]
fn cmaf_video_resume_single_keyframe_immediate_eos_matches_moof_timeline() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ms: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ms: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    events.extend(seg.push_frame(&acfg).unwrap());

    // Video DTS at 0, 40, 80 ms; Opus audio every 20 ms from 0..=660 ms;
    // then video resumes with a single IDR at 680 ms followed immediately by EOS.
    for ms in (0..=660u64).step_by(20) {
        if ms == 0 {
            events.extend(seg.push_frame(&mk_video(0, true)).unwrap());
        } else if ms == 40 || ms == 80 {
            events.extend(seg.push_frame(&mk_video(ms, false)).unwrap());
        }
        events.extend(seg.push_frame(&mk_opus_audio(ms)).unwrap());
    }
    events.extend(seg.push_frame(&mk_video(680, true)).unwrap());
    events.extend(seg.finish().unwrap());

    let segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    let last_seg = segments.last().expect("expected final resumed segment");
    assert_eq!(last_seg.start_ns, 680_000_000);
    assert_eq!(last_seg.duration_ns, 40_000_000);
    let playlist_end_ns = last_seg.start_ns + last_seg.duration_ns;
    assert_eq!(playlist_end_ns, 720_000_000);

    let boxes = extract_top_level_boxes(&last_seg.bytes);
    let mut saw_video_traf = false;
    for (box_type, payload) in &boxes {
        if *box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                if traf.tfhd.track_id == 1 {
                    saw_video_traf = true;
                    let tfdt = traf
                        .tfdt
                        .as_ref()
                        .expect("tfdt present")
                        .base_media_decode_time;
                    assert_eq!(tfdt, 61_200, "680ms at 90kHz must be 61200 ticks");
                    let default_dur = traf.tfhd.default_sample_duration.unwrap_or(0);
                    let trun_sum: u64 = traf
                        .truns
                        .iter()
                        .flat_map(|tr| tr.samples.iter())
                        .map(|s| u64::from(s.duration.unwrap_or(default_dur)))
                        .sum();
                    assert_eq!(
                        trun_sum, 3_600,
                        "single resumed video frame before EOS must preserve 40ms (3600 tick) step, not 600ms pause gap"
                    );
                    let media_end_ns = ((tfdt + trun_sum) * 1_000_000_000) / 90_000;
                    assert_eq!(
                        media_end_ns, playlist_end_ns,
                        "moof tfdt + sum(trun.duration) must match declared playlist segment end"
                    );
                }
            }
        }
    }
    assert!(
        saw_video_traf,
        "expected video traf in final resumed segment"
    );
}

#[test]
fn cmaf_video_resume_followed_by_next_frame_eos_revises_prediction_and_matches_moof() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ms: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ms: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    events.extend(seg.push_frame(&acfg).unwrap());

    // Video DTS 0, 40, 80 ms; Opus every 20 ms through 460 ms (covers 0..480 ms);
    // video resumes IDR at 480 ms, followed by another frame at 520 ms, then EOS.
    for ms in (0..=460u64).step_by(20) {
        if ms == 0 {
            events.extend(seg.push_frame(&mk_video(0, true)).unwrap());
        } else if ms == 40 || ms == 80 {
            events.extend(seg.push_frame(&mk_video(ms, false)).unwrap());
        }
        events.extend(seg.push_frame(&mk_opus_audio(ms)).unwrap());
    }
    events.extend(seg.push_frame(&mk_video(480, true)).unwrap());
    events.extend(seg.push_frame(&mk_video(520, false)).unwrap());
    events.extend(seg.finish().unwrap());

    let segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    let last_seg = segments.last().expect("expected final resumed segment");
    assert_eq!(last_seg.start_ns, 480_000_000);
    assert_eq!(last_seg.duration_ns, 80_000_000);
    let playlist_end_ns = last_seg.start_ns + last_seg.duration_ns;
    assert_eq!(playlist_end_ns, 560_000_000);

    let boxes = extract_top_level_boxes(&last_seg.bytes);
    let mut video_tfdt_start: Option<u64> = None;
    let mut video_trun_total: u64 = 0;
    for (box_type, payload) in &boxes {
        if *box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                if traf.tfhd.track_id == 1 {
                    let tfdt = traf
                        .tfdt
                        .as_ref()
                        .expect("tfdt present")
                        .base_media_decode_time;
                    video_tfdt_start.get_or_insert(tfdt);
                    let default_dur = traf.tfhd.default_sample_duration.unwrap_or(0);
                    let trun_sum: u64 = traf
                        .truns
                        .iter()
                        .flat_map(|tr| tr.samples.iter())
                        .map(|s| u64::from(s.duration.unwrap_or(default_dur)))
                        .sum();
                    video_trun_total += trun_sum;
                }
            }
        }
    }
    let tfdt = video_tfdt_start.expect("expected video traf in final segment");
    assert_eq!(tfdt, 43_200, "480ms at 90kHz must be 43200 ticks");
    assert_eq!(
        video_trun_total, 7_200,
        "two resumed 25fps video frames (480ms, 520ms) must total 80ms (7200 ticks)"
    );
    let media_end_ns = ((tfdt + video_trun_total) * 1_000_000_000) / 90_000;
    assert_eq!(
        media_end_ns, playlist_end_ns,
        "playlist end must match moof tfdt + sum(trun.duration) (560ms, not stale 880ms)"
    );
}

#[test]
fn mp4_and_fmp4_steady_1fps_video_preserves_last_frame_and_total_duration() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();

    let mut frames = vec![vcfg];
    for sec in 0..4u64 {
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(sec * 1_000_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        });
    }

    // 1. Standard MP4: stts must be 4 * 90000 (4.000000s), not 3 * 90000 + 1 * 3000 (3.033333s).
    let mut mp4_cursor = Cursor::new(Vec::new());
    let mut mp4_muxer = Mp4Muxer::new(&mut mp4_cursor);
    for frame in &frames {
        mp4_muxer.write_frame(frame).unwrap();
    }
    let mp4_stats = mp4_muxer.finish().unwrap();
    assert_eq!(mp4_stats.video_frames, 4);
    let mp4_bytes = Bytes::from(mp4_cursor.into_inner());
    let mp4_boxes = extract_top_level_boxes(&mp4_bytes);
    let (_, moov_payload) = mp4_boxes
        .iter()
        .find(|(cc, _)| *cc == FourCC::MOOV)
        .expect("moov present");
    let moov = MovieBox::decode_exact(moov_payload.clone()).unwrap();
    assert_eq!(moov.mvhd.duration, 4_000);
    let trak = &moov.tracks[0];
    assert_eq!(trak.mdia.mdhd.duration, 360_000);
    assert_eq!(
        trak.mdia.minf.stbl.stts.entries,
        vec![SttsEntry {
            sample_count: 4,
            sample_delta: 90_000,
        }]
    );

    // 2. Streaming fMP4 (`-g 1` splits every IDR into its own fragment):
    // each of the 4 fragments must have duration 90000 ticks, totaling 360000 ticks (4.000000s).
    let mut fmp4_vec = Vec::new();
    let mut fmp4_muxer = Fmp4Muxer::new(&mut fmp4_vec, Fmp4MuxConfig::default());
    for frame in &frames {
        fmp4_muxer.write_frame(frame).unwrap();
    }
    let fmp4_stats = fmp4_muxer.finish().unwrap();
    assert_eq!(fmp4_stats.video_frames, 4);
    assert_eq!(fmp4_stats.fragments_written, 4);
    let fmp4_bytes = Bytes::from(fmp4_vec);
    let fmp4_boxes = extract_top_level_boxes(&fmp4_bytes);
    let mut frag_durations = Vec::new();
    for (cc, payload) in &fmp4_boxes {
        if *cc == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                for trun in &traf.truns {
                    for s in &trun.samples {
                        frag_durations.push(s.duration.expect("explicit sample duration"));
                    }
                }
            }
        }
    }
    assert_eq!(frag_durations, vec![90_000, 90_000, 90_000, 90_000]);
}

#[test]
fn cmaf_low_fps_660ms_vp8_never_exceeds_max_segment_duration_ceiling() {
    use codec_common::video::{Vp8VideoConfig, reader::parse_nal_units_zero_copy};
    use wire_codec::NaluPackaging;

    let vcfg = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
            width: Some(320),
            height: Some(180),
            vpcc: Default::default(),
        })),
        layer_id: None,
    };
    // RFC 6386 §9.1: 3-byte frame tag (key=0, ver=0, show=1, part0_size=2 -> [0x50, 0x00, 0x00])
    // + keyframe sync [0x9D, 0x01, 0x2A] + width=320 (0x40, 0x01) + height=180 (0xB4, 0x00) + 2-byte partition0
    let vp8_kf = parse_nal_units_zero_copy(
        Bytes::from_static(&[
            0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00, 0x00, 0x00,
        ]),
        VideoCodecCommon::VP8,
        NaluPackaging::LengthPrefixed { len_bytes: 4 },
    )
    .unwrap();
    // RFC 6386 §9.1: interframe (key=1, ver=0, show=1, part0_size=2 -> [0x51, 0x00, 0x00]) + 2-byte partition0
    let vp8_inter = parse_nal_units_zero_copy(
        Bytes::from_static(&[0x51, 0x00, 0x00, 0x55, 0x66]),
        VideoCodecCommon::VP8,
        NaluPackaging::LengthPrefixed { len_bytes: 4 },
    )
    .unwrap();

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        max_segment_duration_ns: 10_000_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    for idx in 0..=17u64 {
        let is_key = idx == 0 || idx == 16;
        let frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(idx * 660_000_000),
            ),
            payload: if is_key {
                vp8_kf.clone()
            } else {
                vp8_inter.clone()
            },
        };
        events.extend(seg.push_frame(&frame).unwrap());
    }
    events.extend(seg.finish().unwrap());

    let segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        segments.len(),
        3,
        "frames 0..14 (9.90s), frame 15 (0.66s forced), frames 16..17 (1.32s IDR)"
    );
    assert_eq!(segments[0].duration_ns, 9_900_000_000);
    assert!(segments[0].independent);
    assert_eq!(segments[1].duration_ns, 660_000_000);
    assert!(!segments[1].independent);
    assert_eq!(segments[2].duration_ns, 1_320_000_000);
    assert!(segments[2].independent);
    for s in &segments {
        assert!(
            s.duration_ns <= 10_000_000_000,
            "segment {} duration {} exceeded 10s ceiling",
            s.msn,
            s.duration_ns
        );
        let rounded_secs = ((s.duration_ns as f64) / 1_000_000_000.0).round() as u64;
        assert!(
            rounded_secs <= 10,
            "RFC 8216 rounded EXTINF {} exceeded TARGETDURATION 10",
            rounded_secs
        );
    }
}
