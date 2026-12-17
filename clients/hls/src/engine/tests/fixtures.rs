pub(super) type Fmp4TrackFixture = (tokio_util::bytes::Bytes, Vec<tokio_util::bytes::Bytes>);

pub(super) fn build_av_fmp4_fixtures() -> (Fmp4TrackFixture, Fmp4TrackFixture, Fmp4TrackFixture) {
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
    use media_core::MediaFrame;
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(NON_IDR)).unwrap();
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = acfg.audio_format().unwrap();

    // 6 fragments of 500ms each (25 x 20ms frames per fragment = 150 video + 150 audio frames total across 3.0s).
    let mux_kind = |video: bool, audio: bool| -> (Bytes, Vec<Bytes>) {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: video,
            expect_audio: audio,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 500_000_000,
            ..Default::default()
        })
        .unwrap();
        if video {
            mux.push_frame_traced(&MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc.clone())),
                layer_id: None,
            })
            .unwrap();
        }
        if audio {
            mux.push_frame_traced(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg.clone()),
            })
            .unwrap();
        }
        let mut chunks = Vec::new();
        for i in 0..150u64 {
            let ts_ns = i * 20_000_000;
            let is_key = i.is_multiple_of(25);
            if video {
                chunks.extend(
                    mux.push_frame_traced(&MediaFrame::Video {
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
                            nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                        },
                    })
                    .unwrap()
                    .into_chunks(),
                );
            }
            if audio {
                chunks.extend(
                    mux.push_frame_traced(&MediaFrame::Audio {
                        frame_info: AudioFrameInfo::new(
                            AudioCodecCommon::OPUS,
                            FrameType::KeyFrame,
                            SampleRate::Hz48000,
                            SampleFormat::S16,
                            ChannelLayout::Stereo,
                            ts_ns,
                        ),
                        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                    })
                    .unwrap()
                    .into_chunks(),
                );
            }
        }
        chunks.extend(mux.flush_traced().unwrap());
        let init = chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
        let frags: Vec<Bytes> = chunks
            .into_iter()
            .filter(|c| !c.is_init)
            .map(|c| c.bytes)
            .collect();
        assert_eq!(frags.len(), 6);
        (init, frags)
    };

    (
        mux_kind(true, true),
        mux_kind(true, false),
        mux_kind(false, true),
    )
}
