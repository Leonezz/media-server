use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use flv_formats::tag::flv_tag_header::{FLVTagHeader, FLVTagType};
use rtmp_formats::{
    chunk::{ChunkMessageCommonHeader, reader::Reader, writer::Writer},
    commands::{
        ConnectCommandRequest, ConnectCommandRequestObject, CreateStreamCommandRequest,
        DeleteStreamCommand, PauseCommand, PlayCommand, PublishCommand, ReceiveVideoCommand,
        RtmpC2SCommands, RtmpS2CCommands, SeekCommand,
    },
    handshake::{C0S0Packet, C1S1Packet, Version, consts::RTMP_HANDSHAKE_SIZE},
    protocol_control::{ChunkSize, ProtocolControlMessage, SetChunkSize},
};
use stream_center::gop::MediaFrame;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteWriter, WireEncode};

use super::*;
use crate::errors::RtmpServerError;

fn test_config() -> RtmpSessionConfig {
    RtmpSessionConfig {
        chunk_size: ChunkSize::try_from(4096).unwrap(),
        write_timeout_ms: 5_000,
        read_timeout_ms: 10_000,
    }
}

fn sample_vp8_keyframe(ts_ms: u64) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ts_ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[
                0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
            ]),
        },
    }
}

fn assert_vp8_start(frames: &[MediaFrame], dts_ns: u64) {
    let [
        MediaFrame::VideoConfig {
            config,
            timestamp_nano,
            ..
        },
        key,
    ] = frames
    else {
        panic!("expected VP8 configuration followed by a keyframe")
    };
    assert_eq!(config.dimensions(), Some((320, 240)));
    assert_eq!(*timestamp_nano, dts_ns);
    assert!(key.is_video_key_frame());
    assert_eq!(key.get_decode_timestamp_ns(), dts_ns);
}

fn drive_simple_handshake(engine: &mut RtmpSessionEngine, now: Instant) -> BytesMut {
    let mut client_hs = BytesMut::new();
    C0S0Packet {
        version: Version::V3,
    }
    .encode(&mut ByteWriter::new(&mut client_hs))
    .unwrap();
    C1S1Packet {
        timestamp: Duration::from_millis(100),
        zeros: 0,
        random_bytes: [0x11; 1528],
    }
    .encode(&mut ByteWriter::new(&mut client_hs))
    .unwrap();
    client_hs.extend_from_slice(&[0x22; RTMP_HANDSHAKE_SIZE]);

    engine.feed_inbound(now, &client_hs);
    let ev = engine
        .step(now, 200, &[0x33; 1528], &[0x44; 1528])
        .unwrap()
        .expect("expected HandshakeCompleted");
    assert!(matches!(
        ev,
        RtmpEngineEvent::HandshakeCompleted {
            mode: RtmpHandshakeMode::Simple
        }
    ));
    let mut out = engine.take_outbound(now);
    // Strip S0+S1+S2 (3073 bytes), leaving post-handshake SetChunkSize chunk!
    out.advance(1 + 2 * RTMP_HANDSHAKE_SIZE);
    out
}

#[test]
fn handshake_preserves_the_declared_chunk_size_and_inbound_failure_is_atomic() {
    let now = Instant::now();
    let control = |raw: u32| {
        let mut bytes = vec![2, 0, 0, 0, 0, 0, 4, 1, 0, 0, 0, 0];
        bytes.extend_from_slice(&raw.to_be_bytes());
        bytes
    };
    for raw in [1u32, 0xff_ffff, 0x100_0000, 0x7fff_ffff] {
        let config = RtmpSessionConfig {
            chunk_size: ChunkSize::try_from(raw).unwrap(),
            ..test_config()
        };
        let mut engine = RtmpSessionEngine::new(config, now);
        assert_eq!(&drive_simple_handshake(&mut engine, now)[..], control(raw));
        assert_eq!(engine.stats().out_chunk_size, raw);
        assert_eq!(engine.stats().in_chunk_size, 128);
    }

    for invalid in [0, 0x8000_0000] {
        let mut engine = RtmpSessionEngine::new(test_config(), now);
        drive_simple_handshake(&mut engine, now);
        engine.feed_inbound(now, &control(0x100_0000));
        assert!(
            engine
                .step(now, 0, &[0; 1528], &[0; 1528])
                .unwrap()
                .is_none()
        );
        assert_eq!(engine.stats().in_chunk_size, 0x100_0000);
        engine.feed_inbound(now, &control(invalid));
        let error = engine.step(now, 0, &[0; 1528], &[0; 1528]).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<ChunkMessageError>(&error),
            Some(ChunkMessageError::InvalidChunkSize(n)) if *n == invalid
        ));
        assert_eq!(engine.stats().in_chunk_size, 0x100_0000);
        assert_eq!(engine.stats().out_chunk_size, 4096);
        assert!(engine.take_outbound(now).is_empty());
    }
}

fn decode_all_s2c(reader: &mut Reader, mut bytes: BytesMut) -> Vec<ChunkMessage> {
    let mut msgs = Vec::new();
    while !bytes.is_empty() {
        match reader.read_chunk(&mut bytes, false) {
            Ok(Some(rtmp_formats::chunk::reader::InboundChunkStep {
                completed: Some((msg, _)),
                ..
            })) => {
                if let RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }),
                ) = &msg.chunk_message_body
                {
                    reader.set_chunk_size(*chunk_size);
                }
                msgs.push(msg);
            }
            Ok(None) => break,
            Ok(Some(rtmp_formats::chunk::reader::InboundChunkStep {
                completed: None, ..
            })) => continue,
            Err(e) => panic!("unexpected s2c decode error: {e:?}"),
        }
    }
    msgs
}

fn sample_connect_request(app: &str, tc_url: &str) -> ConnectCommandRequest {
    ConnectCommandRequest::new(ConnectCommandRequestObject {
        app: app.to_owned(),
        flash_version: "FMLE/3.0".to_owned(),
        tc_url: tc_url.to_owned(),
        enhanced: rtmp_formats::commands::EnhancedRtmpCapabilities {
            four_cc_list: Some(vec!["hvc1".to_owned(), "av01".to_owned()]),
            ..Default::default()
        },
        ..Default::default()
    })
}

fn test_media_header(timestamp: u32) -> ChunkMessageCommonHeader {
    ChunkMessageCommonHeader {
        basic_header: chunk::ChunkBasicHeader::new(0, 6).unwrap(),
        timestamp,
        message_length: 0,
        message_type_id: rtmp_formats::message::RtmpMessageType::Audio.into(),
        message_stream_id: 1,
        extended_timestamp_enabled: false,
    }
}

#[test]
fn enhanced_aac_uses_asc_across_ordinary_and_aggregate_tags_and_resets_on_republish() {
    let now = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), now);
    let reply = RtmpPublishReply::PublishCommand;
    engine.accept_publish(now, &reply).unwrap();
    let audio = |body| RtmpUserMessageBody::Audio {
        payload: Bytes::from_static(body),
    };
    // 44.1 kHz mono ASC, then Enhanced AAC with a 500,000 ns ModEx offset.
    let config = b"\x90mp4a\x12\x08";
    let sample = b"\x97\x02\x07\xa1\x20\x01mp4a\x01\x02\x03";
    let cfg = engine
        .demux_rtmp_media(&test_media_header(0), audio(config))
        .unwrap();
    let [MediaFrame::AudioConfig { audio_format, .. }] = cfg.as_slice() else {
        panic!("expected config")
    };
    assert_eq!(audio_format.sample_rate.as_hz(), 44_100);
    assert_eq!(audio_format.channels.count(), 1);
    let ordinary = engine
        .demux_rtmp_media(&test_media_header(0xffff_ffea), audio(sample))
        .unwrap();
    // Aggregate carries offsets relative to the first sub-tag. The empty
    // sequence end is a control marker and emits no media frame.
    let mut aggregate = BytesMut::new();
    for (timestamp, bytes) in [
        (0xffff_fffe, sample.as_slice()),
        (1, sample),
        (11, b"\x92mp4a"),
    ] {
        let hdr = FLVTagHeader {
            tag_type: FLVTagType::Audio,
            data_size: bytes.len() as u32,
            timestamp,
            filter_enabled: false,
        };
        hdr.encode(&mut ByteWriter::new(&mut aggregate)).unwrap();
        aggregate.extend_from_slice(bytes);
        ByteWriter::new(&mut aggregate).write_u32_be(11 + bytes.len() as u32);
    }
    let batched = engine
        .demux_rtmp_media(
            &test_media_header(0xffff_fffe),
            RtmpUserMessageBody::Aggregate {
                payload: aggregate.freeze(),
            },
        )
        .unwrap();
    assert_eq!(ordinary.len(), 1);
    assert_eq!(batched.len(), 2);
    for (frame, ms) in
        ordinary
            .iter()
            .chain(&batched)
            .zip([0xffff_ffea, 0xffff_fffe, 0x1_0000_0001])
    {
        let MediaFrame::Audio {
            frame_info,
            payload,
        } = frame
        else {
            panic!("expected AAC")
        };
        assert_eq!(frame_info.format, *audio_format);
        assert_eq!(payload.as_ref(), &[1, 2, 3]);
        assert_eq!(frame_info.timestamp_nano, ms * 1_000_000 + 500_000);
    }
    engine
        .handle_delete_stream(DeleteStreamCommand::new(1.0))
        .unwrap();
    engine.accept_publish(now, &reply).unwrap();
    // The new stream may use another track ID and clock epoch on the same connection.
    let next = engine
        .demux_rtmp_media(&test_media_header(0), audio(b"\x95\x00mp4a\x07\x11\x90"))
        .unwrap();
    assert!(
        matches!(&next[0], MediaFrame::AudioConfig {audio_format, timestamp_nano: 0, ..}
        if audio_format.sample_rate.as_hz() == 48_000 && audio_format.channels.count() == 2)
    );
}

#[test]
fn legacy_aac_sequence_header_overrides_placeholder_stereo_flags() {
    let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
    let mut decode = |body| {
        engine
            .demux_rtmp_media(
                &test_media_header(0),
                RtmpUserMessageBody::Audio {
                    payload: Bytes::from_static(body),
                },
            )
            .unwrap()
    };
    decode(b"\xaf\x00\x12\x08");
    let frames = decode(b"\xaf\x01\x01\x02");
    assert!(matches!(&frames[0], MediaFrame::Audio { frame_info, .. }
        if frame_info.format.channels.count() == 1));
}

#[test]
fn playback_encodes_the_viewed_streams_nalu_length_independently_of_ingress() {
    let now = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), now);
    // Ingest AVC with a one-byte length prefix, then play an AVC source with two.
    let video = |body| RtmpUserMessageBody::Video {
        payload: Bytes::from_static(body),
    };
    engine
        .demux_rtmp_media(
            &test_media_header(0),
            video(b"\x17\x00\x00\x00\x00\x01\x42\x00\x1e\xfc\xe0\x00"),
        )
        .unwrap();
    let mut frames = engine
        .demux_rtmp_media(
            &test_media_header(10),
            video(b"\x17\x01\x00\x00\x00\x04\x65\x01\x02\x03"),
        )
        .unwrap();
    let mut config = FlvDemuxState::default()
        .demux_body(
            FLVTagType::Video,
            0,
            Bytes::from_static(b"\x17\x00\x00\x00\x00\x01\x42\x00\x1e\xfd\xe0\x00"),
        )
        .unwrap();
    engine
        .accept_play(now, PlaybackOptions::default(), false)
        .unwrap();
    engine.push_egress_frame(now, &mut config[0]).unwrap();
    engine.push_egress_frame(now, &mut frames[0]).unwrap();
    assert_eq!(engine.ingress_demux.video_nalu_length_for(0), 1);
    let messages = decode_all_s2c(&mut Reader::new(), engine.take_outbound(now));
    assert!(messages.iter().any(|m| matches!(&m.chunk_message_body,
        RtmpChunkMessageBody::RtmpUserMessage(body)
            if matches!(body.as_ref(), RtmpUserMessageBody::Video { payload }
                if payload.as_ref() == b"\x17\x01\x00\x00\x00\x00\x04\x65\x01\x02\x03")
    )));
}

#[test]
fn publish_rejects_distinct_tracks_in_one_tag_or_across_tags() {
    use flv_adapter::errors::FlvAdapterError;

    let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
    let video = |bytes| RtmpUserMessageBody::Video {
        payload: Bytes::from_static(bytes),
    };
    let audio = |bytes| RtmpUserMessageBody::Audio {
        payload: Bytes::from_static(bytes),
    };
    let mut decode = |body| engine.demux_rtmp_media(&test_media_header(0), body);
    // ManyTracks, one pair containing ID 0 and another with no ID 0.
    for msg in [
        video(b"\x96\x11vp08\x00\x00\x00\x01\x11\x07\x00\x00\x01\x11"),
        audio(b"\x95\x10mp4a\x05\x00\x00\x02\x12\x08\x07\x00\x00\x02\x11\x90"),
    ] {
        let error = decode(msg).unwrap_err();
        assert!(matches!(error, RtmpServerError::FlvDemux(_)));
        assert!(matches!(
            yams_diagnostics::find_source::<FlvAdapterError>(&error),
            Some(FlvAdapterError::MultipleTracks(_))
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "flv.multiple_tracks");
        assert_eq!(report.frames()[0].operation(), "rtmp.demux");
        assert!(report.to_string().contains("stream_id=1"));
    }
    // The first inter frame claims ID 7 without delivering undecodable media.
    let frames = decode(video(b"\xa6\x01vp08\x07\x31\x00\x00\x01")).unwrap();
    assert!(frames.is_empty());
    let error = decode(video(b"\xa6\x01vp08\x06\x31\x00\x00\x01")).unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<FlvAdapterError>(&error),
        Some(FlvAdapterError::MultipleTracks("video"))
    ));
    let frames = decode(video(
        b"\x96\x01vp08\x07\x10\x00\x00\x9d\x01\x2a\x40\x01\xf0\x00",
    ))
    .unwrap();
    assert_vp8_start(&frames, 0);
    assert!(frames.iter().all(|frame| frame.video_layer().is_none()));
    decode(audio(b"\x95\x00mp4a\x07\x11\x90")).unwrap();
    assert!(decode(audio(b"\x95\x00mp4a\x06\x12\x08")).is_err());
}

#[test]
fn unnegotiated_ac3_is_a_playback_rejection_without_a_media_chunk() {
    use codec_common::audio::{AudioCodecCommon, AudioConfig};
    use flv_adapter::errors::FlvAdapterError;

    let now = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), now);
    engine
        .accept_play(now, PlaybackOptions::default(), false)
        .unwrap();
    let pending = engine.pending_outbound_len();
    let input = include_bytes!("../../../../../codec/ac3/tests/surround.ac3");
    let config =
        AudioConfig::from_inband_frame(AudioCodecCommon::AC3, Bytes::from_static(input)).unwrap();
    let mut frame = MediaFrame::audio_config(0, config).unwrap();
    let error = engine.push_egress_frame(now, &mut frame).unwrap_err();
    assert!(matches!(
        error,
        RtmpServerError::UnsupportedPlaybackAudio(_)
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<FlvAdapterError>(&error),
        Some(FlvAdapterError::UnsupportedAudioCodec(
            AudioCodecCommon::AC3
        ))
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "flv.unsupported_audio_codec");
    assert_eq!(report.frames()[0].operation(), "rtmp.mux");
    assert_eq!(engine.pending_outbound_len(), pending);
}

#[test]
fn connect_result_advertises_local_ingest_capabilities_only_to_enhanced_peers() {
    let now = Instant::now();
    for enhanced in [false, true] {
        let mut engine = RtmpSessionEngine::new(test_config(), now);
        let mut connect = sample_connect_request("live", "rtmp://host/live");
        connect.command_object.enhanced.four_cc_list = enhanced.then(|| vec!["test".into()]);
        let mut outbound = drive_simple_handshake(&mut engine, now);
        let mut client = Writer::new();
        client.write_connect_request(connect).unwrap();
        engine.feed_inbound(now, &client.take_bytes());
        assert!(matches!(
            engine.step(now, 0, &[0; 1528], &[0; 1528]).unwrap(),
            Some(RtmpEngineEvent::Connected(..))
        ));
        outbound.extend_from_slice(&engine.take_outbound(now));
        let response = decode_all_s2c(&mut Reader::new(), outbound)
            .into_iter()
            .find_map(|chunk| {
                let RtmpChunkMessageBody::RtmpUserMessage(body) = chunk.chunk_message_body else {
                    return None;
                };
                let RtmpUserMessageBody::S2Command(RtmpS2CCommands::Connect(response)) = *body
                else {
                    return None;
                };
                Some(response.into_enhanced())
            })
            .expect("server must answer connect");
        assert_eq!(response.advertised(), enhanced);
        assert_eq!(response.supports_nano_offsets(), enhanced);
        assert_eq!(response.accepts_audio("mp4a"), enhanced);
        assert_eq!(response.accepts_video("avc1"), enhanced);
        assert!(!response.accepts_video("test"));
    }
}

#[test]
fn fractional_aac_egress_requires_modex_nano_and_fourcc_support() {
    use rtmp_formats::commands::{CapsExInfo, caps_ex_mask};

    let now = Instant::now();
    let source = b"\x97\x02\x07\xa1\x20\x01mp4a\x01";
    let mut frames = FlvDemuxState::default()
        .demux_body(FLVTagType::Audio, 12, Bytes::from_static(source))
        .unwrap();
    let both = caps_ex_mask::MOD_EX | caps_ex_mask::TIMESTAMP_NANO_OFFSET;
    for (caps, fourcc, enhanced) in [
        (0, true, false),
        (caps_ex_mask::MOD_EX, true, false),
        (caps_ex_mask::TIMESTAMP_NANO_OFFSET, true, false),
        (both, false, false),
        (both, true, true),
    ] {
        let mut engine = RtmpSessionEngine::new(test_config(), now);
        let mut connect = sample_connect_request("live", "rtmp://host/live");
        connect.command_object.enhanced.caps_ex_info = Some(CapsExInfo::from(caps));
        connect.command_object.enhanced.four_cc_list = fourcc.then(|| vec!["mp4a".into()]);
        engine
            .handle_c2s_command(RtmpC2SCommands::Connect(connect), &test_media_header(0))
            .unwrap();
        engine
            .accept_play(now, PlaybackOptions::default(), false)
            .unwrap();
        let mut reader = Reader::new();
        decode_all_s2c(&mut reader, engine.take_outbound(now));
        assert!(engine.push_egress_frame(now, &mut frames[0]).unwrap());
        let messages = decode_all_s2c(&mut reader, engine.take_outbound(now));
        let [message] = messages.as_slice() else {
            panic!("expected one audio message")
        };
        assert_eq!(message.header.timestamp, 12);
        let expected: &[u8] = if enhanced { source } else { b"\xaf\x01\x01" };
        assert!(matches!(&message.chunk_message_body,
            RtmpChunkMessageBody::RtmpUserMessage(body)
                if matches!(body.as_ref(), RtmpUserMessageBody::Audio { payload }
                    if payload.as_ref() == expected)
        ));
    }
}

#[test]
fn egress_wraps_unsigned_video_time_across_both_boundaries() {
    let now = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), now);
    engine
        .accept_play(now, PlaybackOptions::default(), false)
        .unwrap();
    let mut reader = Reader::new();
    decode_all_s2c(&mut reader, engine.take_outbound(now));
    for ms in [0x7fff_ffff, 0x8000_0000, 0xffff_fffe, 0x1_0000_0001] {
        let mut frame = sample_vp8_keyframe(ms);
        assert!(engine.push_egress_frame(now, &mut frame).unwrap());
        let messages = decode_all_s2c(&mut reader, engine.take_outbound(now));
        let [message] = messages.as_slice() else {
            panic!("expected one video message");
        };
        assert_eq!(message.header.timestamp, ms as u32);
        assert!(matches!(&message.chunk_message_body,
            RtmpChunkMessageBody::RtmpUserMessage(body)
                if matches!(body.as_ref(), RtmpUserMessageBody::Video { payload }
                    if payload.starts_with(b"\x91vp08"))
        ));
    }
}

#[test]
fn aggregate_prefix_precedes_one_failure_and_any_later_input() {
    use flv_adapter::errors::FlvAdapterError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let now = Instant::now();
    let valid = b"\x91vp08\x10\x00\x00\x9d\x01\x2a\x40\x01\xf0\x00";
    let sub_tag = |payload: &[u8], filtered| {
        let mut bytes = BytesMut::new();
        let mut writer = ByteWriter::new(&mut bytes);
        FLVTagHeader {
            tag_type: FLVTagType::Video,
            data_size: payload.len() as u32,
            timestamp: 60,
            filter_enabled: filtered,
        }
        .encode(&mut writer)
        .unwrap();
        writer.write_slice(payload);
        writer.write_u32_be(11 + payload.len() as u32);
        bytes
    };
    let prefix = sub_tag(valid, false);
    let mut wrong_size = prefix.clone();
    *wrong_size.last_mut().unwrap() = 1;
    for (bad, code) in [
        (wrong_size, "flv.previous_tag_size"),
        (sub_tag(b"PRIVATE", true), "flv.filtered_aggregate_tag"),
        (sub_tag(b"\x17", false), "wire.unexpected_eof"),
        (BytesMut::from(&b"\x09"[..]), "wire.unexpected_eof"),
    ] {
        for with_prefix in [false, true] {
            let mut engine = RtmpSessionEngine::new(test_config(), now);
            drive_simple_handshake(&mut engine, now);
            engine
                .accept_publish(now, &RtmpPublishReply::PublishCommand)
                .unwrap();
            let mut bytes = BytesMut::new();
            if with_prefix {
                bytes.extend_from_slice(&prefix);
            }
            bytes.extend_from_slice(&bad);
            let mut sender = Writer::new();
            let mut header = test_media_header(500);
            header.message_type_id = rtmp_formats::message::RtmpMessageType::Aggregate.into();
            header.message_length = bytes.len() as u32;
            sender
                .write(
                    ChunkMessage {
                        header,
                        chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                            RtmpUserMessageBody::Aggregate {
                                payload: bytes.freeze(),
                            },
                        )),
                    },
                    amf_formats::Version::Amf0,
                )
                .unwrap();
            sender
                .write_video_on_stream(1, Bytes::from_static(valid), 700)
                .unwrap();
            engine.feed_inbound(now, &sender.take_bytes());
            let step = |engine: &mut RtmpSessionEngine| engine.step(now, 0, &[0; 1528], &[0; 1528]);
            if with_prefix {
                let Some(RtmpEngineEvent::IngressMediaFrames(frames)) = step(&mut engine).unwrap()
                else {
                    panic!("expected complete aggregate prefix")
                };
                assert_vp8_start(&frames, 500_000_000);
                assert!(engine.needs_step());
            }
            let remaining = engine.buffered_input();
            let error = step(&mut engine).unwrap_err();
            if with_prefix {
                assert_eq!(engine.buffered_input(), remaining);
            }
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), code);
            assert_eq!(report.reason(), Some(&error.reason()));
            let index = if with_prefix { 1 } else { 0 };
            assert!(report.to_string().contains(&format!("index={index}")));
            assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
            if code == "flv.filtered_aggregate_tag" {
                assert!(matches!(
                    find_source::<FlvAdapterError>(&error),
                    Some(FlvAdapterError::FilteredAggregateTag {offset, ..})
                        if *offset == if with_prefix {prefix.len()} else {0}
                ));
            } else if code == "flv.previous_tag_size" {
                assert!(matches!(
                    find_source::<flv_formats::errors::FLVError>(&error),
                    Some(flv_formats::errors::FLVError::InvalidPreviousTagSize { actual: 1, .. })
                ));
            } else {
                assert!(matches!(
                    find_source::<wire_codec::WireCodecError>(&error),
                    Some(wire_codec::WireCodecError::UnexpectedEof { .. })
                ));
            }
            let Some(RtmpEngineEvent::IngressMediaFrames(frames)) = step(&mut engine).unwrap()
            else {
                panic!("expected next message without repeated prefix or error")
            };
            if with_prefix {
                assert_eq!(frames.len(), 1);
                assert!(frames[0].is_video_key_frame());
                assert_eq!(frames[0].get_decode_timestamp_ns(), 700_000_000);
            } else {
                assert_vp8_start(&frames, 700_000_000);
            }
            assert!(step(&mut engine).unwrap().is_none());
        }
    }
}

#[test]
fn sans_io_publish_pipeline_and_aggregate_over_4_3_seconds_no_panic() {
    let t0 = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), t0);
    let mut s2c_reader = Reader::new();

    let post_hs = drive_simple_handshake(&mut engine, t0);
    let hs_msgs = decode_all_s2c(&mut s2c_reader, post_hs);
    assert_eq!(hs_msgs.len(), 1);

    // Client pipelines Connect + CreateStream + Publish("cam1?token=xyz") + Aggregate at t=10_000ms (> 4.295s!)
    let mut c2s = Writer::new();
    c2s.write_set_chunk_size(ChunkSize::try_from(4096).unwrap())
        .unwrap();
    c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
        .unwrap();
    c2s.write_create_stream_request(CreateStreamCommandRequest::new(2.0))
        .unwrap();
    c2s.write_publish_request(PublishCommand::new("cam1?token=secret123", "live"))
        .unwrap();

    // Build an Aggregate message at timestamp 10_000ms (> u32::MAX / 1_000_000 = 4294ms!)
    // containing an Enhanced-FLV VP8 keyframe sub-tag at sub-timestamp 500ms and another at 533ms.
    let vp8_frame = sample_vp8_keyframe(0);
    let flv_tag = flv_adapter::media_frame_to_flv_tag(&vp8_frame, 4).unwrap();
    let sub_body = flv_tag.body_with_filter.encode_to_bytes().unwrap();

    let mut agg_payload = BytesMut::new();
    for sub_ts in [500u32, 533u32] {
        let hdr = FLVTagHeader {
            tag_type: FLVTagType::Video,
            data_size: sub_body.len() as u32,
            timestamp: sub_ts,
            filter_enabled: false,
        };
        let prev_size = 11 + sub_body.len() as u32;
        hdr.encode(&mut ByteWriter::new(&mut agg_payload)).unwrap();
        agg_payload.extend_from_slice(&sub_body);
        ByteWriter::new(&mut agg_payload).write_u32_be(prev_size);
    }

    c2s.write(
        ChunkMessage {
            header: ChunkMessageCommonHeader {
                basic_header: rtmp_formats::chunk::ChunkBasicHeader::new(0, 6).unwrap(),
                timestamp: 10_000,
                message_length: agg_payload.len() as u32,
                message_type_id: rtmp_formats::message::RtmpMessageType::Aggregate.into(),
                message_stream_id: 1,
                extended_timestamp_enabled: false,
            },
            chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                RtmpUserMessageBody::Aggregate {
                    payload: agg_payload.freeze(),
                },
            )),
        },
        amf_formats::Version::Amf0,
    )
    .unwrap();

    // Feed the entire pipelined stream at once!
    engine.feed_inbound(t0, &c2s.take_bytes());

    // 1. Connected event
    let ev1 = engine
        .step(t0, 200, &[0; 1528], &[0; 1528])
        .unwrap()
        .unwrap();
    assert!(matches!(ev1, RtmpEngineEvent::Connected(..)));

    // 2. PublishRequested event (with parsed query param `token=secret123`!)
    // Notice Aggregate behind `publish` is preserved in `in_buf` while `PendingPublish`!
    let ev2 = engine
        .step(t0, 200, &[0; 1528], &[0; 1528])
        .unwrap()
        .unwrap();
    let reply = match ev2 {
        RtmpEngineEvent::PublishRequested {
            intent,
            credential,
            reply,
        } => {
            assert_eq!(intent.stream.app(), "live");
            assert_eq!(intent.stream.stream_name(), "cam1");
            assert_eq!(credential, AuthCredential::QueryToken("secret123".into()));
            reply
        }
        other => panic!("expected PublishRequested, got {other:?}"),
    };
    assert!(
        engine
            .step(t0, 200, &[0; 1528], &[0; 1528])
            .unwrap()
            .is_none()
    );

    // Host approves publish
    engine.accept_publish(t0, &reply).unwrap();

    // 3. The aggregate yields one VP8 configuration and two pictures.
    let ev3 = engine
        .step(t0, 200, &[0; 1528], &[0; 1528])
        .unwrap()
        .unwrap();
    match ev3 {
        RtmpEngineEvent::IngressMediaFrames(frames) => {
            assert_eq!(frames.len(), 3);
            assert_vp8_start(&frames[..2], 10_000_000_000);
            assert_eq!(frames[1].get_presentation_timestamp_ns(), 10_000_000_000);
            assert!(frames[2].is_video_key_frame());
            assert_eq!(frames[2].get_presentation_timestamp_ns(), 10_033_000_000);
        }
        other => panic!("expected IngressMediaFrames, got {other:?}"),
    }
}

#[test]
fn play_session_processes_inbound_ping_ack_mute_and_pause_during_playback() {
    let t0 = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), t0);
    let mut s2c_reader = Reader::new();
    let _ = decode_all_s2c(&mut s2c_reader, drive_simple_handshake(&mut engine, t0));

    let mut c2s = Writer::new();
    c2s.write_window_ack_size_message(32).unwrap();
    c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
        .unwrap();
    c2s.write_create_stream_request(CreateStreamCommandRequest::new(2.0))
        .unwrap();
    c2s.write_play_request(PlayCommand::new("room42", -2, -1, true))
        .unwrap();

    engine.feed_inbound(t0, &c2s.take_bytes());
    assert!(matches!(
        engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap(),
        Some(RtmpEngineEvent::Connected(..))
    ));
    assert!(matches!(
        engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap(),
        Some(RtmpEngineEvent::PlayRequested {
            intent,
            reset: true,
            ..
        }) if intent.stream.stream_name() == "room42"
    ));

    engine
        .accept_play(t0, PlaybackOptions::default(), false)
        .unwrap();
    let _ = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));
    assert!(engine.is_playing());

    // Push a VP8 video frame -> delivered (`Ok(true)`)
    let mut video_frame = sample_vp8_keyframe(33);
    assert!(engine.push_egress_frame(t0, &mut video_frame).unwrap());
    let _ = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));

    // While actively playing, viewer sends `Ack(4096)`, `PingRequest(7777)`, and `ReceiveVideo(false)`!
    c2s.write_acknowledgement_message(4096).unwrap();
    c2s.write_ping_request(7777).unwrap();
    c2s.write_receive_video_request(ReceiveVideoCommand::new(false))
        .unwrap();

    engine.feed_inbound(t0, &c2s.take_bytes());
    assert!(
        engine
            .step(t0, 0, &[0; 1528], &[0; 1528])
            .unwrap()
            .is_none()
    );
    assert_eq!(engine.peer_acked_sequence(), Some(4096));
    assert!(!engine.play_state().unwrap().receive_video);

    // Verify server emitted PingResponse(7777) (and Acknowledgement due to WindowAckSize=64)!
    let s2c_msgs = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));
    assert!(s2c_msgs.iter().any(|m| matches!(
        m.chunk_message_body,
        RtmpChunkMessageBody::UserControl(UserControlEvent::PingResponse { timestamp: 7777 })
    )));
    assert!(s2c_msgs.iter().any(|m| matches!(
        m.chunk_message_body,
        RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::Ack(_))
    )));

    // Coded video frame is now filtered out (`Ok(false)`), without blocking or panicking!
    assert!(!engine.push_egress_frame(t0, &mut video_frame).unwrap());

    // Viewer sends Pause(true) -> Pause.Notify, then Pause(false) + ReceiveVideo(true) -> video resumes!
    c2s.write_pause_request(PauseCommand::new(true, 0)).unwrap();
    engine.feed_inbound(t0, &c2s.take_bytes());
    let _ = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
    assert!(engine.play_state().unwrap().paused);
    let pause_msgs = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));
    assert!(pause_msgs.iter().any(|m| matches!(
        &m.chunk_message_body,
        RtmpChunkMessageBody::RtmpUserMessage(body)
            if matches!(**body, RtmpUserMessageBody::S2Command(RtmpS2CCommands::OnStatus(_)))
    )));

    c2s.write_receive_video_request(ReceiveVideoCommand::new(true))
        .unwrap();
    c2s.write_pause_request(PauseCommand::new(false, 0))
        .unwrap();
    engine.feed_inbound(t0, &c2s.take_bytes());
    let _ = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
    let _ = engine.take_outbound(t0);
    assert!(engine.push_egress_frame(t0, &mut video_frame).unwrap());
}

fn fc_unpublish(target: Option<&str>) -> RtmpC2SCommands {
    RtmpC2SCommands::Call(rtmp_formats::commands::CallCommandRequest {
        procedure_name: "FCUnpublish".to_owned(),
        transaction_id: 6.0,
        command_object: None,
        optional_arguments: target.map(|name| {
            either::Either::Left(amf_formats::string(
                name.to_owned(),
                amf_formats::Version::Amf0,
            ))
        }),
    })
}

#[test]
fn connect_and_target_credentials_are_scoped_and_never_projected() {
    use stream_types::{ReplayPolicy, TrackSelection};

    let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
    let header = test_media_header(0);
    let mut connect = sample_connect_request(
        "l%69ve?token=PRIVATE-connect",
        "rtmp://host/live?token=PRIVATE-ignored",
    );
    connect.command_object.flash_version = "PRIVATE-flash".into();
    connect.command_object.enhanced.four_cc_list = Some(vec![
        "PRIVATE-codec".into(),
        "av01".into(),
        "hev1".into(),
        "Opus".into(),
        "opus".into(),
    ]);
    engine
        .handle_c2s_command(RtmpC2SCommands::Connect(connect), &header)
        .unwrap();
    let connected = engine.events.pop_front().unwrap();
    assert!(!format!("{connected:?}").contains("PRIVATE"));
    let RtmpEngineEvent::Connected(info, connect_credential) = connected else {
        panic!()
    };
    assert_eq!(info.app, "live");
    assert_eq!(
        connect_credential,
        AuthCredential::QueryToken("PRIVATE-connect".into())
    );
    assert_eq!(info.four_cc_list, ["av01", "hev1", "Opus"]);

    for raw in [
        "cam?token=",
        "cam?token=PRIVATE&token=other",
        "cam?tracks=audio&layer=high",
        "bad%2Fname",
        "cam?token=PRIVATE%zz",
    ] {
        let command = RtmpC2SCommands::Play(PlayCommand::new(raw, -2, -1, false));
        let err = engine.handle_c2s_command(command, &header).unwrap_err();
        assert!(!format!("{err:?} {err}").contains("PRIVATE"));
        assert!(engine.events.is_empty());
    }
    let command = RtmpC2SCommands::Play(PlayCommand::new(
        "cam%252B?token=PRIVATE-target&tracks=video&replayGops=0&layer=Auto",
        -2,
        -1,
        false,
    ));
    engine.handle_c2s_command(command, &header).unwrap();
    let play = engine.events.pop_front().unwrap();
    assert!(!format!("{play:?}").contains("PRIVATE"));
    let RtmpEngineEvent::PlayRequested {
        intent, credential, ..
    } = play
    else {
        panic!()
    };
    assert_eq!(
        credential,
        AuthCredential::QueryToken("PRIVATE-target".into())
    );
    assert_eq!(intent.stream.stream_name(), "cam%2B");
    assert_eq!(intent.options.tracks(), TrackSelection::VideoOnly);
    assert_eq!(intent.options.replay(), ReplayPolicy::LiveOnly);
    assert_eq!(intent.options.preferred_layer(), Some("Auto"));
    engine
        .accept_play(Instant::now(), intent.options, false)
        .unwrap();
    let command = RtmpC2SCommands::Publish(PublishCommand::new("other", "live"));
    engine.handle_c2s_command(command, &header).unwrap();
    let Some(RtmpEngineEvent::PublishRequested { credential, .. }) = engine.events.pop_front()
    else {
        panic!()
    };
    assert_eq!(credential, AuthCredential::None);
}

#[test]
fn tc_url_is_never_a_credential_source() {
    let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
    let header = test_media_header(0);
    let connect = sample_connect_request("live", "rtmp://host/live?token=PRIVATE");
    engine
        .handle_c2s_command(RtmpC2SCommands::Connect(connect), &header)
        .unwrap();
    assert!(matches!(
        engine.events.pop_front(),
        Some(RtmpEngineEvent::Connected(_, AuthCredential::None))
    ));
    for app in [
        "live?tracks=audio",
        "live?token=",
        "live?token=a&token=b",
        "a/b",
    ] {
        let mut other = RtmpSessionEngine::new(test_config(), Instant::now());
        let connect = sample_connect_request(app, "rtmp://host/live?token=PRIVATE");
        assert!(
            other
                .handle_c2s_command(RtmpC2SCommands::Connect(connect), &header)
                .is_err()
        );
        assert!(other.events.is_empty());
    }
}

#[test]
fn fc_unpublish_must_match_the_current_authorization_after_same_name_republish() {
    let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
    let header = test_media_header(0);
    engine
        .handle_c2s_command(
            RtmpC2SCommands::Connect(sample_connect_request(
                "live?token=connection",
                "rtmp://host/live",
            )),
            &header,
        )
        .unwrap();
    assert!(matches!(
        engine.events.pop_front(),
        Some(RtmpEngineEvent::Connected(..))
    ));
    for target in ["one?token=first", "one?token=second"] {
        let publish = RtmpC2SCommands::Publish(PublishCommand::new(target, "live"));
        engine.handle_c2s_command(publish, &header).unwrap();
        let Some(RtmpEngineEvent::PublishRequested { reply, .. }) = engine.events.pop_front()
        else {
            panic!("expected a new publication");
        };
        engine.accept_publish(Instant::now(), &reply).unwrap();
    }

    for stale in [
        Some("one?token=first"),
        Some("one?token=second&token=us"),
        Some("one"),
        None,
    ] {
        engine
            .handle_c2s_command(fc_unpublish(stale), &header)
            .unwrap();
        assert!(engine.is_publishing());
        assert!(engine.events.is_empty());
    }
    engine
        .handle_c2s_command(fc_unpublish(Some("one?token=second")), &header)
        .unwrap();
    assert!(matches!(
        engine.events.pop_front(),
        Some(RtmpEngineEvent::UnpublishRequested)
    ));
    assert!(!engine.is_publishing());
}

#[test]
fn repeated_publish_is_idempotent_only_for_the_active_target() {
    let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
    engine
        .handle_c2s_command(
            RtmpC2SCommands::Connect(sample_connect_request(
                "live?token=connection",
                "rtmp://host/live",
            )),
            &test_media_header(0),
        )
        .unwrap();
    assert!(matches!(
        engine.events.pop_front(),
        Some(RtmpEngineEvent::Connected(..))
    ));
    let publish = |name: &str| RtmpC2SCommands::Publish(PublishCommand::new(name, "live"));
    engine
        .handle_c2s_command(publish("one?token=first"), &test_media_header(0))
        .unwrap();
    let Some(RtmpEngineEvent::PublishRequested { reply, .. }) = engine.events.pop_front() else {
        panic!("expected first publish request");
    };
    engine.accept_publish(Instant::now(), &reply).unwrap();
    engine
        .handle_c2s_command(publish("one?token=first"), &test_media_header(0))
        .unwrap();
    let Some(RtmpEngineEvent::PublishRequested { reply, .. }) = engine.events.pop_front() else {
        panic!("repeats require authorization")
    };
    engine.confirm_publish(Instant::now(), &reply).unwrap();
    assert!(engine.is_publishing());

    // Confirmation is idempotent only within the same authorization scope.
    engine
        .handle_c2s_command(publish("one?token=second"), &test_media_header(0))
        .unwrap();
    let Some(RtmpEngineEvent::PublishRequested {
        credential, reply, ..
    }) = engine.events.pop_front()
    else {
        panic!("changed credentials must be authorized");
    };
    assert_eq!(credential, AuthCredential::QueryToken("second".into()));
    engine.accept_publish(Instant::now(), &reply).unwrap();

    engine
        .handle_c2s_command(publish("two"), &test_media_header(0))
        .unwrap();
    assert_eq!(engine.phase(), &RtmpEnginePhase::PendingPublish);
    let Some(RtmpEngineEvent::PublishRequested {
        intent, credential, ..
    }) = engine.events.pop_front()
    else {
        panic!("the host must authorize a different target");
    };
    assert_eq!(intent.stream.stream_name(), "two");
    assert_eq!(credential, AuthCredential::None);

    engine
        .accept_publish(
            Instant::now(),
            &RtmpPublishReply::Call {
                transaction_id: 5.0,
            },
        )
        .unwrap();
    engine
        .handle_c2s_command(fc_unpublish(Some("one")), &test_media_header(0))
        .unwrap();
    assert!(engine.is_publishing());
    assert!(engine.events.is_empty());
    engine
        .handle_c2s_command(fc_unpublish(Some("two")), &test_media_header(0))
        .unwrap();
    assert!(matches!(
        engine.events.pop_front(),
        Some(RtmpEngineEvent::UnpublishRequested)
    ));
}

#[test]
fn unconsumed_limit_and_consumed_amf_failure_keep_chunk_positions() {
    use yams_diagnostics::{DiagnosticReport, find_source};

    let now = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), now);
    drive_simple_handshake(&mut engine, now);
    for id in [3, 4, 5] {
        let mut fragment = [0; 140];
        fragment[..12].copy_from_slice(&[id, 0, 0, 0, 0xff, 0xff, 0xff, 9, 1, 0, 0, 0]);
        engine.feed_inbound(now, &fragment);
    }
    let error = engine.step(now, 0, &[0; 1528], &[0; 1528]).unwrap_err();
    assert!(matches!(error, RtmpServerError::ChunkMessage(_)));
    assert!(matches!(
        find_source::<ChunkMessageError>(&error),
        Some(ChunkMessageError::ReassemblyLimit { csid: 5, .. })
    ));
    assert_eq!(engine.in_buf.len(), 140);
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "rtmp.reassembly_limit");
    assert_eq!(Some(&error.reason()), report.reason());
    for fact in [
        "chunk_offset=280",
        "consumed_bytes=280",
        "reserved_bytes=33554430",
        "csid=5",
        "session_engine.rs",
    ] {
        assert!(report.to_string().contains(fact), "{report}");
    }

    let mut engine = RtmpSessionEngine::new(test_config(), now);
    drive_simple_handshake(&mut engine, now);
    // A complete RTMP command with a truncated AMF string.
    let mut message = vec![3, 0, 0, 0, 0, 0, 10, 20, 1, 0, 0, 0];
    message.extend_from_slice(b"\x02\x00\x20PRIVATE");
    engine.feed_inbound(now, &message);
    let error = engine.step(now, 0, &[0; 1528], &[0; 1528]).unwrap_err();
    assert!(matches!(
        find_source::<ChunkMessageError>(&error),
        Some(ChunkMessageError::Amf(_))
    ));
    assert!(matches!(
        find_source::<wire_codec::WireCodecError>(&error),
        Some(wire_codec::WireCodecError::UnexpectedEof {
            needed: 32,
            remaining: 7,
            ..
        })
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "wire.unexpected_eof");
    assert!(report.to_string().contains("consumed_bytes=22"));
    assert!(engine.in_buf.is_empty());
    for cause in yams_diagnostics::causes(&error) {
        assert!(!format!("{cause} {cause:?} {report}").contains("PRIVATE"));
    }
}

#[test]
fn sampled_unknown_and_premature_media_do_not_hide_the_next_valid_command() {
    let t0 = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), t0);
    drive_simple_handshake(&mut engine, t0);
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    for _ in 0..7 {
        for type_id in [255, 9] {
            let mut bytes = vec![3, 0, 0, 0, 0, 0, 7, type_id, 1, 0, 0, 0];
            bytes.extend_from_slice(b"PRIVATE");
            engine.feed_inbound(t0, &bytes);
        }
    }
    let mut c2s = Writer::new();
    c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
        .unwrap();
    engine.feed_inbound(t0, &c2s.take_bytes());
    let event = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
    assert!(matches!(event, Some(RtmpEngineEvent::Connected(..))));
    assert_eq!(engine.unknown_messages.total(), 7);
    assert_eq!(engine.premature_media.total(), 7);
    let output = logs.contents();
    assert_eq!(output.matches("rtmp.read_chunk").count(), 3, "{output}");
    assert_eq!(output.matches("rtmp.not_publishing").count(), 3, "{output}");
    assert!(!output.contains("PRIVATE"));
}

#[test]
fn pre_publish_media_and_seek_do_not_panic_and_timeouts_are_deterministic() {
    let t0 = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), t0);
    let _ = drive_simple_handshake(&mut engine, t0);

    let mut c2s = Writer::new();
    c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
        .unwrap();
    // Send unexpected Video before `publish` + `Seek` (previously `unreachable!()` and `todo!()`)!
    c2s.write_video(Bytes::from_static(&[0x17, 0x00, 0x00, 0x00, 0x00]), 0)
        .unwrap();
    c2s.write_seek_request(SeekCommand::new(1000)).unwrap();

    engine.feed_inbound(t0, &c2s.take_bytes());
    let _ = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
    assert!(
        engine
            .step(t0, 0, &[0; 1528], &[0; 1528])
            .unwrap()
            .is_none()
    );

    // `out_buf` is non-empty (Connect response + Seek error response), so write_timeout (5s)
    // fires before read_timeout (10s)!
    assert_eq!(engine.poll_timeout(), Some(t0 + Duration::from_secs(5)));
    assert_eq!(
        engine.handle_timeout(t0 + Duration::from_secs(5)),
        Some(RtmpTimeoutKind::WriteStall {
            pending_bytes: engine.pending_outbound_len(),
            timeout_ms: 5_000
        })
    );
    assert_eq!(engine.phase(), &RtmpEnginePhase::Closed);

    // Verify ReadIdle when `out_buf` is drained:
    let mut idle_engine = RtmpSessionEngine::new(test_config(), t0);
    assert_eq!(
        idle_engine.poll_timeout(),
        Some(t0 + Duration::from_secs(10))
    );
    assert_eq!(
        idle_engine.handle_timeout(t0 + Duration::from_secs(9)),
        None
    );
    assert_eq!(
        idle_engine.handle_timeout(t0 + Duration::from_secs(10)),
        Some(RtmpTimeoutKind::ReadIdle)
    );
}

#[test]
fn peer_bandwidth_acknowledges_only_changes_to_the_effective_window() {
    use rtmp_formats::protocol_control::SetPeerBandWidthLimitType::{Dynamic, Hard, Soft};

    let now = Instant::now();
    let mut engine = RtmpSessionEngine::new(test_config(), now);
    let mut reader = Reader::new();
    let _ = decode_all_s2c(&mut reader, drive_simple_handshake(&mut engine, now));
    let mut writer = Writer::new();
    for (size, kind, expected, reply) in [
        (500, Hard, 500, true),
        (600, Dynamic, 600, true),
        (700, Soft, 600, false),
        (800, Dynamic, 600, false),
        (400, Soft, 400, true),
    ] {
        writer.write_set_peer_bandwidth(size, kind).unwrap();
        engine.feed_inbound(now, &writer.take_bytes());
        assert!(
            engine
                .step(now, 0, &[0; 1528], &[0; 1528])
                .unwrap()
                .is_none()
        );
        assert_eq!(engine.stats().peer_bandwidth, Some(expected));
        let messages = decode_all_s2c(&mut reader, engine.take_outbound(now));
        assert_eq!(messages.len(), usize::from(reply));
        if reply {
            assert!(matches!(&messages[0].chunk_message_body,
                RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::WindowAckSize(ack)) if ack.size == expected));
        }
    }
}
