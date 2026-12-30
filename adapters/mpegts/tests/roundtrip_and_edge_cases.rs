use bytes::{Bytes, BytesMut};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_ac3::Ac3Config;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{
        HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit,
        Vp8VideoConfig,
    },
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{hvcc::HevcDecoderConfigurationRecord, nalu::HevcNalUnit, params::HevcSps};
use codec_mp3::{Mp3Config, MpegVersion};
use media_core::MediaFrame;
use mpegts_adapter::{
    CcDiscontinuityPolicy, MpegTsAdapterError, MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer,
    MpegTsStreamDemuxEngine,
};
use mpegts_formats::{M2tsPacket, TS_PACKET_LEN, TsPacket};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

#[path = "roundtrip_and_edge_cases/vvc.rs"]
mod vvc;

const H264_SPS_A: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const H264_PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const H264_IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const H264_P: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

fn h264_config(level_delta: u8) -> (MediaFrame, NalUnit, NalUnit) {
    let mut sps_raw = H264_SPS_A.to_vec();
    sps_raw[3] = sps_raw[3].wrapping_add(level_delta);
    let sps_nal = NalUnit::decode_exact(Bytes::from(sps_raw)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(H264_PPS)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    (
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        },
        sps_nal,
        pps_nal,
    )
}

fn h264_video(pts_ns: u64, dts_ns: u64, key: bool) -> MediaFrame {
    let nal =
        NalUnit::decode_exact(Bytes::from_static(if key { H264_IDR } else { H264_P })).unwrap();
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::new(pts_ns, dts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![nal],
        },
    }
}

fn aac_config() -> MediaFrame {
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(asc))).unwrap()
}

fn aac_frame(ts_ns: u64, fill: u8) -> MediaFrame {
    let mut raw = vec![fill; 16];
    raw[0] = 0xE0; // ID_END
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from(raw),
    }
}

#[test]
fn h264_and_aac_mux_demux_roundtrip_even_with_one_byte_chunks() {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = BytesMut::new();
    let (vcfg, _, _) = h264_config(0);
    mux.push_frame(&vcfg, &mut out).unwrap();
    mux.push_frame(&aac_config(), &mut out).unwrap();
    mux.push_frame(&h264_video(0, 0, true), &mut out).unwrap();
    mux.push_frame(&aac_frame(0, 0x11), &mut out).unwrap();
    mux.push_frame(&h264_video(80_000_000, 40_000_000, false), &mut out)
        .unwrap();
    mux.push_frame(&aac_frame(21_333_333, 0x22), &mut out)
        .unwrap();
    assert_eq!(out.len() % TS_PACKET_LEN, 0);

    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut frames = Vec::new();
    for b in out.chunks(1) {
        demux.push_bytes(b, &mut frames).unwrap();
    }
    demux.finish_eof(&mut frames).unwrap();

    let v_count = frames
        .iter()
        .filter(|f| matches!(f.frame_video_codec(), Some(VideoCodecCommon::AVC)))
        .count();
    let a_count = frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    let has_vcfg = frames
        .iter()
        .any(|f| matches!(f, MediaFrame::VideoConfig { .. }));
    let has_acfg = frames
        .iter()
        .any(|f| matches!(f, MediaFrame::AudioConfig { .. }));
    assert!(has_vcfg && has_acfg);
    assert_eq!(v_count, 2);
    assert_eq!(a_count, 2);
    let info = demux.stream_info().unwrap();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::AAC));
}

#[test]
fn wraparound_33bit_preserves_positive_and_negative_bframe_cts() {
    let base = (1u64 << 33) - 90_000; // 1 second before 26.5h wrap
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: base,
        ..Default::default()
    })
    .unwrap();
    let mut out = BytesMut::new();
    let (vcfg, _, _) = h264_config(0);
    mux.push_frame(&vcfg, &mut out).unwrap();
    // Positive CTS (+80ms), crossing wrap (+1040ms), and negative CTS (-40ms).
    mux.push_frame(&h264_video(100_000_000, 100_000_000, true), &mut out)
        .unwrap();
    mux.push_frame(&h264_video(1_120_000_000, 1_040_000_000, false), &mut out)
        .unwrap();
    mux.push_frame(&h264_video(1_040_000_000, 1_080_000_000, false), &mut out)
        .unwrap();

    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&out, &mut frames).unwrap();
    demux.finish_eof(&mut frames).unwrap();

    let videos: Vec<(u64, u64)> = frames
        .into_iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => {
                Some((frame_info.timestamp.dts(), frame_info.timestamp.pts()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(videos.len(), 3);
    assert_eq!(videos[0], (0, 0));
    assert_eq!(videos[1], (940_000_000, 1_020_000_000)); // +80ms CTS across wrap
    assert_eq!(videos[2], (980_000_000, 940_000_000)); // -40ms negative CTS across wrap
    assert!(demux.latest_pcr().is_some());
}

#[test]
fn hevc_mp3_ac3_and_opus_roundtrip_and_m2ts_demux() {
    // Opus + HEVC + MP3 + AC-3 check: ensure Opus PMT descriptors and RDD 47 header roundtrip.
    let mut opus_mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut opus_ts = BytesMut::new();
    let opus_cfg = OpusConfig::default();
    opus_mux
        .push_frame(
            &MediaFrame::audio_config(0, AudioConfig::Opus(opus_cfg)).unwrap(),
            &mut opus_ts,
        )
        .unwrap();
    // Minimal 20ms mono SILK Opus packet (TOC=0x00 + 2 bytes payload).
    opus_mux
        .push_frame(
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    0,
                ),
                payload: Bytes::from_static(&[0x08, 0x00, 0x01]),
            },
            &mut opus_ts,
        )
        .unwrap();

    // Wrap TS packets into 192-byte BDAV M2TS stream and confirm stride detection & demux.
    let mut m2ts_buf = BytesMut::new();
    for chunk in opus_ts.as_chunks::<TS_PACKET_LEN>().0 {
        let pkt = TsPacket::decode_exact(Bytes::copy_from_slice(chunk)).unwrap();
        M2tsPacket {
            copy_permission_indicator: 0,
            arrival_time_stamp: 1234,
            packet: pkt,
        }
        .encode(&mut ByteWriter::new(&mut m2ts_buf))
        .unwrap();
    }
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&m2ts_buf, &mut frames).unwrap();
    demux.finish_eof(&mut frames).unwrap();
    assert!(frames.iter().any(|f| matches!(
        f,
        MediaFrame::AudioConfig {
            config, ..
        } if matches!(config.as_ref(), AudioConfig::Opus(_))
    )));
    assert!(frames.iter().any(|f| matches!(
        f,
        MediaFrame::Audio {
            payload, ..
        } if payload.as_ref() == [0x08, 0x00, 0x01]
    )));

    // MP3 mux/demux (minimal MPEG-1 Layer III 128 kbps 44.1 kHz frame = 417 bytes)
    let mut mp3_frame = vec![0u8; 417];
    mp3_frame[0] = 0xFF;
    mp3_frame[1] = 0xFB;
    mp3_frame[2] = 0x90;
    mp3_frame[3] = 0x64;
    let mut mp3_mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut mp3_ts = BytesMut::new();
    let mp3_cfg = Mp3Config::try_new(MpegVersion::Mpeg1, 44_100, 2).unwrap();
    mp3_mux
        .push_frame(
            &MediaFrame::audio_config(0, AudioConfig::Mp3(mp3_cfg)).unwrap(),
            &mut mp3_ts,
        )
        .unwrap();
    mp3_mux
        .push_frame(
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::MP3,
                    FrameType::KeyFrame,
                    SampleRate::Hz44100,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    0,
                ),
                payload: Bytes::from(mp3_frame),
            },
            &mut mp3_ts,
        )
        .unwrap();
    let mut mp3_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut mp3_out = Vec::new();
    mp3_demux.push_bytes(&mp3_ts, &mut mp3_out).unwrap();
    mp3_demux.finish_eof(&mut mp3_out).unwrap();
    assert_eq!(
        mp3_demux.stream_info().unwrap().audio_codec,
        Some(AudioCodecCommon::MP3)
    );
    assert!(
        mp3_out
            .iter()
            .any(|f| matches!(f, MediaFrame::Audio { .. }))
    );

    // AC-3 mux rejection/acceptance via real fixture from codec/ac3 tests
    let ac3_raw = include_bytes!("../../../codec/ac3/tests/surround.ac3");
    let ac3_cfg = Ac3Config::try_new(0, 8, 0, 7, true, 14).unwrap();
    let mut ac3_mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut ac3_ts = BytesMut::new();
    ac3_mux
        .push_frame(
            &MediaFrame::audio_config(0, AudioConfig::Ac3(ac3_cfg)).unwrap(),
            &mut ac3_ts,
        )
        .unwrap();
    ac3_mux
        .push_frame(
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AC3,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::from(&ac3_cfg),
                    0,
                ),
                payload: Bytes::copy_from_slice(&ac3_raw[..]),
            },
            &mut ac3_ts,
        )
        .unwrap();
    let mut ac3_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut ac3_out = Vec::new();
    ac3_demux.push_bytes(&ac3_ts, &mut ac3_out).unwrap();
    ac3_demux.finish_eof(&mut ac3_out).unwrap();
    assert_eq!(
        ac3_demux.stream_info().unwrap().audio_codec,
        Some(AudioCodecCommon::AC3)
    );
    assert!(
        ac3_out
            .iter()
            .any(|f| matches!(f, MediaFrame::Audio { .. }))
    );

    // HEVC mux/demux (verify VPS/SPS/PPS roundtrip)
    let vps = Bytes::from_static(&[
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0x95, 0x98, 0x09,
    ]);
    let sps = Bytes::from_static(&[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0,
        0x5a, 0x70, 0x80, 0x00, 0x01, 0xf4, 0x80, 0x00, 0x3a, 0x98, 0x04,
    ]);
    let pps = Bytes::from_static(&[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40]);
    let idr = Bytes::from_static(&[0x26, 0x01, 0xaf, 0x08, 0x40]);
    let sps_nal = HevcNalUnit::decode_exact(sps.clone()).unwrap();
    let parsed_sps = HevcSps::try_from(&sps_nal).unwrap();
    let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
        vec![vps],
        vec![sps],
        vec![pps],
        &parsed_sps,
    )
    .unwrap();
    let mut hevc_mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut hevc_ts = BytesMut::new();
    hevc_mux
        .push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Hevc(Box::new(HevcVideoConfig {
                    vps: None,
                    sps: Some(parsed_sps),
                    pps: None,
                    hvcc: Some(hvcc),
                }))),
                layer_id: None,
            },
            &mut hevc_ts,
        )
        .unwrap();
    hevc_mux
        .push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![HevcNalUnit::decode_exact(idr).unwrap()],
                },
            },
            &mut hevc_ts,
        )
        .unwrap();
    let mut hevc_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut hevc_out = Vec::new();
    hevc_demux.push_bytes(&hevc_ts, &mut hevc_out).unwrap();
    hevc_demux.finish_eof(&mut hevc_out).unwrap();
    assert_eq!(
        hevc_demux.stream_info().unwrap().video_codec,
        Some(VideoCodecCommon::HEVC)
    );
    assert!(
        hevc_out
            .iter()
            .any(|f| matches!(f, MediaFrame::Video { .. }))
    );
}

#[test]
fn inband_parameter_set_update_and_cc_discontinuity_and_budgets_and_rejections() {
    // 1. In-band SPS update emits a second VideoConfig.
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut ts = BytesMut::new();
    let (vcfg1, _, _) = h264_config(0);
    let (_, sps2, pps2) = h264_config(1);
    mux.push_frame(&vcfg1, &mut ts).unwrap();
    mux.push_frame(&h264_video(0, 0, true), &mut ts).unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(H264_IDR)).unwrap();
    mux.push_frame(
        &MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(1_000_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![sps2, pps2, idr],
            },
        },
        &mut ts,
    )
    .unwrap();
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut out = Vec::new();
    demux.push_bytes(&ts, &mut out).unwrap();
    demux.finish_eof(&mut out).unwrap();
    let cfg_count = out
        .iter()
        .filter(|f| matches!(f, MediaFrame::VideoConfig { .. }))
        .count();
    assert_eq!(cfg_count, 2);

    // 2. CC discontinuity: corrupt CC byte on the second video packet.
    let mut broken = ts.to_vec();
    let vid_positions: Vec<usize> = (0..broken.len())
        .step_by(TS_PACKET_LEN)
        .filter(|&off| {
            (((broken[off + 1] & 0x1F) as u16) << 8) | u16::from(broken[off + 2]) == 0x0100
        })
        .collect();
    assert!(vid_positions.len() >= 2);
    let p2 = vid_positions[1];
    broken[p2 + 3] = (broken[p2 + 3] & 0xF0) | ((broken[p2 + 3] + 3) & 0x0F);

    let mut strict = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        ..Default::default()
    });
    let err = strict.push_bytes(&broken, &mut Vec::new()).unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::ContinuityDiscontinuity { .. }
    ));

    let mut live = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::DropPesAndRecover,
        ..Default::default()
    });
    let mut recovered = Vec::new();
    live.push_bytes(&broken, &mut recovered).unwrap();
    live.finish_eof(&mut recovered).unwrap();
    assert_eq!(live.cc_discontinuities(), 1);

    // 3. PES packet budget exceeded triggers cleanly without panic or unbounded buffering.
    let mut pkt_budget_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        max_pes_packets: 2,
        ..Default::default()
    });
    let mut endless = BytesMut::new();
    let mut header_only = BytesMut::new();
    let (vcfg, _, _) = h264_config(0);
    let mut m2 = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    m2.push_frame(&vcfg, &mut header_only).unwrap();
    m2.push_frame(&h264_video(0, 0, true), &mut header_only)
        .unwrap();
    // Emit PAT + PMT + 1 video PUSI with unbounded length=0, then 3 continuation packets.
    endless.extend_from_slice(&header_only[..TS_PACKET_LEN * 2]);
    let mut p0 = vec![0u8; TS_PACKET_LEN];
    p0[0] = 0x47;
    p0[1] = 0x41; // PUSI=1, PID=0x0100
    p0[2] = 0x00;
    p0[3] = 0x10;
    p0[4..10].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0, 0x00, 0x00]); // unbounded PES
    p0[10..13].copy_from_slice(&[0x80, 0x80, 0x05]);
    p0[13..18].copy_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
    endless.extend_from_slice(&p0);
    for cc in 1..=3u8 {
        let mut cont = vec![0xAAu8; TS_PACKET_LEN];
        cont[0] = 0x47;
        cont[1] = 0x01;
        cont[2] = 0x00;
        cont[3] = 0x10 | cc;
        endless.extend_from_slice(&cont);
    }
    let err = pkt_budget_demux
        .push_bytes(&endless, &mut Vec::new())
        .unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::PesPacketBudgetExceeded { .. }
    ));

    // 4. Unsupported codec (VP8) is rejected before writing any bytes.
    let mut vp8_mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut vp8_out = BytesMut::new();
    let vp8 = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
        layer_id: None,
    };
    let err = vp8_mux.push_frame(&vp8, &mut vp8_out).unwrap_err();
    assert_eq!(vp8_mux.video_rejection(&vp8, &err), None);
    assert!(matches!(
        err,
        MpegTsAdapterError::UnsupportedVideoCodec(VideoCodecCommon::VP8)
    ));
    assert!(vp8_out.is_empty());

    // Keep unused import check satisfied.
    let _ = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };
}

#[test]
fn av2_assignment_and_unannounced_sample_do_not_mutate_the_audio_mux() {
    use codec_common::video::reader::parse_to_nal_units;

    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let video = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AV2,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(0),
        ),
        payload: parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap(),
    };
    let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
    let mut out = BytesMut::new();
    let audio = [aac_config(), aac_frame(0, 1), aac_frame(21_333_333, 2)];
    for frame in &audio[..2] {
        mux.push_frame(frame, &mut out).unwrap();
    }
    assert!(matches!(
        mux.check_video_assignment(VideoCodecCommon::AV2),
        Err(MpegTsAdapterError::UnsupportedVideoCodec(
            VideoCodecCommon::AV2
        ))
    ));
    let error = mux.push_frame(&video, &mut out).unwrap_err();
    assert_eq!(
        mux.video_rejection(&video, &error),
        Some(mpegts_adapter::VideoRejection::Transport)
    );
    mux.push_frame(&audio[2], &mut out).unwrap();

    let mut audio_only = MpegTsMuxer::new(Default::default()).unwrap();
    let mut expected = BytesMut::new();
    for frame in &audio {
        audio_only.push_frame(frame, &mut expected).unwrap();
    }
    assert_eq!(out, expected);
}

trait MediaFrameExt {
    fn frame_video_codec(&self) -> Option<VideoCodecCommon>;
}

impl MediaFrameExt for MediaFrame {
    fn frame_video_codec(&self) -> Option<VideoCodecCommon> {
        match self {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.codec_id),
            _ => None,
        }
    }
}

fn wrap_psi_packet(pid: mpegts_formats::Pid, cc: u8, section: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + section.len());
    payload.push(0x00); // pointer_field
    payload.extend_from_slice(section);
    let (pkt, _) = TsPacket::pack_payload(pid, true, cc, None, &payload).unwrap();
    let mut buf = BytesMut::with_capacity(TS_PACKET_LEN);
    pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
    buf.to_vec()
}

fn encode_pat(pmt_pid: u16, cc: u8) -> Vec<u8> {
    use mpegts_formats::{PatProgram, PatSection, Pid};
    let pat = PatSection::new(
        1,
        0,
        vec![PatProgram {
            program_number: 1,
            pid: Pid::new(pmt_pid).unwrap(),
        }],
    )
    .unwrap();
    let mut raw = BytesMut::new();
    pat.encode(&mut ByteWriter::new(&mut raw)).unwrap();
    wrap_psi_packet(Pid::PAT, cc, &raw)
}

fn encode_pmt(pmt_pid: u16, streams: Vec<mpegts_formats::PmtStream>, cc: u8) -> Vec<u8> {
    use mpegts_formats::{Pid, PmtSection};
    let pcr_pid = streams[0].elementary_pid;
    let pmt = PmtSection::new(1, 0, pcr_pid, vec![], streams).unwrap();
    let mut raw = BytesMut::new();
    pmt.encode(&mut ByteWriter::new(&mut raw)).unwrap();
    wrap_psi_packet(Pid::new(pmt_pid).unwrap(), cc, &raw)
}

#[test]
fn p0_1_multi_pid_pmt_budget_and_removed_pid_cleanup() {
    use mpegts_formats::{Pid, PmtStream, stream_type};

    // 1. PMT with 150 supported video/audio PIDs only retains the single selected video & audio PID.
    let mut es_list = Vec::new();
    for i in 0..75u16 {
        es_list.push(PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100 + i).unwrap(),
            descriptors: vec![],
        });
        es_list.push(PmtStream {
            stream_type: stream_type::AAC_ADTS,
            elementary_pid: Pid::new(0x0200 + i).unwrap(),
            descriptors: vec![],
        });
    }
    let mut stream = encode_pat(0x1000, 0);
    // Split large PMT across packets cleanly.
    let pmt =
        mpegts_formats::PmtSection::new(1, 0, Pid::new(0x0100).unwrap(), vec![], es_list).unwrap();
    let mut pmt_raw = BytesMut::new();
    pmt.encode(&mut ByteWriter::new(&mut pmt_raw)).unwrap();
    let mut pmt_sec = vec![0x00];
    pmt_sec.extend_from_slice(&pmt_raw);
    let mut cc = 0u8;
    for chunk in
        mpegts_formats::packetize_bytes(Pid::new(0x1000).unwrap(), &mut cc, true, None, &pmt_sec)
            .unwrap()
    {
        stream.extend_from_slice(&chunk);
    }
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    demux.push_bytes(&stream, &mut Vec::new()).unwrap();
    let info = demux.stream_info().unwrap();
    assert_eq!(info.video_pid, Some(Pid::new(0x0100).unwrap()));
    assert_eq!(info.audio_pid, Some(Pid::new(0x0200).unwrap()));

    // Non-selected PID 0x0101 must NOT buffer PES bytes or trigger PES packet budgets.
    let mut noise = BytesMut::new();
    for ncc in 0..10u8 {
        let mut p = vec![0xAAu8; TS_PACKET_LEN];
        p[0] = 0x47;
        p[1] = if ncc == 0 { 0x41 } else { 0x01 };
        p[2] = 0x01; // PID 0x0101 (unselected!)
        p[3] = 0x10 | (ncc & 0x0F);
        if ncc == 0 {
            p[4..10].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0, 0x00, 0x00]);
            p[10..13].copy_from_slice(&[0x80, 0x80, 0x05]);
            p[13..18].copy_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
        }
        noise.extend_from_slice(&p);
    }
    demux.push_bytes(&noise, &mut Vec::new()).unwrap();
    assert_eq!(demux.total_buffered_bytes(), 0);

    // 2. Global max_total_buffered_bytes returns TotalBufferBudgetExceeded.
    let mut tight = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        max_total_buffered_bytes: 512,
        max_pes_bytes: 64 * 1024,
        ..Default::default()
    });
    let mut big = encode_pat(0x1000, 0);
    big.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut p0 = vec![0xAAu8; TS_PACKET_LEN];
    p0[0] = 0x47;
    p0[1] = 0x41;
    p0[2] = 0x00;
    p0[3] = 0x10;
    p0[4..13].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05]);
    p0[13..18].copy_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
    big.extend_from_slice(&p0);
    for c in 1..=4u8 {
        let mut cont = vec![0xBBu8; TS_PACKET_LEN];
        cont[0] = 0x47;
        cont[1] = 0x01;
        cont[2] = 0x00;
        cont[3] = 0x10 | c;
        big.extend_from_slice(&cont);
    }
    let err = tight.push_bytes(&big, &mut Vec::new()).unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::TotalBufferBudgetExceeded { .. }
    ));

    // 3. Changing PMT PID via PAT clears partial pmt_asm.
    let mut d = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut seq = encode_pat(0x1000, 0);
    // Incomplete multi-packet PMT on 0x1000 (section_length = 0x0100 = 256B > 183B)
    let mut partial_pmt = vec![0x00, 0x02, 0xB1, 0x00, 0x00, 0x01, 0xC1, 0x00, 0x00];
    partial_pmt.resize(184, 0x00);
    let (pmt_p0, _) =
        TsPacket::pack_payload(Pid::new(0x1000).unwrap(), true, 0, None, &partial_pmt).unwrap();
    let mut b0 = BytesMut::new();
    pmt_p0.encode(&mut ByteWriter::new(&mut b0)).unwrap();
    seq.extend_from_slice(&b0);
    // Switch PAT to 0x1001 and emit valid PMT on 0x1001.
    seq.extend_from_slice(&encode_pat(0x1001, 1));
    seq.extend_from_slice(&encode_pmt(
        0x1001,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0150).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    d.push_bytes(&seq, &mut Vec::new()).unwrap();
    assert_eq!(
        d.stream_info().unwrap().video_pid,
        Some(Pid::new(0x0150).unwrap())
    );
    assert_eq!(d.total_buffered_bytes(), 0);
}

#[test]
fn p1_1_streaming_m2ts_lock_resync_window_and_edge_sync_losses() {
    use mpegts_formats::TsPacketStride;

    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut ts = BytesMut::new();
    let (vcfg, _, _) = h264_config(0);
    mux.push_frame(&vcfg, &mut ts).unwrap();
    mux.push_frame(&h264_video(0, 0, true), &mut ts).unwrap();

    // Wrap into 192-byte M2TS packets.
    let mut m2ts_packets = Vec::new();
    for (i, chunk) in ts.as_chunks::<TS_PACKET_LEN>().0.iter().enumerate() {
        let pkt = TsPacket::decode_exact(Bytes::copy_from_slice(chunk)).unwrap();
        let m = M2tsPacket {
            copy_permission_indicator: 0,
            arrival_time_stamp: (i as u32) * 100,
            packet: pkt,
        };
        let mut buf = BytesMut::with_capacity(192);
        m.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        m2ts_packets.push(buf.freeze());
    }

    // Two M2TS packets must not lock during push_bytes; finish_eof locks and decodes.
    let mut two_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut two = Vec::new();
    two.extend_from_slice(&m2ts_packets[0]);
    two.extend_from_slice(&m2ts_packets[1]);
    two_demux.push_bytes(&two, &mut Vec::new()).unwrap();
    assert_eq!(two_demux.stride(), None);
    two_demux.finish_eof(&mut Vec::new()).unwrap();
    assert_eq!(two_demux.stride(), Some(TsPacketStride::M2ts192));

    // Sync loss fed 1 byte at a time increments sync_losses once per loss event.
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut stream = Vec::new();
    for p in &m2ts_packets {
        stream.extend_from_slice(p);
    }
    demux.push_bytes(&stream, &mut Vec::new()).unwrap();
    assert_eq!(demux.sync_losses(), 0);
    // Feed 200 garbage bytes one byte at a time (> 192B M2TS packet len), then 3 valid M2TS packets.
    for _ in 0..200 {
        demux.push_bytes(&[0xEE], &mut Vec::new()).unwrap();
    }
    assert_eq!(demux.sync_losses(), 1);
    for p in m2ts_packets.iter().take(3) {
        demux.push_bytes(p, &mut Vec::new()).unwrap();
    }
    assert_eq!(demux.sync_losses(), 1);
}

#[test]
fn transport_gap_commits_short_psi_prefix_and_discards_partial_packet_bytes() {
    use mpegts_adapter::DemuxTraceEvent;
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut stream = BytesMut::new();
    mux.push_frame(&h264_config(0).0, &mut stream).unwrap();
    mux.push_frame(&h264_video(0, 0, true), &mut stream)
        .unwrap();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = Vec::new();
    let (tables, video) = stream.split_at(2 * TS_PACKET_LEN);

    demux.push_bytes(tables, &mut frames).unwrap();
    assert!(demux.stride().is_none());
    demux.notify_discontinuity(&mut frames).unwrap();
    assert_eq!(
        demux.stream_info().unwrap().video_codec,
        Some(VideoCodecCommon::AVC)
    );
    let partial = &video[..TS_PACKET_LEN / 2];
    demux.push_bytes(partial, &mut frames).unwrap();
    demux.notify_discontinuity(&mut frames).unwrap();
    assert!(frames.is_empty());
    assert_eq!(demux.buffered_bytes(), 0);

    let mut offset = None;
    demux
        .push_bytes_traced(video, |event| match event {
            DemuxTraceEvent::Packet(pkt) => {
                offset.get_or_insert(pkt.stream_offset);
            }
            DemuxTraceEvent::Frame(df) => frames.push(df.frame),
            DemuxTraceEvent::VideoPes(_) => panic!("parameter tracing is opt-in"),
            DemuxTraceEvent::Psi(_) => {}
        })
        .unwrap();
    demux.finish_eof(&mut frames).unwrap();
    assert_eq!(offset, Some((tables.len() + partial.len()) as u64));
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.is_video_key_frame())
            .count(),
        1
    );
}

#[test]
fn p1_4_strict_eof_incomplete_psi_pes_and_reset_transport() {
    use mpegts_formats::{Pid, PmtStream, stream_type};

    // Incomplete bounded PES overwritten by new PUSI in strict mode -> TruncatedAtEof.
    let mut base = encode_pat(0x1000, 0);
    base.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut d = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut p1 = vec![0x00u8; TS_PACKET_LEN];
    p1[0] = 0x47;
    p1[1] = 0x41;
    p1[2] = 0x00;
    p1[3] = 0x10;
    p1[4..13].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0, 0x02, 0x00, 0x80, 0x80, 0x05]);
    p1[13..18].copy_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
    let mut p2 = p1.clone();
    p2[3] = 0x11;
    base.extend_from_slice(&p1);
    base.extend_from_slice(&p2);
    let err = d.push_bytes(&base, &mut Vec::new()).unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::TruncatedAtEof { pid: 0x0100, .. }
    ));

    // Incomplete PMT at EOF in strict mode -> TruncatedAtEof (section_length = 0x0100 > 183B).
    let mut d_pmt = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut s = encode_pat(0x1000, 0);
    let mut half_pmt = vec![0x00, 0x02, 0xB1, 0x00, 0x00, 0x01, 0xC1, 0x00, 0x00];
    half_pmt.resize(184, 0x00);
    let (pmt_pkt, _) =
        TsPacket::pack_payload(Pid::new(0x1000).unwrap(), true, 0, None, &half_pmt).unwrap();
    let mut b = BytesMut::new();
    pmt_pkt.encode(&mut ByteWriter::new(&mut b)).unwrap();
    s.extend_from_slice(&b);
    d_pmt.push_bytes(&s, &mut Vec::new()).unwrap();
    assert!(matches!(
        d_pmt.finish_eof(&mut Vec::new()),
        Err(MpegTsAdapterError::TruncatedAtEof { pid: 0x1000, .. })
    ));

    // reset_transport preserves origin_ticks while clearing cc_trackers and partial buffers.
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: 90_000,
        ..Default::default()
    })
    .unwrap();
    let mut seg = BytesMut::new();
    let (vcfg, _, _) = h264_config(0);
    mux.push_frame(&vcfg, &mut seg).unwrap();
    mux.push_frame(&h264_video(0, 0, true), &mut seg).unwrap();
    let mut d2 = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        ..Default::default()
    });
    d2.push_bytes(&seg, &mut Vec::new()).unwrap();
    d2.finish_eof(&mut Vec::new()).unwrap();
    let origin = d2.origin_ticks().unwrap();
    d2.reset_transport();
    assert_eq!(d2.origin_ticks(), Some(origin));
    // Re-feeding segment starting from CC=0 succeeds after reset_transport!
    d2.push_bytes(&seg, &mut Vec::new()).unwrap();
    d2.finish_eof(&mut Vec::new()).unwrap();
}

#[test]
fn p1_5_tei_scrambling_pts_none_and_split_pes_header() {
    use mpegts_formats::{Pid, PmtStream, stream_type};

    // 1. TEI=1 in fail/strict mode returns TransportError (include 3 packets for streaming stride lock).
    let mut d = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        ..Default::default()
    });
    let mut pat = encode_pat(0x1000, 0);
    pat[1] |= 0x80; // TEI bit
    let mut null_raw = BytesMut::new();
    TsPacket::null_packet(0)
        .encode(&mut ByteWriter::new(&mut null_raw))
        .unwrap();
    pat.extend_from_slice(&null_raw);
    pat.extend_from_slice(&null_raw);
    assert!(matches!(
        d.push_bytes(&pat, &mut Vec::new()),
        Err(MpegTsAdapterError::TransportError { .. })
    ));

    // 2. Non-zero TS scrambling control returns ScrambledStreamUnsupported.
    let mut d2 = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut scrambled = encode_pat(0x1000, 0);
    scrambled[3] |= 0x80; // even key scrambling
    scrambled.extend_from_slice(&null_raw);
    scrambled.extend_from_slice(&null_raw);
    assert!(matches!(
        d2.push_bytes(&scrambled, &mut Vec::new()),
        Err(MpegTsAdapterError::ScrambledStreamUnsupported { .. })
    ));

    // 3. Split PesHeader across 2 TS packets (first packet carries only 4 bytes of PES header via AF stuffing).
    let mut s = encode_pat(0x1000, 0);
    s.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
    pes.extend_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
    pes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pes.extend_from_slice(H264_SPS_A);
    pes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pes.extend_from_slice(H264_PPS);
    pes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pes.extend_from_slice(H264_IDR);
    let (pkt0, _) =
        TsPacket::pack_payload(Pid::new(0x0100).unwrap(), true, 0, None, &pes[..4]).unwrap();
    let (pkt1, _) =
        TsPacket::pack_payload(Pid::new(0x0100).unwrap(), false, 1, None, &pes[4..]).unwrap();
    let mut b = BytesMut::new();
    pkt0.encode(&mut ByteWriter::new(&mut b)).unwrap();
    pkt1.encode(&mut ByteWriter::new(&mut b)).unwrap();
    s.extend_from_slice(&b);
    let mut d3 = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut out = Vec::new();
    d3.push_bytes(&s, &mut out).unwrap();
    d3.finish_eof(&mut out).unwrap();
    assert!(
        out.iter()
            .any(|f| matches!(f, MediaFrame::VideoConfig { .. }))
    );
    assert!(out.iter().any(|f| matches!(f, MediaFrame::Video { .. })));

    // 4. pts == None video PES extracts in-band SPS/PPS VideoConfig without emitting VCL frame.
    let mut s_nopts = encode_pat(0x1000, 0);
    s_nopts.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut pes_nopts = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x00, 0x00];
    pes_nopts.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pes_nopts.extend_from_slice(H264_SPS_A);
    pes_nopts.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pes_nopts.extend_from_slice(H264_PPS);
    pes_nopts.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    pes_nopts.extend_from_slice(H264_IDR);
    let (np, _) =
        TsPacket::pack_payload(Pid::new(0x0100).unwrap(), true, 0, None, &pes_nopts).unwrap();
    let mut nb = BytesMut::new();
    np.encode(&mut ByteWriter::new(&mut nb)).unwrap();
    s_nopts.extend_from_slice(&nb);
    let mut d4 = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut out4 = Vec::new();
    d4.push_bytes(&s_nopts, &mut out4).unwrap();
    d4.finish_eof(&mut out4).unwrap();
    assert_eq!(out4.len(), 1);
    assert!(matches!(out4[0], MediaFrame::VideoConfig { .. }));

    // 5. Audio continuation PES with pts == None emits frames using prior anchor.
    let mut s_aud = encode_pat(0x1000, 0);
    s_aud.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AAC_ADTS,
            elementary_pid: Pid::new(0x0101).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let adts_hdr = codec_aac::adts::AdtsHeader::from_asc(&asc, 6).unwrap();
    let mut adts_frame = BytesMut::new();
    adts_hdr
        .encode(&mut ByteWriter::new(&mut adts_frame))
        .unwrap();
    adts_frame.extend_from_slice(&[0x21, 0x1A, 0x45, 0x67, 0x89, 0xAB]);
    // PES 1 has PTS and first half of frame 2; PES 2 has pts == None and second half of frame 2.
    let mut ap1 = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00]; // wait: audio must have bounded len
    let len1 = 3 + 5 + adts_frame.len() + 5;
    ap1[4..6].copy_from_slice(&(len1 as u16).to_be_bytes());
    ap1.extend_from_slice(&[0x80, 0x80, 0x05, 0x21, 0x00, 0x01, 0x00, 0x01]);
    ap1.extend_from_slice(&adts_frame);
    ap1.extend_from_slice(&adts_frame[..5]);
    let rest_len = adts_frame.len() - 5;
    let len2 = 3 + rest_len;
    let mut ap2 = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x00, 0x00];
    ap2[4..6].copy_from_slice(&(len2 as u16).to_be_bytes());
    ap2.extend_from_slice(&adts_frame[5..]);
    let (ap_p1, _) =
        TsPacket::pack_payload(Pid::new(0x0101).unwrap(), true, 0, None, &ap1).unwrap();
    let (ap_p2, _) =
        TsPacket::pack_payload(Pid::new(0x0101).unwrap(), true, 1, None, &ap2).unwrap();
    let mut ab = BytesMut::new();
    ap_p1.encode(&mut ByteWriter::new(&mut ab)).unwrap();
    ap_p2.encode(&mut ByteWriter::new(&mut ab)).unwrap();
    s_aud.extend_from_slice(&ab);
    let mut d5 = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut out5 = Vec::new();
    d5.push_bytes(&s_aud, &mut out5).unwrap();
    d5.finish_eof(&mut out5).unwrap();
    let audio_frames: Vec<_> = out5
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Audio { frame_info, .. } => Some(frame_info.timestamp_nano),
            _ => None,
        })
        .collect();
    assert_eq!(audio_frames.len(), 2);
    assert!(audio_frames[1] > audio_frames[0]);
}

#[test]
fn p1_7_negative_preroll_audio_is_not_flattened_to_zero() {
    use mpegts_adapter::{TsClockUnwrapper, ticks_to_ns_u64};
    use mpegts_formats::Timestamp33;

    assert!(ticks_to_ns_u64(-500).is_err());
    let mut clock = TsClockUnwrapper::new();
    let _ = clock
        .unwrap_pts_dts(Timestamp33::new_masked(90_000), None)
        .unwrap();
    // -55 ms, -34 ms, -13 ms are skipped (`None`) rather than flattened to 0, 0, 0.
    assert_eq!(clock.audio_sample_ns_opt(85_000, 0, 48_000).unwrap(), None);
    assert_eq!(
        clock.audio_sample_ns_opt(85_000, 1024, 48_000).unwrap(),
        None
    );
    assert_eq!(
        clock.audio_sample_ns_opt(85_000, 2048, 48_000).unwrap(),
        None
    );
    let (ns3, _) = clock
        .audio_sample_ns_opt(85_000, 3072, 48_000)
        .unwrap()
        .unwrap();
    assert!(ns3 > 0);
}

#[test]
fn p1_8_muxer_validation_and_transactional_push_frame() {
    use mpegts_formats::Pid;

    // program_number == 0 rejected
    assert!(
        MpegTsMuxer::new(MpegTsMuxConfig {
            program_number: 0,
            ..Default::default()
        })
        .is_err()
    );
    // Reserved PID 0x0001..=0x000F rejected
    for pid in [0x0001u16, 0x0002, 0x000F] {
        assert!(
            MpegTsMuxer::new(MpegTsMuxConfig {
                video_pid: Pid::new(pid).unwrap(),
                ..Default::default()
            })
            .is_err()
        );
    }

    // Transactional rollback when VideoConfig update fails.
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = BytesMut::from(&b"PREFIX"[..]);
    let err = mux.push_frame(
        &MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 { nal_units: vec![] },
        },
        &mut out,
    );
    assert!(err.is_err());
    assert_eq!(&out[..], b"PREFIX");
    // Next valid push still starts cleanly with PAT/PMT CC=0.
    let (vcfg, _, _) = h264_config(0);
    mux.push_frame(&vcfg, &mut out).unwrap();
    mux.push_frame(&h264_video(0, 0, true), &mut out).unwrap();
    assert!(out.len() > 6);
}

#[test]
fn p2_1_multi_parameter_set_h264_and_ts204_demux() {
    use mpegts_formats::{Ts204Packet, TsPacketStride};

    // Build two distinct H.264 SPS (id=0 and id=1) and verify both land in AvcDecoderConfigurationRecord.
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut ts = BytesMut::new();
    let (vcfg0, sps0, pps0) = h264_config(0);
    let mut sps1_parsed = Sps::try_from(&sps0).unwrap();
    sps1_parsed.seq_parameter_set_id = 1;
    let sps1 = sps1_parsed.try_to_nalu().unwrap();
    let mut pps1_parsed = Pps::try_from((ChromaFormatIdc::Chroma420, &pps0)).unwrap();
    pps1_parsed.pic_parameter_set_id = 1;
    pps1_parsed.seq_parameter_set_id = 1;
    let pps1 = pps1_parsed.try_to_nalu().unwrap();

    mux.push_frame(&vcfg0, &mut ts).unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(H264_IDR)).unwrap();
    mux.push_frame(
        &MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![sps0, pps0, sps1, pps1, idr],
            },
        },
        &mut ts,
    )
    .unwrap();

    // Wrap into 204-byte DVB TS packets to verify both P2-1 and P2-5 together!
    let mut ts204_stream = BytesMut::new();
    for chunk in ts.as_chunks::<TS_PACKET_LEN>().0 {
        let pkt = TsPacket::decode_exact(Bytes::copy_from_slice(chunk)).unwrap();
        let p204 = Ts204Packet { packet: pkt };
        p204.encode(&mut ByteWriter::new(&mut ts204_stream))
            .unwrap();
    }
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut out = Vec::new();
    let mut raw_lens = Vec::new();
    demux
        .push_bytes_traced(&ts204_stream, |ev| match ev {
            mpegts_adapter::DemuxTraceEvent::Packet(dp) => raw_lens.push(dp.raw.len()),
            mpegts_adapter::DemuxTraceEvent::Frame(df) => out.push(df.frame),
            _ => {}
        })
        .unwrap();
    demux.finish_eof(&mut out).unwrap();
    assert_eq!(demux.stride(), Some(TsPacketStride::Ts204));
    assert!(raw_lens.iter().all(|&l| l == 204));
    let avcc_cfg = out
        .iter()
        .find_map(|f| match f {
            MediaFrame::VideoConfig { config, .. } => match config.as_ref() {
                VideoConfig::H264(h) => h.avc_decoder_configuration_record.as_ref(),
                _ => None,
            },
            _ => None,
        })
        .expect("avcc config");
    assert_eq!(avcc_cfg.sequence_parameter_sets.len(), 2);
    assert_eq!(avcc_cfg.picture_parameter_sets.len(), 2);
}

fn encode_video_pes_packets(
    pid: u16,
    cc: &mut u8,
    pts_raw: u64,
    dts_raw: Option<u64>,
    body: &[u8],
) -> Vec<u8> {
    use mpegts_formats::{PesHeader, Pid, Timestamp33};

    let pts = Timestamp33::new_masked(pts_raw);
    let dts = dts_raw.map(Timestamp33::new_masked);
    let mut hdr = PesHeader::with_timestamps(0xE0, 0, Some(pts), dts, true).unwrap();
    hdr.pes_packet_length = 0;
    let mut pes = BytesMut::new();
    hdr.encode(&mut ByteWriter::new(&mut pes)).unwrap();
    pes.extend_from_slice(body);
    let mut out = Vec::new();
    for pkt in
        mpegts_formats::packetize_bytes(Pid::new(pid).unwrap(), cc, true, None, &pes).unwrap()
    {
        out.extend_from_slice(&pkt);
    }
    out
}

fn avc_program() -> Vec<u8> {
    use mpegts_adapter::{DEFAULT_PMT_PID, DEFAULT_VIDEO_PID};
    use mpegts_formats::{Pid, PmtStream, stream_type};

    let mut ts = encode_pat(DEFAULT_PMT_PID, 0);
    ts.extend(encode_pmt(
        DEFAULT_PMT_PID,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(DEFAULT_VIDEO_PID).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    ts
}

#[test]
fn avc_full_id_spaces_keep_unpublished_chains_available_for_later_pictures() {
    use mpegts_adapter::DEFAULT_VIDEO_PID;
    use wire_codec::{BitWrite, MsbBitWriter, nalu::write_annexb_start_code};

    // AVC permits one more ID than avcC can count in each array. Exercise
    // both limits independently, then switch to the last ID and back at EOF.
    const LAST_SPS: u8 = AvcDecoderConfigurationRecord::MAX_SEQUENCE_PARAMETER_SETS as u8;
    const LAST_PPS: u8 = AvcDecoderConfigurationRecord::MAX_PICTURE_PARAMETER_SETS as u8;
    let (_, first_sps, first_pps) = h264_config(0);
    let mut sps = Sps::try_from(&first_sps).unwrap();
    let mut pps = Pps::try_from((ChromaFormatIdc::Chroma420, &first_pps)).unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(H264_IDR)).unwrap();
    let mut prefix = MsbBitWriter::new();
    prefix.write_ue(0).unwrap(); // first_mb_in_slice
    prefix.write_ue(2).unwrap(); // I slice
    prefix.write_ue(u64::from(LAST_PPS)).unwrap();
    prefix.write_rbsp_trailing_bits();
    let last_idr = NalUnit::new(idr.header, prefix.into_ebsp_bytes());
    for last_sps in [0, LAST_SPS] {
        let mut ts = avc_program();
        let mut cc = 0;
        let mut push = |index: u64, units: &[NalUnit]| {
            let mut body = BytesMut::new();
            let mut writer = ByteWriter::new(&mut body);
            for unit in units {
                write_annexb_start_code(&mut writer, true);
                unit.encode(&mut writer).unwrap();
            }
            ts.extend(encode_video_pes_packets(
                DEFAULT_VIDEO_PID,
                &mut cc,
                90_000 + index * 3600,
                None,
                &body,
            ));
        };
        push(0, &[first_sps.clone(), first_pps.clone(), idr.clone()]);
        let mut extra = Vec::new();
        for id in 1..=last_sps {
            sps.seq_parameter_set_id = id;
            extra.push(sps.try_to_nalu().unwrap());
        }
        for id in 1..=LAST_PPS {
            pps.pic_parameter_set_id = id;
            pps.seq_parameter_set_id = id % (last_sps + 1);
            extra.push(pps.try_to_nalu().unwrap());
        }
        extra.push(idr.clone());
        push(1, &extra);
        push(2, std::slice::from_ref(&last_idr));
        push(3, std::slice::from_ref(&idr));
        for enabled in [false, true] {
            let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
            demux.set_parameter_tracing(enabled);
            let mut frames = Vec::new();
            demux.push_bytes(&ts, &mut frames).unwrap();
            demux.finish_eof(&mut frames).unwrap();
            let mut selected = Vec::new();
            for frame in &frames {
                if let MediaFrame::VideoConfig { config, .. } = frame {
                    config.validate_parameter_sets().unwrap();
                    let VideoConfig::H264(avc) = config.as_ref() else {
                        panic!("expected AVC");
                    };
                    selected.push((
                        avc.pps.as_ref().unwrap().pic_parameter_set_id,
                        avc.sps.as_ref().unwrap().seq_parameter_set_id,
                    ));
                }
            }
            assert_eq!(selected, [(0, 0), (0, 0), (LAST_PPS, last_sps), (0, 0)]);
            assert_eq!(frames.iter().filter(|f| f.is_video_key_frame()).count(), 4);
        }
    }
}

#[test]
fn tracing_parameter_decisions_does_not_change_the_delivered_prefix() {
    use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind};
    use mpegts_adapter::{DEFAULT_VIDEO_PID, DemuxTraceEvent, VideoPesOutput};
    use wire_codec::nalu::write_annexb_start_code;

    let mut ts = avc_program();
    let truncated = &H264_SPS_A[..2];
    let mut cc = 0;
    for (i, nalus) in [
        &[H264_SPS_A][..],
        &[truncated, H264_SPS_A],
        &[H264_PPS, H264_IDR],
        &[H264_P],
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = BytesMut::new();
        let mut writer = ByteWriter::new(&mut body);
        for nalu in nalus {
            write_annexb_start_code(&mut writer, true);
            writer.write_slice(nalu);
        }
        ts.extend(encode_video_pes_packets(
            DEFAULT_VIDEO_PID,
            &mut cc,
            90_000 + i as u64 * 3600,
            None,
            &body,
        ));
    }
    let run = |enabled| {
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        demux.set_parameter_tracing(enabled);
        let mut delivered = Vec::new();
        let mut traces = Vec::new();
        let mut last_update = None;
        let mut on_event = |event: DemuxTraceEvent<'_>| match event {
            DemuxTraceEvent::VideoPes(pes) => {
                assert!(enabled);
                assert_eq!(pes.previous_update, last_update);
                assert_eq!(pes.omitted.count(), 0);
                assert_eq!(pes.omitted.first_ordinal(), None);
                if !pes.changes.is_empty() {
                    last_update = Some(pes.packet_seqs[0]);
                }
                for change in &pes.changes {
                    let fragments = mpegts_adapter::sub_slices_in_payload(
                        pes.payload_slices,
                        change.range.clone(),
                    );
                    let bytes: Vec<_> = fragments
                        .iter()
                        .flat_map(|s| {
                            let start = s.packet_seq as usize * TS_PACKET_LEN;
                            ts[start..][s.byte_range.clone()].iter().copied()
                        })
                        .collect();
                    let expected = match change.effect {
                        ParameterEffect::Rejected { .. } => truncated,
                        ParameterEffect::Installed(k) if k.kind == ParameterKind::Pps => H264_PPS,
                        _ => H264_SPS_A,
                    };
                    assert_eq!(bytes, expected);
                }
                traces.push((
                    pes.output,
                    pes.changes
                        .into_iter()
                        .map(|c| c.effect)
                        .collect::<Vec<_>>(),
                ));
            }
            DemuxTraceEvent::Frame(df) => delivered.push((
                df.frame.is_sequence_header(),
                df.frame.is_video_key_frame(),
                df.frame.get_decode_timestamp_ns(),
                df.packet_seqs,
                df.payload_slices,
            )),
            _ => {}
        };
        for chunk in ts.chunks(13) {
            demux.push_bytes_traced(chunk, &mut on_event).unwrap();
        }
        demux.finish_eof_traced(on_event).unwrap();
        (delivered, traces)
    };
    let (plain, none) = run(false);
    let (traced, changes) = run(true);
    assert!(none.is_empty());
    assert_eq!(plain.len(), 3);
    assert_eq!(traced, plain);
    let sps = ParameterKey::new(ParameterKind::Sps, 0);
    let pps = ParameterKey::new(ParameterKind::Pps, 0);
    assert_eq!(
        changes,
        [
            (
                VideoPesOutput::ParametersOnly,
                vec![ParameterEffect::Installed(sps)]
            ),
            (
                VideoPesOutput::ParametersOnly,
                vec![
                    ParameterEffect::Rejected {
                        kind: ParameterKind::Sps,
                        id: None
                    },
                    ParameterEffect::Unchanged(sps),
                ]
            ),
            (
                VideoPesOutput::ConfigurationAndSample,
                vec![ParameterEffect::Installed(pps)]
            ),
            (VideoPesOutput::Sample, vec![]),
        ]
    );
}

#[test]
fn packet_random_access_indicator_is_preserved_but_does_not_classify_the_picture() {
    use mpegts_adapter::{DEFAULT_PMT_PID, DEFAULT_VIDEO_PID, DemuxTraceEvent};
    use mpegts_formats::{Pid, PmtStream, stream_type};

    let pid = Pid::new(DEFAULT_VIDEO_PID).unwrap();
    for (codec, nalus, key) in [
        (stream_type::AVC, &[H264_P][..], false),
        (stream_type::AVC, &[H264_IDR], true),
        // x264 recovery_frame_cnt = 0 and 14 respectively.
        (
            stream_type::AVC,
            &[&[6, 6, 1, 0xc4, 0x80], &[0x41, 0x88, 0x84]],
            true,
        ),
        (
            stream_type::AVC,
            &[&[6, 6, 2, 0x1f, 0x10, 0x80], H264_P],
            false,
        ),
        (stream_type::HEVC, &[&[0x02, 1, 0xc0]], false), // TRAIL_R
        (
            stream_type::HEVC,
            &[&[0x26, 9, 0x80], &[0x02, 1, 0xc0]],
            false,
        ), // layer 1 IDR
        (stream_type::HEVC, &[&[0x2c, 1, 0x80]], false), // reserved IRAP
        (stream_type::HEVC, &[&[0x20, 1, 0x80]], true),  // BLA_W_LP
        (stream_type::HEVC, &[&[0x2a, 1, 0x80]], true),  // CRA
    ] {
        let mut bytes = encode_pat(DEFAULT_PMT_PID, 0);
        bytes.extend(encode_pmt(
            DEFAULT_PMT_PID,
            vec![PmtStream {
                stream_type: codec,
                elementary_pid: pid,
                descriptors: vec![],
            }],
            0,
        ));
        let mut body = Vec::new();
        for nal in nalus {
            body.extend_from_slice(&[0, 0, 1]);
            body.extend_from_slice(nal);
        }
        let pes = encode_video_pes_packets(pid.get(), &mut 0, 90_000, None, &body);
        let mut packet = TsPacket::decode_exact(Bytes::from(pes)).unwrap();
        packet
            .adaptation_field
            .as_mut()
            .unwrap()
            .random_access_indicator = !key;
        bytes.extend(packet.encode_to_vec().unwrap());

        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
        let mut claims = Vec::new();
        let mut pictures = Vec::new();
        let mut trace = |event: DemuxTraceEvent<'_>| match event {
            DemuxTraceEvent::Packet(p) if p.packet.pid == pid => {
                claims.push(
                    p.packet
                        .adaptation_field
                        .as_ref()
                        .unwrap()
                        .random_access_indicator,
                );
            }
            DemuxTraceEvent::Frame(frame) => {
                let MediaFrame::Video { payload, .. } = &frame.frame else {
                    panic!("expected a coded picture");
                };
                assert_eq!(payload.units_cnt(), nalus.len());
                let [source] = frame.payload_slices.as_slice() else {
                    panic!("expected one elementary payload slice");
                };
                assert_eq!(frame.packet_seqs.as_slice(), &[source.packet_seq]);
                assert_eq!(source.byte_range.len(), body.len());
                pictures.push(frame.frame.is_video_key_frame());
            }
            _ => {}
        };
        demux.push_bytes_traced(&bytes, &mut trace).unwrap();
        demux.finish_eof_traced(trace).unwrap();
        assert_eq!(claims, [!key]);
        assert_eq!(pictures, [key], "nalus: {nalus:x?}");
    }
}

fn encode_audio_pes_packets(pid: u16, cc: &mut u8, pts_raw: u64, body: &[u8]) -> Vec<u8> {
    use mpegts_formats::{PesHeader, Pid, Timestamp33};

    let pts = Timestamp33::new_masked(pts_raw);
    let hdr = PesHeader::with_timestamps(0xC0, body.len(), Some(pts), None, true).unwrap();
    let mut pes = BytesMut::new();
    hdr.encode(&mut ByteWriter::new(&mut pes)).unwrap();
    pes.extend_from_slice(body);
    let mut out = Vec::new();
    for pkt in
        mpegts_formats::packetize_bytes(Pid::new(pid).unwrap(), cc, true, None, &pes).unwrap()
    {
        out.extend_from_slice(&pkt);
    }
    out
}

const TEST_AAC_RDB: &[u8] = &[0x21, 0x1A, 0x45, 0x67, 0x89, 0xAB];

#[test]
fn issue_440_unified_av_clock_preroll_bframe_lead_and_out_of_range() {
    use mpegts_adapter::TsClockUnwrapper;
    use mpegts_formats::{Pid, PmtStream, Timestamp33, stream_type};

    // 1. Direct clock contract: paired HLS rendition where video starts before audio (unanchored vs anchored).
    let mut unanchored_audio = TsClockUnwrapper::new();
    let _ = unanchored_audio.unwrap_abs_ticks(Timestamp33::new_masked(90_000));
    // Re-test with B-frame decode lead after audio already anchored origin=90_000:
    let (dts_abs, pts_abs, dts_ns, pts_ns) = unanchored_audio
        .unwrap_pts_dts(
            Timestamp33::new_masked(93_600),
            Some(Timestamp33::new_masked(86_400)),
        )
        .unwrap();
    assert_eq!((dts_abs, pts_abs), (86_400, 93_600));
    assert_eq!(dts_ns, 0);
    assert_eq!(pts_ns, 40_000_000);
    let (_, _, dts_ns1, pts_ns1) = unanchored_audio
        .unwrap_pts_dts(
            Timestamp33::new_masked(90_000),
            Some(Timestamp33::new_masked(88_200)),
        )
        .unwrap();
    assert_eq!((dts_ns1, pts_ns1), (0, 0));
    let (_, _, dts_ns2, pts_ns2) = unanchored_audio
        .unwrap_pts_dts(
            Timestamp33::new_masked(95_400),
            Some(Timestamp33::new_masked(91_800)),
        )
        .unwrap();
    assert_eq!((dts_ns2, pts_ns2), (20_000_000, 60_000_000));

    // Bounded pre-origin video frame (pts < origin - 1ms, >= -2s) is skipped (`Ok(None)`).
    let mut paired_video = TsClockUnwrapper::new();
    paired_video.set_origin_ticks(90_000);
    assert_eq!(
        paired_video
            .unwrap_pts_dts_opt(
                Timestamp33::new_masked(85_000),
                Some(Timestamp33::new_masked(81_400))
            )
            .unwrap(),
        None
    );

    // > 2 s jump before origin must still fail with TimestampOutOfRange.
    let mut oob = TsClockUnwrapper::new();
    oob.set_origin_ticks(900_000);
    assert!(matches!(
        oob.unwrap_pts_dts_opt(
            Timestamp33::new_masked(900_000),
            Some(Timestamp33::new_masked(719_999))
        ),
        Err(MpegTsAdapterError::TimestampOutOfRange)
    ));
    assert!(matches!(
        oob.unwrap_pts_dts_opt(
            Timestamp33::new_masked(700_000),
            Some(Timestamp33::new_masked(690_000))
        ),
        Err(MpegTsAdapterError::TimestampOutOfRange)
    ));

    // 2. Audio-first TS stream where video starts with B-frame negative decode lead.
    let mut ts = encode_pat(0x1000, 0);
    ts.extend_from_slice(&encode_pmt(
        0x1000,
        vec![
            PmtStream {
                stream_type: stream_type::AVC,
                elementary_pid: Pid::new(0x0100).unwrap(),
                descriptors: vec![],
            },
            PmtStream {
                stream_type: stream_type::AAC_ADTS,
                elementary_pid: Pid::new(0x0101).unwrap(),
                descriptors: vec![],
            },
        ],
        0,
    ));
    let mut acc = 0u8;
    let asc = codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig::parse(&[
        0x12, 0x10,
    ])
    .unwrap();
    let adts_hdr = codec_aac::adts::AdtsHeader::from_asc(&asc, TEST_AAC_RDB.len()).unwrap();
    let mut adts_frame = adts_hdr.to_bytes().unwrap().to_vec();
    adts_frame.extend_from_slice(TEST_AAC_RDB);
    ts.extend_from_slice(&encode_audio_pes_packets(
        0x0101,
        &mut acc,
        90_000,
        &adts_frame,
    ));
    let mut vcc = 0u8;
    let mut vbody = Vec::new();
    for nal in [H264_SPS_A, H264_PPS, H264_IDR] {
        vbody.extend_from_slice(&[0, 0, 0, 1]);
        vbody.extend_from_slice(nal);
    }
    ts.extend_from_slice(&encode_video_pes_packets(
        0x0100,
        &mut vcc,
        90_000,
        Some(86_400),
        &vbody,
    ));
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&ts, &mut frames).unwrap();
    demux.finish_eof(&mut frames).unwrap();
    let video = frames
        .iter()
        .find_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp),
            _ => None,
        })
        .expect("video frame must not fail with TimestampOutOfRange");
    assert_eq!((video.dts(), video.pts()), (0, 0));

    // 3. Paired HLS renditions where video starts before audio (video has not emitted yet, audio set origin).
    let mut audio_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut video_demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut a_ts = encode_pat(0x1000, 0);
    a_ts.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AAC_ADTS,
            elementary_pid: Pid::new(0x0101).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut acc2 = 0u8;
    a_ts.extend_from_slice(&encode_audio_pes_packets(
        0x0101,
        &mut acc2,
        90_000,
        &adts_frame,
    ));
    let mut a_frames = Vec::new();
    audio_demux.push_bytes(&a_ts, &mut a_frames).unwrap();
    audio_demux.finish_eof(&mut a_frames).unwrap();
    video_demux.pair_timelines(&mut audio_demux);

    let mut v_ts = encode_pat(0x1000, 0);
    v_ts.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut vcc2 = 0u8;
    // First video frame is bounded preroll (pts=85_000 < 90_000) -> skipped while SPS/PPS cached;
    // second video frame has B-frame lead (dts=88_200, pts=91_800) -> emitted cleanly.
    v_ts.extend_from_slice(&encode_video_pes_packets(
        0x0100,
        &mut vcc2,
        85_000,
        Some(81_400),
        &vbody,
    ));
    v_ts.extend_from_slice(&encode_video_pes_packets(
        0x0100,
        &mut vcc2,
        91_800,
        Some(88_200),
        &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10],
    ));
    let mut v_frames = Vec::new();
    video_demux.push_bytes(&v_ts, &mut v_frames).unwrap();
    video_demux.finish_eof(&mut v_frames).unwrap();
    assert!(
        v_frames
            .iter()
            .any(|f| matches!(f, MediaFrame::VideoConfig { .. }))
    );
    let emitted_v: Vec<_> = v_frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => {
                Some((frame_info.timestamp.dts(), frame_info.timestamp.pts()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(emitted_v, vec![(0, 20_000_000)]);
}

#[test]
fn issue_440_dynamic_pat_pmt_shared_pid_and_same_pid_codec_switch() {
    use mpegts_formats::{PatProgram, PatSection, Pid, PmtSection, PmtStream, stream_type};

    let encode_pat_section = |programs: Vec<PatProgram>, cc: &mut u8| -> Vec<u8> {
        let pat = PatSection::new(1, 0, programs).unwrap();
        let mut raw = BytesMut::new();
        pat.encode(&mut ByteWriter::new(&mut raw)).unwrap();
        let mut sec = vec![0x00];
        sec.extend_from_slice(&raw);
        let mut out = Vec::new();
        for p in mpegts_formats::packetize_bytes(Pid::PAT, cc, true, None, &sec).unwrap() {
            out.extend_from_slice(&p);
        }
        out
    };
    let encode_pmt_for =
        |prog: u16, pmt_pid: u16, streams: Vec<PmtStream>, cc: &mut u8| -> Vec<u8> {
            let pmt = PmtSection::new(prog, 0, Pid::new(0x0100).unwrap(), vec![], streams).unwrap();
            let mut raw = BytesMut::new();
            pmt.encode(&mut ByteWriter::new(&mut raw)).unwrap();
            let mut sec = vec![0x00];
            sec.extend_from_slice(&raw);
            let mut out = Vec::new();
            for p in
                mpegts_formats::packetize_bytes(Pid::new(pmt_pid).unwrap(), cc, true, None, &sec)
                    .unwrap()
            {
                out.extend_from_slice(&p);
            }
            out
        };

    let mut pat_cc = 0u8;
    let mut pmt_cc = 0u8;
    let mut vcc = 0u8;
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        program_number: Some(1),
        ..Default::default()
    });
    let mut frames = Vec::new();

    // Start with program 1 on PMT 0x1000 carrying H.264 on PID 0x0100.
    let mut s = encode_pat_section(
        vec![PatProgram {
            program_number: 1,
            pid: Pid::new(0x1000).unwrap(),
        }],
        &mut pat_cc,
    );
    s.extend_from_slice(&encode_pmt_for(
        1,
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        &mut pmt_cc,
    ));
    let mut vbody = Vec::new();
    for nal in [H264_SPS_A, H264_PPS, H264_IDR] {
        vbody.extend_from_slice(&[0, 0, 0, 1]);
        vbody.extend_from_slice(nal);
    }
    s.extend_from_slice(&encode_video_pes_packets(
        0x0100, &mut vcc, 90_000, None, &vbody,
    ));
    demux.push_bytes(&s, &mut frames).unwrap();
    assert_eq!(
        demux.stream_info().unwrap().video_codec,
        Some(VideoCodecCommon::AVC)
    );

    // 1. Two programs sharing PMT PID 0x1000: PMT for program 2 must NOT overwrite program 1 state.
    let foreign_pmt = encode_pmt_for(
        2,
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::HEVC,
            elementary_pid: Pid::new(0x0200).unwrap(),
            descriptors: vec![],
        }],
        &mut pmt_cc,
    );
    demux.push_bytes(&foreign_pmt, &mut frames).unwrap();
    let info = demux.stream_info().unwrap();
    assert_eq!(info.program_number, 1);
    assert_eq!(info.video_pid, Some(Pid::new(0x0100).unwrap()));
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));

    // 2. PAT switches program 1's pmt_pid to 0x1001: old PID 0x0100 state must be cleared.
    frames.clear();
    let switch_pat = encode_pat_section(
        vec![PatProgram {
            program_number: 1,
            pid: Pid::new(0x1001).unwrap(),
        }],
        &mut pat_cc,
    );
    demux.push_bytes(&switch_pat, &mut frames).unwrap();
    assert!(demux.stream_info().is_none());
    let stale_vid = encode_video_pes_packets(0x0100, &mut vcc, 93_600, None, &vbody);
    demux.push_bytes(&stale_vid, &mut frames).unwrap();
    assert!(
        frames.is_empty(),
        "old ES PID must be inactive after PAT switches pmt_pid"
    );

    // 3. New PMT on 0x1001 registers H.264 on PID 0x0100, then same-PID codec change to AAC clears old state.
    let mut pmt2_cc = 0u8;
    let pmt_h264 = encode_pmt_for(
        1,
        0x1001,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        &mut pmt2_cc,
    );
    demux.push_bytes(&pmt_h264, &mut frames).unwrap();
    assert_eq!(
        demux.stream_info().unwrap().video_codec,
        Some(VideoCodecCommon::AVC)
    );
    let mut vcc_new = 0u8;
    let vid_again = encode_video_pes_packets(0x0100, &mut vcc_new, 97_200, None, &vbody);
    demux.push_bytes(&vid_again, &mut frames).unwrap();
    let pmt_aac_same_pid = encode_pmt_for(
        1,
        0x1001,
        vec![PmtStream {
            stream_type: stream_type::AAC_ADTS,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        &mut pmt2_cc,
    );
    demux.push_bytes(&pmt_aac_same_pid, &mut frames).unwrap();
    assert_eq!(demux.stream_info().unwrap().video_codec, None);
    assert_eq!(
        demux.stream_info().unwrap().audio_codec,
        Some(AudioCodecCommon::AAC)
    );
    let asc = codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig::parse(&[
        0x12, 0x10,
    ])
    .unwrap();
    let adts_hdr = codec_aac::adts::AdtsHeader::from_asc(&asc, TEST_AAC_RDB.len()).unwrap();
    let mut adts_frame = adts_hdr.to_bytes().unwrap().to_vec();
    adts_frame.extend_from_slice(TEST_AAC_RDB);
    let mut acc_same = 0u8;
    let aac_on_same_pid = encode_audio_pes_packets(0x0100, &mut acc_same, 100_800, &adts_frame);
    frames.clear();
    demux.push_bytes(&aac_on_same_pid, &mut frames).unwrap();
    assert!(
        frames.iter().any(|f| matches!(f, MediaFrame::Audio { .. })),
        "same-PID codec switch to AAC must clear old CC/PES state and decode cleanly"
    );

    // 4. PAT removes program 1: stream_info cleared and PID 0x0100 stops producing frames.
    let drop_pat = encode_pat_section(
        vec![PatProgram {
            program_number: 2,
            pid: Pid::new(0x1002).unwrap(),
        }],
        &mut pat_cc,
    );
    demux.push_bytes(&drop_pat, &mut frames).unwrap();
    assert!(demux.stream_info().is_none());
    frames.clear();
    let after_drop = encode_audio_pes_packets(0x0100, &mut acc_same, 104_400, &adts_frame);
    demux.push_bytes(&after_drop, &mut frames).unwrap();
    assert!(frames.is_empty());
}

#[test]
fn issue_440_mpts_isolation_adts_resync_opus_ctx_and_strict_psi_pusi() {
    use mpegts_formats::{Pid, PmtStream, stream_type};

    // 1. MPTS isolation: TEI=1 and scrambling on untracked PIDs do not abort strict demux.
    let mut s = encode_pat(0x1000, 0);
    s.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AAC_ADTS,
            elementary_pid: Pid::new(0x0101).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut bad_tei = vec![0xFFu8; TS_PACKET_LEN];
    bad_tei[0] = 0x47;
    bad_tei[1] = 0x82; // TEI=1, PID=0x0299 (untracked)
    bad_tei[2] = 0x99;
    bad_tei[3] = 0x10;
    s.extend_from_slice(&bad_tei);
    let mut bad_scr = vec![0xFFu8; TS_PACKET_LEN];
    bad_scr[0] = 0x47;
    bad_scr[1] = 0x02; // PID=0x0298 (untracked)
    bad_scr[2] = 0x98;
    bad_scr[3] = 0x90; // scrambling=10, payload only
    s.extend_from_slice(&bad_scr);

    // 2. Corrupt ADTS syncword before valid ADTS frame resyncs instead of aborting.
    let asc = codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig::parse(&[
        0x12, 0x10,
    ])
    .unwrap();
    let adts_hdr = codec_aac::adts::AdtsHeader::from_asc(&asc, TEST_AAC_RDB.len()).unwrap();
    let mut valid_adts = adts_hdr.to_bytes().unwrap().to_vec();
    valid_adts.extend_from_slice(TEST_AAC_RDB);
    // False ADTS header with valid-looking syncword and small frame_len=7, invalid profile/sampling_idx 15.
    let mut audio_payload = vec![0xFF, 0xF1, 0x3C, 0x80, 0x00, 0xE0, 0xFC];
    audio_payload.extend_from_slice(&valid_adts);
    let mut acc = 0u8;
    s.extend_from_slice(&encode_audio_pes_packets(
        0x0101,
        &mut acc,
        90_000,
        &audio_payload,
    ));

    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        strict_eof: true,
        ..Default::default()
    });
    let mut frames = Vec::new();
    demux.push_bytes(&s, &mut frames).unwrap();
    demux.finish_eof(&mut frames).unwrap();
    assert!(frames.iter().any(|f| matches!(f, MediaFrame::Audio { .. })));

    // 3. Invalid Opus control header preserves source error with context.
    let mut opus_stream = encode_pat(0x1000, 0);
    opus_stream.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::PES_PRIVATE_DATA,
            elementary_pid: Pid::new(0x0102).unwrap(),
            descriptors: vec![mpegts_formats::TsDescriptor::registration(*b"Opus")],
        }],
        0,
    ));
    let mut occ = 0u8;
    let bad_opus = [0x00u8, 0x00, 0x01, 0x02, 0x03];
    let mut opus_pes = BytesMut::new();
    mpegts_formats::PesHeader::with_timestamps(
        0xBD,
        bad_opus.len(),
        Some(mpegts_formats::Timestamp33::new_masked(90_000)),
        None,
        true,
    )
    .unwrap()
    .encode(&mut ByteWriter::new(&mut opus_pes))
    .unwrap();
    opus_pes.extend_from_slice(&bad_opus);
    for p in
        mpegts_formats::packetize_bytes(Pid::new(0x0102).unwrap(), &mut occ, true, None, &opus_pes)
            .unwrap()
    {
        opus_stream.extend_from_slice(&p);
    }
    let mut odemux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let err = odemux
        .push_bytes(&opus_stream, &mut Vec::new())
        .unwrap_err();
    assert!(matches!(err, MpegTsAdapterError::DecodeAudioAccessUnit(_)));
    assert!(std::error::Error::source(&err).is_some());

    // 4. strict_eof fails when a new PUSI interrupts an incomplete PSI section.
    let mut psi_stream = encode_pat(0x1000, 0);
    let mut pmt_p1 = vec![0xFFu8; TS_PACKET_LEN];
    pmt_p1[0] = 0x47;
    pmt_p1[1] = 0x50; // PUSI=1, PID=0x1000
    pmt_p1[2] = 0x00;
    pmt_p1[3] = 0x10; // CC=0
    pmt_p1[4] = 0x00; // pointer=0
    pmt_p1[5] = 0x02; // table_id=PMT
    pmt_p1[6] = 0xB1; // section_length=0x120 (exceeds 1 packet!)
    pmt_p1[7] = 0x20;
    let mut pmt_p2 = vec![0xFFu8; TS_PACKET_LEN];
    pmt_p2[0] = 0x47;
    pmt_p2[1] = 0x50; // PUSI=1 interrupts incomplete PMT!
    pmt_p2[2] = 0x00;
    pmt_p2[3] = 0x11; // CC=1
    pmt_p2[4] = 0x00; // pointer=0
    pmt_p2[5] = 0x02;
    pmt_p2[6] = 0xB0;
    pmt_p2[7] = 0x10;
    psi_stream.extend_from_slice(&pmt_p1);
    psi_stream.extend_from_slice(&pmt_p2);
    let mut pdemux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let err = pdemux.push_bytes(&psi_stream, &mut Vec::new()).unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::TruncatedAtEof { pid: 0x1000, .. }
    ));
}

#[test]
fn issue_440_multi_sps_id_uses_active_slice_dimensions() {
    use mpegts_formats::{Pid, PmtStream, stream_type};

    let sps0_nal = NalUnit::decode_exact(Bytes::from_static(H264_SPS_A)).unwrap();
    let pps0_nal = NalUnit::decode_exact(Bytes::from_static(H264_PPS)).unwrap();
    let sps0 = Sps::try_from(&sps0_nal).unwrap();
    let (w0, h0) = (
        sps0.get_video_width() as u32,
        sps0.get_video_height() as u32,
    );

    let mut sps1 = sps0.clone();
    sps1.seq_parameter_set_id = 1;
    sps1.pic_width_in_mbs_minus1 = sps0.pic_width_in_mbs_minus1 + 2;
    let (w1, h1) = (
        sps1.get_video_width() as u32,
        sps1.get_video_height() as u32,
    );
    assert_ne!(w0, w1);
    let sps1_nal = sps1.try_to_nalu().unwrap();

    let mut pps1 = Pps::try_from((ChromaFormatIdc::Chroma420, &pps0_nal)).unwrap();
    pps1.pic_parameter_set_id = 1;
    pps1.seq_parameter_set_id = 1;
    let pps1_nal = pps1.try_to_nalu().unwrap();

    // Build an IDR slice header referencing pps_id=1 (first_mb=0 ue(1), slice_type=7 ue(0001000), pps_id=1 ue(010)).
    let idr_pps1 = {
        use wire_codec::BitWrite;
        let mut bw = wire_codec::MsbBitWriter::new();
        bw.write_ue(0).unwrap();
        bw.write_ue(7).unwrap();
        bw.write_ue(1).unwrap();
        bw.write_bits(8, 0).unwrap();
        let body = bw.into_bytes();
        let mut raw = vec![0x65u8];
        raw.extend_from_slice(&body);
        raw
    };

    let mut s = encode_pat(0x1000, 0);
    s.extend_from_slice(&encode_pmt(
        0x1000,
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
        0,
    ));
    let mut vcc = 0u8;
    let mut pes1 = Vec::new();
    for nal in [
        H264_SPS_A,
        H264_PPS,
        &sps1_nal.encode_to_bytes().unwrap(),
        &pps1_nal.encode_to_bytes().unwrap(),
        &idr_pps1,
    ] {
        pes1.extend_from_slice(&[0, 0, 0, 1]);
        pes1.extend_from_slice(nal);
    }
    s.extend_from_slice(&encode_video_pes_packets(
        0x0100, &mut vcc, 90_000, None, &pes1,
    ));

    // Second PES switches back to PPS 0 -> SPS 0.
    let mut pes2 = Vec::new();
    pes2.extend_from_slice(&[0, 0, 0, 1]);
    pes2.extend_from_slice(H264_IDR);
    s.extend_from_slice(&encode_video_pes_packets(
        0x0100, &mut vcc, 93_600, None, &pes2,
    ));

    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&s, &mut frames).unwrap();
    demux.finish_eof(&mut frames).unwrap();

    let dims: Vec<(u32, u32)> = frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::VideoConfig { config, .. } => config.dimensions(),
            _ => None,
        })
        .collect();
    assert_eq!(dims, vec![(w1, h1), (w0, h0)]);
}
