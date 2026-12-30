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
    let mut rec = HevcDecoderConfigurationRecord::try_from_parameter_sets(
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
    )
    .unwrap();
    rec.length_size = HevcNaluLengthSize::FourBytes;
    rec.encode_to_bytes().unwrap()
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
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: None,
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

fn aac_config() -> MediaFrame {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    let asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let config = AudioConfig::from(asc);
    MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: config.audio_format().unwrap(),
        config: Box::new(config),
    }
}

fn aac_frame(ts_ns: u64, ch: ChannelLayout) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ch,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
    }
}

#[path = "adapter_tests/audio.rs"]
mod audio;
#[path = "adapter_tests/av2.rs"]
mod av2;
#[path = "adapter_tests/cmaf.rs"]
mod cmaf;
#[path = "adapter_tests/config.rs"]
mod config;
#[path = "adapter_tests/demux.rs"]
mod demux;
#[path = "adapter_tests/descriptions.rs"]
mod descriptions;
#[path = "adapter_tests/fragments.rs"]
mod fragments;
#[path = "adapter_tests/gaps.rs"]
mod gaps;
#[path = "adapter_tests/inventory.rs"]
mod inventory;
#[path = "adapter_tests/live.rs"]
mod live;
#[path = "adapter_tests/roundtrip.rs"]
mod roundtrip;
#[path = "adapter_tests/timing.rs"]
mod timing;
