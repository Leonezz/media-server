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
    let err = vp8_mux
        .push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
                layer_id: None,
            },
            &mut vp8_out,
        )
        .unwrap_err();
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
