use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use flv_formats::tag::{FLVTag, flv_tag_header::FLVTagType};
use media_core::{MediaFrame, StreamMetadata};
use wire_codec::{WireDecode, WireEncode};
use yams_diagnostics::Diagnostic;

use super::*;
use errors::FlvAdapterError;

fn wire_round_trip(state: &mut FlvDemuxState, frame: &MediaFrame) -> MediaFrame {
    let mut frames = wire_frames(state, frame);
    assert_eq!(frames.len(), 1);
    frames.pop().unwrap()
}

fn wire_frames(
    state: &mut FlvDemuxState,
    frame: &MediaFrame,
) -> smallvec::SmallVec<[MediaFrame; 1]> {
    let tag = media_frame_to_flv_tag(frame, 4).unwrap();
    let wire = tag.encode_to_bytes().unwrap();
    assert_eq!(wire.len(), 11 + tag.tag_header.data_size as usize);
    let tag = FLVTag::decode_exact(wire).unwrap();
    flv_tag_to_media_frames(tag, state).unwrap()
}

#[test]
fn signed_flv_and_unsigned_rtmp_preserve_their_origins_and_offsets() {
    // Independent tag bytes. A 500 us enhancement belongs to the AAC sample only.
    let bytes =
        Bytes::from_static(b"\x08\0\0\x0b\xff\xff\xfe\xff\0\0\0\x97\x02\x07\xa1\x20\x01mp4a\x01");
    let tag = FLVTag::decode_exact(bytes.clone()).unwrap();
    assert_eq!(tag.tag_header.timestamp, 0xffff_fffe);
    assert_eq!(tag.tag_header.signed_timestamp_ms(), -2);
    let video = Bytes::from_static(b"\x27\x01\xff\xff\xfe\0\0\0\x02\x41\x80");
    let mut flv = FlvDemuxState::default();
    let mut rtmp = FlvDemuxState::default();
    let file_audio = flv_tag_to_media_frames(tag, &mut flv).unwrap();
    let message_audio = rtmp
        .demux_body(FLVTagType::Audio, 0xffff_fffe, bytes.slice(11..))
        .unwrap();
    let base_ns = u64::from(0xffff_fffeu32) * 1_000_000;
    assert_eq!(file_audio[0].get_decode_timestamp_ns(), 500_000);
    assert_eq!(
        message_audio[0].get_decode_timestamp_ns(),
        base_ns + 500_000
    );
    let remuxed = media_frame_to_flv_tag(&file_audio[0], 4).unwrap();
    assert_eq!(remuxed.tag_header.timestamp, 0);
    assert_eq!(
        remuxed.body_with_filter.encode_to_bytes().unwrap(),
        bytes.slice(11..)
    );

    // A +3 ms DTS step from -2 to +1 with a signed -2 ms CTS.
    let tag = FLVTag::decode_exact(Bytes::from_static(
        b"\x09\0\0\x0b\0\0\x01\0\0\0\0\x27\x01\xff\xff\xfe\0\0\0\x02\x41\x80",
    ))
    .unwrap();
    let file_video = flv_tag_to_media_frames(tag, &mut flv).unwrap();
    let message_video = rtmp.demux_body(FLVTagType::Video, 1, video).unwrap();
    for (frame, base) in [(&file_video[0], 0), (&message_video[0], base_ns)] {
        assert_eq!(frame.get_decode_timestamp_ns(), base + 3_000_000);
        assert_eq!(frame.get_presentation_timestamp_ns(), base + 1_000_000);
    }
    let remuxed =
        media_frame_to_flv_tag_with_options(&file_video[0], 4, FlvMuxOptions::STANDARD).unwrap();
    assert_eq!(remuxed.tag_header.timestamp, 3);
    assert_eq!(
        &remuxed.body_with_filter.encode_to_bytes().unwrap()[2..5],
        &[0xff, 0xff, 0xfe]
    );
    let mut enhanced = file_video[0].clone();
    enhanced.set_decode_timestamp_ns(3_500_000);
    enhanced.set_presentation_timestamp_ns(1_500_000);
    let replay = wire_round_trip(&mut FlvDemuxState::default(), &enhanced);
    assert_eq!(replay.get_decode_timestamp_ns(), 3_500_000);
    assert_eq!(replay.get_presentation_timestamp_ns(), 1_500_000);
}

fn output_ms(state: &mut FlvMuxState, frame: &MediaFrame, options: FlvMuxOptions) -> u32 {
    state
        .mux(frame, options)
        .unwrap()
        .unwrap()
        .tag_header
        .timestamp
}

#[test]
fn flv_delivery_rebases_one_shared_epoch_across_wrap_and_late_tracks() {
    let options = FlvMuxOptions::enhanced(true);
    let mut input = FlvDemuxState::default();
    let mut output = FlvMuxState::default();
    let mut replay = FlvDemuxState::default();
    let mut decode = |kind, ms, bytes: &'static [u8]| {
        input
            .demux_body(kind, ms, Bytes::from_static(bytes))
            .unwrap()
            .pop()
            .unwrap()
    };
    let metadata = MediaFrame::Metadata {
        timestamp_nano: 0,
        metadata: Box::default(),
    };
    let video_config = decode(
        FLVTagType::Video,
        0,
        b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0",
    );
    let audio_config = decode(FLVTagType::Audio, 0, b"\xaf\0\x11\x90");
    let audio = decode(
        FLVTagType::Audio,
        0xffff_fffe,
        b"\x97\x02\x07\xa1\x20\x01mp4a\x01",
    );
    let next = decode(FLVTagType::Audio, 5, b"\xaf\x01\x02");
    let video = decode(
        FLVTagType::Video,
        1,
        b"\x27\x01\xff\xff\xfe\0\0\0\x02\x41\x80",
    );
    for (frame, dts, pts) in [
        (&metadata, 0, 0),
        (&video_config, 0, 0),
        (&audio_config, 0, 0),
        (&audio, 500_000, 500_000),
        (&next, 7_000_000, 7_000_000),
        (&video, 3_000_000, 1_000_000),
    ] {
        let tag = output.mux(frame, options).unwrap().unwrap();
        assert_eq!(tag.tag_header.timestamp, (dts / 1_000_000) as u32);
        let wire = tag.encode_to_bytes().unwrap();
        let frames =
            flv_tag_to_media_frames(FLVTag::decode_exact(wire).unwrap(), &mut replay).unwrap();
        assert_eq!(frames[0].get_decode_timestamp_ns(), dts);
        assert_eq!(frames[0].get_presentation_timestamp_ns(), pts);
    }
    let mut early = audio.clone();
    early.set_decode_timestamp_ns(audio.get_decode_timestamp_ns() - 1_000_000);
    assert!(matches!(
        output.mux(&early, options),
        Err(FlvAdapterError::BeforeFlvOrigin { .. })
    ));
    assert_eq!(output_ms(&mut output, &next, options), 7);
    assert_eq!(output_ms(&mut FlvMuxState::default(), &next, options), 0);
    let rtmp = output.mux_rtmp(&next, options).unwrap().unwrap();
    assert_eq!(rtmp.tag_header.timestamp, 5);
}

#[test]
fn first_committed_tag_establishes_the_file_epoch_and_zero_samples_count() {
    let options = FlvMuxOptions::STANDARD;
    let mut input = FlvDemuxState::default();
    let mut output = FlvMuxState::default();
    let frame = input
        .demux_body(
            FLVTagType::Video,
            10,
            Bytes::from_static(b"\x27\x01\0\0\0\0\0\0\x02\x41\x80"),
        )
        .unwrap()
        .pop()
        .unwrap();
    assert!(matches!(
        output.mux(&frame, options),
        Err(FlvAdapterError::MissingNaluLength(_))
    ));
    let mut config = input
        .demux_body(FLVTagType::Audio, 90, Bytes::from_static(b"\xaf\0\x11\x90"))
        .unwrap()
        .pop()
        .unwrap();
    let mut sample = input
        .demux_body(FLVTagType::Audio, 100, Bytes::from_static(b"\xaf\x01\x01"))
        .unwrap()
        .pop()
        .unwrap();
    // The failed 10 ms sample cannot anchor the following high-epoch
    // configuration, and a later untimed header cannot reset it.
    let epoch = u64::from(u32::MAX) - 1;
    config.set_decode_timestamp_ms(epoch);
    sample.set_decode_timestamp_ms(epoch + 10);
    assert_eq!(output_ms(&mut output, &config, options), 0);
    assert_eq!(output_ms(&mut output, &sample, options), 10);
    config.set_decode_timestamp_ns(0);
    assert_eq!(output_ms(&mut output, &config, options), 0);
    assert_eq!(output_ms(&mut output, &sample, options), 10);
    let mut zero = FlvMuxState::default();
    sample.set_decode_timestamp_ns(0);
    assert_eq!(output_ms(&mut zero, &sample, options), 0);
    sample.set_decode_timestamp_ns(5_000_000);
    assert_eq!(output_ms(&mut zero, &sample, options), 5);
    sample.set_decode_timestamp_ns((i32::MAX as u64 + 1) * 1_000_000);
    assert!(matches!(
        zero.mux(&sample, options),
        Err(FlvAdapterError::TimestampOutOfRange { .. })
    ));
}

#[test]
fn initial_negative_cts_keeps_room_for_presentation_and_later_underflow_is_rejected() {
    let options = FlvMuxOptions::STANDARD;
    let mut input = FlvDemuxState::default();
    let mut first_video = FlvMuxState::default();
    let sequence = input
        .demux_body(
            FLVTagType::Video,
            0,
            Bytes::from_static(b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0"),
        )
        .unwrap()
        .pop()
        .unwrap();
    let mut frame = input
        .demux_body(
            FLVTagType::Video,
            100,
            Bytes::from_static(b"\x27\x01\xff\xff\xec\0\0\0\x02\x41\x80"),
        )
        .unwrap()
        .pop()
        .unwrap();
    let mut nonzero_header = sequence.clone();
    nonzero_header.set_decode_timestamp_ms(100);
    let mut timed = FlvMuxState::default();
    assert_eq!(output_ms(&mut timed, &nonzero_header, options), 0);
    assert_eq!(output_ms(&mut timed, &frame, options), 20);
    let metadata = MediaFrame::Metadata {
        timestamp_nano: 105_000_000,
        metadata: Box::default(),
    };
    assert_eq!(output_ms(&mut timed, &metadata, options), 25);
    let mut scripted = FlvMuxState::default();
    assert_eq!(output_ms(&mut scripted, &metadata, options), 0);
    assert_eq!(output_ms(&mut scripted, &sequence, options), 0);
    assert!(matches!(
        scripted.mux(&frame, options),
        Err(FlvAdapterError::BeforeFlvOrigin { .. })
    ));
    first_video.mux(&sequence, options).unwrap();
    let tag = first_video.mux(&frame, options).unwrap().unwrap();
    let decoded = flv_tag_to_media_frames(tag, &mut FlvDemuxState::default()).unwrap();
    assert_eq!(decoded[0].get_decode_timestamp_ms(), 20);
    assert_eq!(decoded[0].get_presentation_timestamp_ms(), 0);
    frame.set_presentation_timestamp_ms(79);
    assert!(matches!(
        first_video.mux(&frame, options),
        Err(FlvAdapterError::PresentationTimeOutOfRange {
            track_id: 0,
            dts_ns: 20_000_000,
            offset_ns: -21_000_000,
        })
    ));
    frame.set_presentation_timestamp_ms(81);
    assert_eq!(output_ms(&mut first_video, &frame, options), 20);
}

fn flv_startup_pair() -> [MediaFrame; 4] {
    let mut input = FlvDemuxState::default();
    let mut decode = |kind, ms, bytes: &'static [u8]| {
        input
            .demux_body(kind, ms, Bytes::from_static(bytes))
            .unwrap()
            .pop()
            .unwrap()
    };
    let avc = decode(
        FLVTagType::Video,
        0,
        b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0",
    );
    let aac = decode(FLVTagType::Audio, 0, b"\xaf\0\x11\x90");
    let video = decode(FLVTagType::Video, 9233, b"\x17\x01\0\0\0\0\0\0\x02\x65\x80");
    let mut audio = decode(FLVTagType::Audio, 9194, b"\xaf\x01\x01");
    audio.set_decode_timestamp_ns(9_194_666_666);
    [avc, aac, video, audio]
}

#[test]
fn flv_dual_track_start_preserves_an_earlier_companion_and_signed_cts() {
    for (options, remainder) in [
        (FlvMuxOptions::STANDARD, 0),
        (FlvMuxOptions::enhanced(false), 0),
        (FlvMuxOptions::enhanced(true), 666_666),
    ] {
        for audio_first in [false, true] {
            let [avc, aac, mut video, audio] = flv_startup_pair();
            let (first, second, video_dts, video_pts, audio_dts) = if audio_first {
                // A negative CTS places the video presentation before both DTS values.
                video.set_presentation_timestamp_ms(9173);
                (audio, video, 60_000_000, 0, 21_000_000)
            } else {
                (video, audio, 39_000_000, 39_000_000, 0)
            };
            let mut output = FlvOutput::default();
            let mut replay = FlvDemuxState::default();
            let mut times = Vec::new();
            for frame in [avc, aac, first, second] {
                for (_, tag) in output.push(frame, options).unwrap() {
                    let wire = tag.encode_to_bytes().unwrap();
                    let tag = FLVTag::decode_exact(wire).unwrap();
                    for sample in flv_tag_to_media_frames(tag, &mut replay).unwrap() {
                        if !sample.is_sequence_header() {
                            times.push((
                                sample.is_video(),
                                sample.get_decode_timestamp_ns(),
                                sample.get_presentation_timestamp_ns(),
                            ));
                        }
                    }
                }
            }
            assert!(output.finish().unwrap().is_empty());
            let at = audio_dts + remainder;
            let mut expected = vec![(true, video_dts, video_pts), (false, at, at)];
            if audio_first {
                expected.reverse();
            }
            assert_eq!(times, expected);
        }
    }
}

#[test]
fn flv_start_keeps_timed_scripts_between_the_correct_samples() {
    let options = FlvMuxOptions::STANDARD;
    for future in [true, false] {
        let [avc, aac, mut first, mut audio] = flv_startup_pair();
        let mut output = FlvOutput::default();
        for config in [avc, aac] {
            output.push(config, options).unwrap();
        }
        first.set_decode_timestamp_ms(100);
        first.set_presentation_timestamp_ms(100);
        let mut second = first.clone();
        second.set_decode_timestamp_ms(133);
        second.set_presentation_timestamp_ms(133);
        audio.set_decode_timestamp_ms(150);
        let update = MediaFrame::Metadata {
            timestamp_nano: 120_000_000,
            metadata: Box::default(),
        };
        let mut batch = [first, update, second, audio];
        if future {
            batch.swap(0, 1);
        }
        let tags = batch
            .into_iter()
            .flat_map(|frame| output.push(frame, options).unwrap())
            .map(|(frame, tag)| (frame.is_metadata(), tag.tag_header.timestamp))
            .collect::<Vec<_>>();
        assert_eq!(tags, [(false, 0), (true, 20), (false, 33), (false, 50)]);
    }
}

#[test]
fn flv_confirmed_pair_waits_for_the_other_tracks_configuration_and_media() {
    let options = FlvMuxOptions::STANDARD;
    for audio_first in [true, false] {
        let [avc, aac, mut video, mut audio] = flv_startup_pair();
        let mut output = FlvOutput::for_audio_video();
        let frames = if audio_first {
            audio.set_decode_timestamp_ms(9233);
            video.set_decode_timestamp_ms(9194);
            video.set_presentation_timestamp_ms(9194);
            [aac, audio, avc, video]
        } else {
            [avc, video, aac, audio]
        };
        let mut times = vec![];
        for frame in frames {
            let tags = output.push(frame, options).unwrap();
            for (frame, tag) in tags {
                times.push((frame.is_sequence_header(), tag.tag_header.timestamp));
            }
        }
        assert_eq!(times, [(true, 0), (false, 39), (true, 0), (false, 0)]);
        assert!(!output.has_pending_media());
    }
}

#[test]
fn flv_companion_timeout_or_eof_only_commits_media_once() {
    let options = FlvMuxOptions::STANDARD;
    for eof in [true, false] {
        let [avc, aac, video, audio] = flv_startup_pair();
        let mut output = FlvOutput::default();
        for config in [aac, avc] {
            assert_eq!(output.push(config, options).unwrap().len(), 1);
        }
        assert!(!output.has_pending_media());
        assert!(output.push(video.clone(), options).unwrap().is_empty());
        assert!(output.has_pending_media());
        let mut second = video;
        second.set_decode_timestamp_ms(9266);
        second.set_presentation_timestamp_ms(9266);
        assert!(output.push(second, options).unwrap().is_empty());
        let mut invalid = audio.clone();
        if let MediaFrame::Audio { frame_info, .. } = &mut invalid {
            frame_info.codec_id = AudioCodecCommon::OPUS;
        }
        assert!(matches!(
            output.push(invalid, options),
            Err(FlvAdapterError::UnsupportedAudioCodec(
                AudioCodecCommon::OPUS
            ))
        ));
        assert!(output.has_pending_media());
        let tags = if eof {
            output.finish()
        } else {
            output.flush_media()
        }
        .unwrap();
        assert_eq!(
            tags.iter()
                .map(|(_, tag)| tag.tag_header.timestamp)
                .collect::<Vec<_>>(),
            [0, 33]
        );
        assert!(!output.has_pending_media());
        assert!(output.flush_media().unwrap().is_empty());
        assert!(output.finish().unwrap().is_empty());
        assert!(matches!(
            output.push(audio, options),
            Err(FlvAdapterError::BeforeFlvOrigin {
                timestamp_ms: 9194,
                origin_ms: 9233
            })
        ));
    }
}

#[test]
fn flv_start_commits_immediately_for_one_track_zero_or_a_full_queue() {
    let options = FlvMuxOptions::STANDARD;
    let [avc, aac, video, mut audio] = flv_startup_pair();
    let mut single = FlvOutput::default();
    single.push(avc.clone(), options).unwrap();
    assert_eq!(single.push(video.clone(), options).unwrap().len(), 1);
    let mut zero = FlvOutput::default();
    zero.push(avc.clone(), options).unwrap();
    zero.push(aac.clone(), options).unwrap();
    audio.set_decode_timestamp_ms(0);
    assert_eq!(zero.push(audio.clone(), options).unwrap().len(), 1);
    assert!(!zero.has_pending_media());
    let mut late_zero = FlvOutput::default();
    late_zero.push(avc.clone(), options).unwrap();
    late_zero.push(aac.clone(), options).unwrap();
    assert!(late_zero.push(video.clone(), options).unwrap().is_empty());
    let tags = late_zero.push(audio, options).unwrap();
    assert_eq!(tags[0].1.tag_header.timestamp, 9233);
    assert_eq!(tags[1].1.tag_header.timestamp, 0);

    let mut limited = FlvOutput::default();
    limited.push(avc, options).unwrap();
    limited.push(aac, options).unwrap();
    for _ in 0..255 {
        assert!(limited.push(video.clone(), options).unwrap().is_empty());
    }
    assert_eq!(limited.push(video, options).unwrap().len(), 256);
    assert!(!limited.has_pending_media());
    assert!(limited.finish().unwrap().is_empty());
}

#[test]
fn startup_header_budget_does_not_discard_the_accepted_prefix() {
    let options = FlvMuxOptions::STANDARD;
    let mut output = FlvOutput::default();
    let unsupported = MediaFrame::Metadata {
        timestamp_nano: 1_000_000,
        metadata: Box::new(StreamMetadata {
            audio_codec: Some(AudioCodecCommon::OPUS),
            ..Default::default()
        }),
    };
    assert!(matches!(
        output.push(unsupported, options),
        Err(FlvAdapterError::UnsupportedAudioCodec(
            AudioCodecCommon::OPUS
        ))
    ));
    let script = |ms: u64| MediaFrame::Metadata {
        timestamp_nano: ms * 1_000_000,
        metadata: Box::default(),
    };
    assert!(output.push(script(1), options).unwrap().is_empty());
    let oversized = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
        layer_id: Some("x".repeat(1024 * 1024)),
    };
    assert!(matches!(
        output.push(oversized, FlvMuxOptions::enhanced(false)),
        Err(FlvAdapterError::StartupLimit { frames: 2, bytes }) if bytes > 1024 * 1024
    ));
    for i in 2..=256 {
        assert!(output.push(script(i), options).unwrap().is_empty());
    }
    let error = output.push(script(257), options).unwrap_err();
    assert!(matches!(
        error,
        FlvAdapterError::StartupLimit { frames: 257, .. }
    ));
    assert_eq!(error.diagnostic().unwrap().code(), "flv.startup_limit");
    let tags = output.finish().unwrap();
    assert_eq!(tags.len(), 256);
    assert_eq!(tags[255].1.tag_header.timestamp, 255);
}

#[test]
fn zero_rtmp_headers_stay_untimed_across_the_sign_boundary_and_rollover() {
    use FLVTagType::{Audio, Script, Video};
    let mut state = FlvDemuxState::default();
    let sample = Bytes::from_static(b"\xaf\x01\x01");
    let mut output = FlvMuxState::default();
    let options = FlvMuxOptions::STANDARD;
    for time in [0x7fff_fff0, 0x8000_0000, 0x8000_0010, 0xffff_fffe] {
        let first = state.demux_body(Audio, time, sample.clone()).unwrap();
        assert_eq!(first[0].get_decode_timestamp_ms(), u64::from(time));
        if time != 0xffff_fffe {
            assert_eq!(
                output_ms(&mut output, &first[0], options),
                time - 0x7fff_fff0
            );
        }
        for (kind, bytes) in [
            (Audio, b"\xaf\0\x11\x90".as_slice()),
            (Audio, b"\x90mp4a\x11\x90"),
            (Video, b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe0\0"),
            (Video, b"\x90avc1\x01\x42\0\x1e\xff\xe0\0"),
            (Script, b"\x02\0\x0aonMetaData\x08\0\0\0\0\0\0\x09"),
        ] {
            let config = state
                .demux_body(kind, 0, Bytes::from_static(bytes))
                .unwrap();
            assert_eq!(config[0].get_decode_timestamp_ns(), 0);
            assert_eq!(output_ms(&mut output, &config[0], options), 0);
        }
    }
    let sample = state.demux_body(Audio, 0, sample).unwrap();
    assert_eq!(sample[0].get_decode_timestamp_ms(), 1u64 << 32);
    let fractional = state
        .demux_body(
            Audio,
            0,
            Bytes::from_static(b"\x97\x02\x07\xa1\x20\x01mp4a\x01"),
        )
        .unwrap();
    assert_eq!(
        fractional[0].get_decode_timestamp_ns(),
        (1u64 << 32) * 1_000_000 + 500_000
    );
}

#[test]
fn invalid_clock_steps_leave_the_last_valid_reference_intact() {
    let mut file = FlvDemuxState::default();
    let mut live = FlvDemuxState::default();
    let audio = Bytes::from_static(b"\xaf\x01\x01");
    let tag = |ms| {
        let mut tag = FLVTag::decode_exact(Bytes::from_static(
            b"\x08\0\0\x03\0\0\0\0\0\0\0\xaf\x01\x01",
        ))
        .unwrap();
        tag.tag_header.timestamp = ms;
        tag
    };
    let max = i32::MAX as u32;
    let first = flv_tag_to_media_frames(tag(max), &mut file).unwrap();
    assert_eq!(first[0].get_decode_timestamp_ms(), u64::from(max));
    assert_eq!(
        media_frame_to_flv_tag(&first[0], 4)
            .unwrap()
            .tag_header
            .timestamp,
        max
    );
    assert!(matches!(
        flv_tag_to_media_frames(tag(max + 1), &mut file),
        Err(FlvAdapterError::BeforeFlvOrigin {
            timestamp_ms,
            origin_ms: 0
        }) if timestamp_ms == i64::from(i32::MIN)
    ));
    assert_eq!(
        flv_tag_to_media_frames(tag(8), &mut file).unwrap()[0].get_decode_timestamp_ms(),
        8
    );

    live.demux_body(FLVTagType::Audio, 1, audio.clone())
        .unwrap();
    for raw in [0x8000_0001, 0xffff_ffff] {
        assert!(
            matches!(live.demux_body(FLVTagType::Audio, raw, audio.clone()),
            Err(FlvAdapterError::InvalidRtmpTimestamp { previous_ms: 1, timestamp_ms }) if timestamp_ms == raw)
        );
    }
    assert_eq!(
        live.demux_body(FLVTagType::Audio, 2, audio).unwrap()[0].get_decode_timestamp_ms(),
        2
    );
}

#[test]
fn an_inband_audio_batch_can_cross_wrap_without_advancing_the_tag_clock_twice() {
    let frame = mp3_frame([0xff, 0xfb, 0xa4, 0x44], 480);
    let data = Bytes::from([b"\x2f".as_slice(), &frame, &frame].concat());
    let mut state = FlvDemuxState::default();
    let mut wire = b"\x08\0\x03\xc1\xff\xff\xfe\xff\0\0\0".to_vec();
    wire.extend_from_slice(&data);
    let tag = FLVTag::decode_exact(Bytes::from(wire)).unwrap();
    let error = state
        .decode_at(tag.body_with_filter.body, u64::MAX / 1_000_000)
        .unwrap_err();
    assert!(matches!(
        error,
        FlvAdapterError::MediaTimeOverflow {
            offset_ns: 24_000_000,
            ..
        }
    ));
    let batch = state
        .demux_body(FLVTagType::Audio, 0xffff_fffe, data)
        .unwrap();
    let [MediaFrame::AudioConfig { .. }, a, b] = batch.as_slice() else {
        panic!("failed batch must not commit the in-band configuration");
    };
    let next = state
        .demux_body(
            FLVTagType::Audio,
            46,
            [b"\x2f".as_slice(), &frame].concat().into(),
        )
        .unwrap();
    assert_eq!(next.len(), 1);
    let mut mux = FlvMuxState::default();
    assert!(
        mux.mux_rtmp(&batch[0], FlvMuxOptions::STANDARD)
            .unwrap()
            .is_none()
    );
    for (sample, ms) in [
        (a, 0xffff_fffe),
        (b, 0x1_0000_0016),
        (&next[0], 0x1_0000_002e),
    ] {
        assert_eq!(sample.get_decode_timestamp_ms(), ms);
        let tag = mux
            .mux_rtmp(sample, FlvMuxOptions::STANDARD)
            .unwrap()
            .unwrap();
        assert_eq!(tag.tag_header.timestamp, ms as u32);
    }
}

#[test]
fn a_timed_sequence_end_can_anchor_the_next_rtmp_sample() {
    let mut live = FlvDemuxState::default();
    assert!(
        live.demux_body(
            FLVTagType::Audio,
            0xffff_fffe,
            Bytes::from_static(b"\x92mp4a")
        )
        .unwrap()
        .is_empty()
    );
    let next = live
        .demux_body(FLVTagType::Audio, 1, Bytes::from_static(b"\xaf\x01\x01"))
        .unwrap();
    assert_eq!(next[0].get_decode_timestamp_ms(), 0x1_0000_0001);
}

#[test]
fn rtmp_signed_boundary_wrap_and_reordering_share_one_clock() {
    let mut state = FlvDemuxState::default();
    let body = Bytes::from_static(b"\xaf\x01\x01");
    let wrap = u64::from(u32::MAX) + 1;
    for expected in [
        0x7fff_ffff,
        0x8000_0000,
        wrap - 2,
        wrap + 1,
        wrap - 1, // A late packet on the other side of the wrap.
        wrap + 2,
        wrap + 0x7fff_ffff,
        wrap + 0x8000_0000,
        2 * wrap - 2,
        2 * wrap + 1,
    ] {
        let frames = state
            .demux_body(FLVTagType::Audio, expected as u32, body.clone())
            .unwrap();
        assert_eq!(frames[0].get_decode_timestamp_ns(), expected * 1_000_000);
    }
}

#[test]
fn failed_tag_cannot_set_the_flv_or_rtmp_clock() {
    let mut rtmp = FlvDemuxState::default();
    let mut flv = FlvDemuxState::default();
    let bad = Bytes::from_static(b"\x17\0\0\0\0\xff");
    assert!(
        rtmp.demux_body(FLVTagType::Video, 0xffff_fffe, bad)
            .is_err()
    );
    let tag = FLVTag::decode_exact(Bytes::from_static(
        b"\x09\0\0\x06\xff\xff\xfe\xff\0\0\0\x17\0\0\0\0\xff",
    ))
    .unwrap();
    assert!(flv_tag_to_media_frames(tag, &mut flv).is_err());
    let bytes = Bytes::from_static(b"\x08\0\0\x03\0\0\x05\0\0\0\0\xaf\x01\x01");
    let tag = FLVTag::decode_exact(bytes.clone()).unwrap();
    let file = flv_tag_to_media_frames(tag, &mut flv).unwrap();
    let message = rtmp
        .demux_body(FLVTagType::Audio, 5, bytes.slice(11..))
        .unwrap();
    assert_eq!(file[0].get_decode_timestamp_ns(), 5_000_000);
    assert_eq!(message[0].get_decode_timestamp_ns(), 5_000_000);
}

#[test]
fn negative_composition_time_survives_avc_and_hevc_remux() {
    // Both wire headers carry 0xfffff4, an SI24 offset of -12 ms.
    for body in [
        b"\x27\x01\xff\xff\xf4\0\0\0\x02\x41\x80".as_slice(),
        b"\xa1hvc1\xff\xff\xf4\0\0\0\x03\x02\x01\x80",
    ] {
        let mut state = FlvDemuxState::default();
        let body = Bytes::from_static(body);
        let err = state
            .demux_body(FLVTagType::Video, 5, body.clone())
            .unwrap_err();
        assert!(matches!(
            err,
            FlvAdapterError::PresentationTimeOutOfRange {
                track_id: 0,
                dts_ns: 5_000_000,
                offset_ns: -12_000_000,
            }
        ));
        assert_eq!(err.diagnostic().unwrap().code(), "flv.presentation_time");
        let frames = state.demux_body(FLVTagType::Video, 33, body).unwrap();
        let [frame @ MediaFrame::Video { frame_info, .. }] = frames.as_slice() else {
            panic!("expected one video frame");
        };
        assert_eq!(frame_info.timestamp.dts_ms(), 33);
        assert_eq!(frame_info.timestamp.pts_ms(), 21);
        let remuxed = wire_round_trip(&mut state, frame);
        assert_eq!(
            remuxed.get_decode_timestamp_ns(),
            frame.get_decode_timestamp_ns()
        );
        assert_eq!(
            remuxed.get_presentation_timestamp_ns(),
            frame.get_presentation_timestamp_ns()
        );
    }
}

#[test]
fn aac_unusable_layout_keeps_the_previous_configuration_and_typed_failure() {
    use codec_common::errors::CodecCommonError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let mut state = FlvDemuxState::default();
    let mono = Bytes::from_static(b"\xaf\x00\x11\x80\x04\xc4\0\0\0\0");
    let frames = state.demux_body(FLVTagType::Audio, 0, mono).unwrap();
    let [MediaFrame::AudioConfig { audio_format, .. }] = frames.as_slice() else {
        panic!("expected mono config");
    };
    assert_eq!(audio_format.channels, ChannelLayout::Mono);
    // A syntactically valid ASC can describe TwinVQ instead of AAC.
    let twin_vq = Bytes::from_static(b"\xaf\x00\x39\x90");
    let error = state
        .demux_body(FLVTagType::Audio, 22, twin_vq)
        .unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<FlvAdapterError>(&error).any(|cause| matches!(
            cause,
            FlvAdapterError::UnsupportedAudioConfig(AudioCodecCommon::AAC)
        ))
    );
    let no_elements = Bytes::from_static(b"\xaf\x00\x11\x80\x04\xc0\0\0\0\0");
    let error = state
        .demux_body(FLVTagType::Audio, 23, no_elements)
        .unwrap_err();
    assert!(matches!(
        find_source::<CodecCommonError>(&error),
        Some(CodecCommonError::UnknownAacChannels { configuration: 0 })
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "aac.channel_configuration");
    assert!(report.to_string().contains("flv.decode_audio_config"));
    assert!(report.to_string().contains("dts_ms=23"));
    let empty = Bytes::from_static(b"\xaf\x00");
    assert!(
        state
            .demux_body(FLVTagType::Audio, 24, empty)
            .unwrap()
            .is_empty()
    );
    let raw = Bytes::from_static(b"\xaf\x01\x42");
    let frames = state.demux_body(FLVTagType::Audio, 46, raw).unwrap();
    let [MediaFrame::Audio { frame_info, .. }] = frames.as_slice() else {
        panic!("expected coded frame");
    };
    assert_eq!(frame_info.format.channels, ChannelLayout::Mono);
}

#[test]
fn nonzero_avc_tracks_keep_independent_nalu_lengths() {
    let mut state = FlvDemuxState::default();
    // OneTrack sequence headers declare 1- and 2-byte NAL lengths respectively.
    for (id, body) in [
        (
            "7",
            b"\x96\x00avc1\x07\x01\x42\x00\x1e\xfc\xe0\x00".as_slice(),
        ),
        ("9", b"\x96\x00avc1\x09\x01\x42\x00\x1e\xfd\xe0\x00"),
        ("7", b"\x96\x03avc1\x07\x04\x65\x01\x02\x03"),
        ("9", b"\x96\x03avc1\x09\x00\x04\x65\x01\x02\x03"),
    ] {
        let frames = state
            .demux_body(FLVTagType::Video, 0, Bytes::from_static(body))
            .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].video_layer(), Some(id));
    }
    assert_eq!(state.video_nalu_length_for(7), 1);
    assert_eq!(state.video_nalu_length_for(9), 2);
}

#[test]
fn test_enhanced_flv_opus_sequence_header_and_coded_frame_wire_roundtrip() {
    let mut state = FlvDemuxState::default();
    let opus_cfg = OpusConfig {
        sample_rate: SampleRate::Hz48000,
        channels: ChannelLayout::Channels(6),
        pre_skip: 312,
        output_gain: codec_opus::head::Q7_8Db::from_raw(-128),
        channel_mapping: None,
        inband_fec: true,
        dtx: false,
    };
    let cfg_frame = MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Channels(6),
        },
        config: Box::new(AudioConfig::Opus(opus_cfg)),
    };

    let MediaFrame::AudioConfig {
        audio_format,
        config,
        ..
    } = wire_round_trip(&mut state, &cfg_frame)
    else {
        panic!("expected AudioConfig");
    };
    assert_eq!(audio_format.sample_rate, SampleRate::Hz48000);
    assert_eq!(audio_format.channels, ChannelLayout::Channels(6));
    match *config {
        AudioConfig::Opus(ref c) => {
            assert_eq!(c.pre_skip, 312);
            assert_eq!(c.output_gain, codec_opus::head::Q7_8Db::from_raw(-128));
            assert_eq!(c.channels, ChannelLayout::Channels(6));
            assert!(c.channel_mapping.is_some());
        }
        _ => panic!("expected Opus config"),
    }

    // Coded Opus frame with sub-millisecond timestamp (`22_500_000` ns = 22ms + 500_000ns ModEx)
    let audio_frame = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            22_500_000,
        ),
        payload: Bytes::from_static(&[0xFC, 0x11, 0x22, 0x33]),
    };
    let MediaFrame::Audio {
        frame_info,
        payload,
    } = wire_round_trip(&mut state, &audio_frame)
    else {
        panic!("expected Audio frame");
    };
    assert_eq!(frame_info.codec_id, AudioCodecCommon::OPUS);
    assert_eq!(frame_info.format.sample_rate, SampleRate::Hz48000);
    assert_eq!(frame_info.format.channels, ChannelLayout::Stereo);
    assert_eq!(frame_info.timestamp_nano, 22_500_000);
    assert_eq!(&payload[..], &[0xFC, 0x11, 0x22, 0x33]);
}

#[test]
fn test_enhanced_flv_vp8_sequence_header_and_coded_frame_wire_roundtrip() {
    let mut state = FlvDemuxState::default();
    let mut vpcc = VpCodecConfigurationRecord::vp8_default();
    vpcc.video_full_range_flag = true;
    vpcc.level = codec_vp8::vpcc::VpLevel::Undefined;
    let cfg_frame = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc))),
        layer_id: None,
    };
    assert!(wire_frames(&mut state, &cfg_frame).is_empty());

    // Keyframe 640x360 VP8 bitstream: tag (frame_type=0, ver=0, show=1, part0=2 -> 0x000050 LE = [0x50, 0x00, 0x00])
    // + sync [0x9D, 0x01, 0x2A] + 640 LE [0x80, 0x02] + 360 LE [0x68, 0x01] + 2B part0
    let raw_vp8_kf = Bytes::from_static(&[
        0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x11, 0x22,
    ]);
    let video_frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(33_250_000),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp8 {
            frame: raw_vp8_kf.clone(),
        },
    };
    let mut frames = wire_frames(&mut state, &video_frame);
    assert_eq!(frames.len(), 2);
    let MediaFrame::VideoConfig {
        config,
        timestamp_nano,
        ..
    } = &frames[0]
    else {
        panic!("expected VideoConfig before VP8 keyframe");
    };
    assert_eq!(*timestamp_nano, 33_250_000);
    assert_eq!(config.dimensions(), Some((640, 360)));
    assert!(matches!(config.as_ref(), VideoConfig::Vp8(c) if c.vpcc == vpcc));
    let MediaFrame::Video {
        frame_info,
        payload,
    } = frames.pop().unwrap()
    else {
        panic!("expected Video frame");
    };
    assert_eq!(frame_info.codec_id, VideoCodecCommon::VP8);
    assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
    assert_eq!(frame_info.timestamp.pts(), 33_250_000);
    assert!(matches!(
        payload,
        codec_common::video::VideoFrameUnit::Vp8 { ref frame } if frame == &raw_vp8_kf
    ));
    assert!(wire_round_trip(&mut state, &video_frame).is_video_key_frame());
}

#[test]
fn vp8_waits_for_a_verified_picture_and_reconfigures_at_each_size_change() {
    use codec_vp8::vpcc::VpLevel;
    let mut state = FlvDemuxState::default();
    // An independent, bare VP-ISOBMFF 1.0 declaration and a mislabeled
    // delta frame. Neither can supply a decoder's initial display size.
    let sequence = Bytes::from_static(b"\x90vp08\0\0\x82\x02\x02\x02\0\0");
    let delta = Bytes::from_static(b"\x91vp08\x31\0\0\xaa\xbb");
    let key = Bytes::from_static(b"\xa1vp08\x50\0\0\x9d\x01\x2a\x80\x02\x68\x01\x11\x22");
    let resized = Bytes::from_static(b"\x91vp08\x50\0\0\x9d\x01\x2a\x40\x01\xc0\x00\x11\x22");
    for body in [sequence.clone(), delta.clone()] {
        assert!(
            state
                .demux_body(FLVTagType::Video, 0, body)
                .unwrap()
                .is_empty()
        );
    }
    let check = |frames: &[MediaFrame], size| {
        let [MediaFrame::VideoConfig { config, .. }, sample] = frames else {
            panic!("expected a complete configuration and one sample");
        };
        assert!(
            matches!(config.as_ref(), VideoConfig::Vp8(cfg) if cfg.vpcc.level == VpLevel::Undefined)
        );
        assert_eq!(config.dimensions(), Some(size));
        assert!(sample.is_video_key_frame());
    };
    check(
        &state
            .demux_body(FLVTagType::Video, 11, key.clone())
            .unwrap(),
        (640, 360),
    );
    let frames = state
        .demux_body(FLVTagType::Video, 12, delta.clone())
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert!(!frames[0].is_video_key_frame());
    assert_eq!(
        state
            .demux_body(FLVTagType::Video, 13, key.clone())
            .unwrap()
            .len(),
        1
    );
    assert!(
        state
            .demux_body(FLVTagType::Video, 14, resized.slice(..12))
            .is_err()
    );
    check(
        &state.demux_body(FLVTagType::Video, 15, resized).unwrap(),
        (320, 192),
    );
    assert!(
        state
            .demux_body(FLVTagType::Video, 16, sequence)
            .unwrap()
            .is_empty()
    );
    assert!(
        state
            .demux_body(FLVTagType::Video, 17, delta.clone())
            .unwrap()
            .is_empty()
    );
    check(
        &state
            .demux_body(FLVTagType::Video, 18, key.clone())
            .unwrap(),
        (640, 360),
    );
    assert!(
        state
            .demux_body(FLVTagType::Video, 19, Bytes::from_static(b"\x92vp08"))
            .unwrap()
            .is_empty()
    );
    assert!(
        state
            .demux_body(FLVTagType::Video, 20, delta)
            .unwrap()
            .is_empty()
    );
    let restarted = state.demux_body(FLVTagType::Video, 21, key).unwrap();
    assert_eq!(restarted.len(), 2);
    assert!(
        matches!(&restarted[0], MediaFrame::VideoConfig { config, .. }
        if matches!(config.as_ref(), VideoConfig::Vp8(c) if c.vpcc.level != VpLevel::Undefined))
    );
}

#[test]
fn vp_picture_sizes_override_stale_metadata_in_both_enhanced_modes() {
    use codec_common::video::VideoFrameUnit;
    use codec_vp8::vpcc::VpLevel;

    // Independent bare 1.0 declarations and uncompressed header prefixes.
    // The VP9 prefixes are from libvpx-vp9 black frames at 64x48 and 80x64.
    for (codec, sequence, delta, first, second, sizes) in [
        (
            VideoCodecCommon::VP8,
            &b"\x90vp08\0\0\x82\x02\x02\x02\0\0"[..],
            &b"\x31\0\0\xaa\xbb"[..],
            &b"\x50\0\0\x9d\x01\x2a\x80\x02\x68\x01\x11\x22"[..],
            &b"\x50\0\0\x9d\x01\x2a\x40\x01\xc0\0\x11\x22"[..],
            [(640, 360), (320, 192)],
        ),
        (
            VideoCodecCommon::VP9,
            &b"\x90vp09\0\0\x82\x02\x02\x02\0\0"[..],
            &b"\x86\0\x40\x92\x9c\x48\x50\0\0\x03\x70\0\0\x54\x70"[..],
            &b"\x82\x49\x83\x42\0\x03\xf0\x02\xf6\x06\x38\x24"[..],
            &b"\x82\x49\x83\x42\0\x04\xf0\x03\xf6\x06\x38\x24"[..],
            [(64, 48), (80, 64)],
        ),
    ] {
        for modex in [false, true] {
            let mut state = FlvDemuxState::default();
            let metadata = MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(StreamMetadata {
                    video_codec: Some(codec),
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                }),
            };
            assert!(wire_round_trip(&mut state, &metadata).is_metadata());
            assert!(
                state
                    .demux_body(FLVTagType::Video, 0, Bytes::from_static(sequence))
                    .unwrap()
                    .is_empty()
            );
            let transitions = [
                (delta, None),
                (first, Some(sizes[0])),
                (first, None),
                (second, Some(sizes[1])),
                (first, Some(sizes[0])),
            ];
            for (index, (raw, dimensions)) in transitions.into_iter().enumerate() {
                let time = index as u64 * 10_000_000 + 625_000;
                let frame = Bytes::from_static(raw);
                let sample = MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        codec,
                        FrameType::CodedFrames,
                        MediaFrameTimestamp::with_timestamp_nano(time),
                    ),
                    payload: if codec == VideoCodecCommon::VP8 {
                        VideoFrameUnit::Vp8 { frame }
                    } else {
                        VideoFrameUnit::Vp9 { frame }
                    },
                };
                let wire =
                    media_frame_to_flv_tag_with_options(&sample, 4, FlvMuxOptions::enhanced(modex))
                        .unwrap()
                        .encode_to_bytes()
                        .unwrap();
                let mut output =
                    flv_tag_to_media_frames(FLVTag::decode_exact(wire).unwrap(), &mut state)
                        .unwrap();
                if index == 0 {
                    assert!(output.is_empty());
                    continue;
                }
                let expected_time = if modex {
                    time
                } else {
                    time / 1_000_000 * 1_000_000
                };
                let picture = output.pop().unwrap();
                assert!(picture.is_video_key_frame());
                assert_eq!(picture.get_decode_timestamp_ns(), expected_time);
                let Some(dimensions) = dimensions else {
                    assert!(output.is_empty());
                    continue;
                };
                let [
                    MediaFrame::VideoConfig {
                        config,
                        timestamp_nano,
                        ..
                    },
                ] = output.as_slice()
                else {
                    panic!("each changed picture requires a new configuration");
                };
                assert_eq!(*timestamp_nano, expected_time);
                assert_eq!(config.dimensions(), Some(dimensions));
                let record = match config.as_ref() {
                    VideoConfig::Vp8(c) => c.vpcc,
                    VideoConfig::Vp9(c) => c.vpcc,
                    _ => unreachable!(),
                };
                assert_eq!(record.level, VpLevel::Undefined);
            }
        }
    }
}

#[test]
fn vp_multitrack_picture_changes_commit_together_even_when_output_counts_differ() {
    // OneTrack SequenceStart for 7 and 9. Track 7 preserves level 0,
    // track 9 preserves level 21. The first two-track tag fails on track 9.
    let mut state = FlvDemuxState::default();
    for body in [
        &b"\x96\x00vp08\x07\0\0\x82\x02\x02\x02\0\0"[..],
        &b"\x96\x00vp08\x09\0\x15\x82\x02\x02\x02\0\0"[..],
    ] {
        assert!(
            state
                .demux_body(FLVTagType::Video, 0, Bytes::from_static(body))
                .unwrap()
                .is_empty()
        );
    }
    let key = b"\x50\0\0\x9d\x01\x2a\x80\x02\x68\x01\x11\x22";
    let tag = |last: &[u8]| {
        let mut wire = b"\x96\x11vp08".to_vec();
        for (id, frame) in [(7, &key[..]), (9, last)] {
            wire.extend_from_slice(&[id, 0, 0, frame.len() as u8]);
            wire.extend_from_slice(frame);
        }
        Bytes::from(wire)
    };
    assert!(
        state
            .demux_body(FLVTagType::Video, 10, tag(&key[..5]))
            .is_err()
    );
    let frames = state
        .demux_body(FLVTagType::Video, 11, tag(b"\x31\0\0\xaa\xbb"))
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.video_layer() == Some("7")));
    assert!(matches!(&frames[0], MediaFrame::VideoConfig { config, .. }
        if matches!(config.as_ref(), VideoConfig::Vp8(c) if c.vpcc.level.as_u8() == 0)));
    let frames = state.demux_body(FLVTagType::Video, 12, tag(key)).unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].video_layer(), Some("7"));
    assert_eq!(frames[1].video_layer(), Some("9"));
    assert_eq!(frames[2].video_layer(), Some("9"));
    assert!(matches!(&frames[1], MediaFrame::VideoConfig { config, .. }
        if matches!(config.as_ref(), VideoConfig::Vp8(c) if c.vpcc.level.as_u8() == 21)));
}

#[test]
fn test_enhanced_flv_vp9_sequence_header_and_coded_frame_wire_roundtrip() {
    let mut state = FlvDemuxState::default();
    use std::num::NonZeroU32;

    use codec_vp9::header::{
        Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
        Vp9IntraFrameInfo, Vp9Profile,
    };

    let kf_hdr = Vp9FrameHeader {
        profile: Vp9Profile::Profile0,
        kind: Vp9FrameHeaderKind::KeyFrame {
            show_frame: true,
            error_resilient_mode: false,
            info: Vp9IntraFrameInfo {
                color_config: Vp9ColorConfig {
                    bit_depth: codec_vp8::vpcc::VpBitDepth::Bit8,
                    color_space: Vp9ColorSpace::Bt709,
                    color_range: Vp9ColorRange::StudioSwing,
                    subsampling_x: true,
                    subsampling_y: true,
                },
                width: NonZeroU32::new(1280).unwrap(),
                height: NonZeroU32::new(720).unwrap(),
                render_width: NonZeroU32::new(1280).unwrap(),
                render_height: NonZeroU32::new(720).unwrap(),
            },
        },
    };
    let mut vp9_cfg =
        Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap()).unwrap();
    vp9_cfg.vpcc.level = codec_vp8::vpcc::VpLevel::L5_1;
    vp9_cfg.vpcc.chroma_subsampling = codec_vp8::vpcc::VpChromaSubsampling::Yuv420Colocated;
    vp9_cfg.vpcc.colour_primaries = wire_codec::cicp::CicpColorPrimaries::Unspecified;
    let expected_vpcc = vp9_cfg.vpcc;
    let cfg_frame = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp9(vp9_cfg)),
        layer_id: None,
    };
    assert!(wire_frames(&mut state, &cfg_frame).is_empty());

    let raw_vp9_kf = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x33, 0x44]).unwrap());
    // The second indexed header advertises profile 1, unlike SequenceStart.
    // A rejected sample must not consume the pending keyframe configuration.
    let mixed =
        codec_vp9::superframe::pack_superframe(&[raw_vp9_kf.clone(), Bytes::from_static(&[0xa8])])
            .unwrap();
    let body = Bytes::from([&b"\x91vp09"[..], &mixed].concat());
    let error = state.demux_body(FLVTagType::Video, 20, body).unwrap_err();
    assert_eq!(
        error.diagnostic().unwrap().code(),
        "vp9.configuration_mismatch"
    );
    let vid_frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP9,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(40_000_000),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp9 {
            frame: raw_vp9_kf.clone(),
        },
    };
    let mut frames = wire_frames(&mut state, &vid_frame);
    assert_eq!(frames.len(), 2);
    let MediaFrame::VideoConfig { config, .. } = &frames[0] else {
        panic!("expected VP9 VideoConfig before keyframe");
    };
    assert!(matches!(config.as_ref(), VideoConfig::Vp9(c) if c.vpcc == expected_vpcc));
    assert_eq!(config.dimensions(), Some((1280, 720)));
    let MediaFrame::Video {
        frame_info,
        payload,
    } = frames.pop().unwrap()
    else {
        panic!("expected VP9 Video");
    };
    assert_eq!(frame_info.codec_id, VideoCodecCommon::VP9);
    assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
    assert!(matches!(
        payload,
        codec_common::video::VideoFrameUnit::Vp9 { ref frame } if frame == &raw_vp9_kf
    ));
    assert!(wire_round_trip(&mut state, &vid_frame).is_video_key_frame());
}

#[test]
fn test_enhanced_flv_hevc_sequence_header_and_coded_frame_wire_roundtrip() {
    let mut state = FlvDemuxState::default();
    use std::num::NonZeroU32;

    use codec_common::video::{HevcVideoConfig, VideoFrameUnit};
    use codec_hevc::{
        nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
        params::{HevcPps, HevcSps, HevcVps},
        ptl::HevcProfileTierLevel,
    };

    let vps = HevcVps::default();
    let sps = HevcSps::minimal_main(
        NonZeroU32::new(1920).unwrap(),
        NonZeroU32::new(1080).unwrap(),
        HevcProfileTierLevel::default(),
    );
    let pps = HevcPps::default();
    let cfg_frame = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(HevcVideoConfig {
            vps: Some(vps),
            sps: Some(sps),
            pps: Some(pps),
            hvcc: None,
        })),
        layer_id: None,
    };
    let MediaFrame::VideoConfig { config, .. } = wire_round_trip(&mut state, &cfg_frame) else {
        panic!("expected HEVC VideoConfig");
    };
    assert_eq!(config.dimensions(), Some((1920, 1080)));
    assert_eq!(config.nalu_length_size(), Some(4));

    // 1. CodedFramesX (CTS == 0) + IDR_W_RADL
    let idr_nalu = HevcNalUnit::new(
        HevcNaluHeader::new(HevcNaluType::IdrWRadl),
        Bytes::from_static(&[0xAA, 0xBB, 0xCC]),
    );
    let kf_frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::HEVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(33_000_000),
        ),
        payload: VideoFrameUnit::Hevc {
            nal_units: vec![idr_nalu.clone()],
        },
    };
    let MediaFrame::Video {
        frame_info: kf_info,
        payload: kf_payload,
    } = wire_round_trip(&mut state, &kf_frame)
    else {
        panic!("expected HEVC KeyFrame");
    };
    assert_eq!(kf_info.codec_id, VideoCodecCommon::HEVC);
    assert_eq!(kf_info.frame_type, FrameType::KeyFrame);
    assert_eq!(kf_info.timestamp.dts_ms(), 33);
    assert_eq!(kf_info.timestamp.pts_ms(), 33);
    assert!(
        matches!(kf_payload, VideoFrameUnit::Hevc { ref nal_units } if nal_units == &[idr_nalu])
    );

    // 2. CodedFrames (CTS == 66ms B-frame offset)
    let trail_nalu = HevcNalUnit::new(
        HevcNaluHeader::new(HevcNaluType::TrailR),
        Bytes::from_static(&[0x11, 0x22]),
    );
    let mut ts_b = MediaFrameTimestamp::with_timestamp_ms(66);
    ts_b.apply_offset_ms(66); // DTS = 66ms, PTS = 132ms (CTS = 66ms)
    let b_frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, FrameType::CodedFrames, ts_b),
        payload: VideoFrameUnit::Hevc {
            nal_units: vec![trail_nalu.clone()],
        },
    };
    let MediaFrame::Video {
        frame_info: b_info,
        payload: b_payload,
    } = wire_round_trip(&mut state, &b_frame)
    else {
        panic!("expected HEVC B-frame");
    };
    assert_eq!(b_info.timestamp.dts_ms(), 66);
    assert_eq!(b_info.timestamp.pts_ms(), 132);
    assert!(
        matches!(b_payload, VideoFrameUnit::Hevc { ref nal_units } if nal_units == &[trail_nalu])
    );
}

#[test]
fn malformed_av1_config_reports_track_and_nested_obu_without_installing_it() {
    use codec_av1::errors::Av1CodecError;
    use yams_diagnostics::{DiagnosticReport, typed_causes};

    let mut state = FlvDemuxState::default();
    state
        .demux_body(
            FLVTagType::Video,
            50,
            Bytes::from_static(b"\x96\x00avc1\x07\x01\x42\x00\x1e\xfc\xe0\x00"),
        )
        .unwrap();
    assert_eq!(state.video_nalu_length_for(7), 1);
    let error = state
        .demux_body(
            FLVTagType::Video,
            57,
            Bytes::from_static(b"\x96\x00av01\x07\x81\x08\x0c\x00\x12\x00\x0a\x01\xe0"),
        )
        .unwrap_err();
    assert!(matches!(
        typed_causes::<Av1CodecError>(&error).last(),
        Some(Av1CodecError::InvalidProfile(7))
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "av1.profile");
    assert_eq!(report.frames()[0].operation(), "flv.decode_video_config");
    let path = report.to_string();
    assert!(path.contains("track_id=7 dts_ms=57"));
    assert!(path.contains("index=1 offset=2"));
    assert_eq!(state.video_nalu_length_for(7), 1);
    let frames = state
        .demux_body(
            FLVTagType::Video,
            60,
            Bytes::from_static(b"\x96\x00av01\x07\x81\x08\x0c\x00"),
        )
        .unwrap();
    assert_eq!(frames[0].video_layer(), Some("7"));
    assert!(frames[0].is_sequence_header());
}

#[test]
fn test_enhanced_flv_av1_sequence_header_and_coded_frame_wire_roundtrip() {
    let mut state = FlvDemuxState::default();
    use std::num::NonZeroU32;

    use codec_av1::{
        obu::{Av1Obu, Av1ObuType, encode_av1_obus},
        seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
    };
    use codec_common::video::{Av1VideoConfig, VideoFrameUnit};

    let seq = Av1SequenceHeader {
        seq_profile: Av1Profile::Main,
        still_picture: false,
        reduced_still_picture_header: false,
        seq_level_idx_0: Av1Level::LEVEL_4_0,
        seq_tier_0: Av1Tier::Main,
        initial_display_delay_minus_1_0: None,
        max_frame_width: NonZeroU32::new(1920).unwrap(),
        max_frame_height: NonZeroU32::new(1080).unwrap(),
        color_config: Av1ColorConfig::default(),
        film_grain_params_present: false,
        tools: Default::default(),
    };
    let av1_cfg = Av1VideoConfig::from_sequence_header(&seq, None).unwrap();
    let cfg_frame = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(av1_cfg)),
        layer_id: None,
    };
    let MediaFrame::VideoConfig { config, .. } = wire_round_trip(&mut state, &cfg_frame) else {
        panic!("expected AV1 VideoConfig");
    };
    assert_eq!(config.dimensions(), Some((1920, 1080)));
    assert_eq!(config.nalu_length_size(), None);

    let kf_obus = encode_av1_obus(&[
        seq.to_obu().unwrap(),
        Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x10, 0xDE, 0xAD])),
    ]);
    let kf_frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AV1,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(41_500_000),
        ),
        payload: VideoFrameUnit::Av1 {
            frame: kf_obus.clone(),
        },
    };
    let MediaFrame::Video {
        frame_info,
        payload,
    } = wire_round_trip(&mut state, &kf_frame)
    else {
        panic!("expected AV1 Video");
    };
    assert_eq!(frame_info.codec_id, VideoCodecCommon::AV1);
    assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
    assert_eq!(frame_info.timestamp.pts(), 41_500_000);
    assert!(matches!(payload, VideoFrameUnit::Av1 { ref frame } if frame == &kf_obus));
}

#[test]
fn test_enhanced_flv_without_mod_ex_writes_direct_fourcc_header_for_mpegts_js() {
    // Sub-millisecond timestamp (22.5ms) with emit_mod_ex = false MUST omit ModEx (PacketType 7)
    // so browser HTTP-FLV demuxers (mpegts.js 1.8.0) see FourCC directly at tag body bytes [1..5].
    let opus_frame = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            22_500_000,
        ),
        payload: Bytes::from_static(&[0xFC, 0xAA, 0xBB]),
    };
    let no_modex_wire =
        media_frame_to_flv_tag_with_options(&opus_frame, 4, FlvMuxOptions::enhanced(false))
            .unwrap()
            .encode_to_bytes()
            .unwrap();
    // 11-byte FLVTagHeader, then body[0] = 0x91 (SoundFormat=9 ExHeader, PacketType=1 CodedFrames),
    // body[1..5] = b"Opus", body[5..] = payload
    assert_eq!(no_modex_wire[11], 0x91);
    assert_eq!(&no_modex_wire[12..16], b"Opus");
    assert_eq!(&no_modex_wire[16..], &[0xFC, 0xAA, 0xBB]);
}

#[test]
fn script_round_trip_preserves_fields_and_millisecond_timestamp() {
    let expected = StreamMetadata {
        width: Some(1280),
        height: Some(720),
        video_codec: Some(VideoCodecCommon::AVC),
        frame_rate: Some(29.97),
        audio_codec: Some(AudioCodecCommon::AAC),
        audio_channels: Some(2),
        audio_sample_rate: Some(44_100),
        ..StreamMetadata::default()
    };
    let frame = MediaFrame::Metadata {
        timestamp_nano: 12_345_678,
        metadata: Box::new(expected.clone()),
    };
    let MediaFrame::Metadata {
        timestamp_nano,
        metadata,
    } = wire_round_trip(&mut FlvDemuxState::default(), &frame)
    else {
        panic!("expected script metadata");
    };
    assert_eq!(*metadata, expected);
    assert_eq!(timestamp_nano, 12_000_000);
}

#[test]
fn mux_reports_out_of_range_timestamps() {
    let frame = MediaFrame::Metadata {
        timestamp_nano: (i32::MAX as u64 + 1) * 1_000_000,
        metadata: Box::default(),
    };
    let err = media_frame_to_flv_tag(&frame, 4).unwrap_err();
    assert!(
        matches!(err, FlvAdapterError::TimestampOutOfRange { dts_ns, .. }
        if dts_ns == frame.get_decode_timestamp_ns())
    );
    assert!(yams_diagnostics::find_source::<std::num::TryFromIntError>(&err).is_some());
    assert_eq!(err.diagnostic().unwrap().code(), "flv.timestamp");
    assert!(matches!(
        media_frame_to_flv_tag(&frame, 3),
        Err(FlvAdapterError::InvalidNaluWidth(3))
    ));
}

#[test]
fn conflicting_video_declaration_reports_only_codec_names() {
    let frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::CodedFrames,
            MediaFrameTimestamp::with_timestamp_ms(1),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp9 {
            frame: Bytes::from_static(b"PRIVATE_VIDEO"),
        },
    };
    let error = FlvMuxState::default()
        .mux(&frame, FlvMuxOptions::enhanced(true))
        .unwrap_err();
    assert!(matches!(
        error,
        FlvAdapterError::VideoCodecMismatch {
            declared: VideoCodecCommon::VP8,
            actual: VideoCodecCommon::VP9,
        }
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&error)
        .with_fallback(error.diagnostic().unwrap());
    assert_eq!(report.code(), "flv.video_codec_mismatch");
    assert!(report.to_string().contains("declared=VP8 actual=VP9"));
    assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
}

#[test]
fn signed_avc_composition_round_trips_with_declared_width() {
    for width in [1u8, 2, 4] {
        let mut demux = FlvDemuxState::default();
        let mut mux = FlvMuxState::default();
        let cfg = demux
            .demux_body(
                FLVTagType::Video,
                0,
                Bytes::from(vec![
                    0x17,
                    0,
                    0,
                    0,
                    0,
                    1,
                    0x42,
                    0,
                    0x1e,
                    0xfc | (width - 1),
                    0xe0,
                    0,
                ]),
            )
            .unwrap()
            .pop()
            .unwrap();
        let mut input = vec![0x17, 1, 0xff, 0xff, 0xec];
        input.extend_from_slice(&5u32.to_be_bytes()[4 - width as usize..]);
        input.extend_from_slice(&[0x65, 0x88, 0x84, 0, 0x10]);
        let input = Bytes::from(input);
        assert!(
            demux
                .demux_body(FLVTagType::Video, 19, input.clone())
                .is_err()
        );
        let mut frame = demux
            .demux_body(FLVTagType::Video, 100, input.clone())
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(frame.get_decode_timestamp_ns(), 100_000_000);
        assert_eq!(frame.get_presentation_timestamp_ns(), 80_000_000);
        assert!(matches!(
            mux.mux(&frame, FlvMuxOptions::enhanced(true)),
            Err(FlvAdapterError::MissingNaluLength(VideoCodecCommon::AVC))
        ));
        mux.mux(&cfg, FlvMuxOptions::STANDARD).unwrap();
        assert_eq!(
            mux.mux(&frame, FlvMuxOptions::STANDARD)
                .unwrap()
                .unwrap()
                .body_with_filter
                .encode_to_bytes()
                .unwrap(),
            input
        );
        for (offset, valid) in [
            (-8_388_609i64, false),
            (-8_388_608, true),
            (8_388_607, true),
            (8_388_608, false),
        ] {
            frame.set_decode_timestamp_ns(9_000_000_000_000);
            frame.set_presentation_timestamp_ns((9_000_000 + offset) as u64 * 1_000_000);
            let result = mux.mux(&frame, FlvMuxOptions::enhanced(false));
            if valid {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(FlvAdapterError::CompositionTimeOutOfRange { cts_ms })
                    if cts_ms == offset)
                );
            }
        }
    }
}

#[test]
fn legacy_seek_command_does_not_invalidate_track_zero() {
    let mut state = FlvDemuxState::default();
    let config = Bytes::from_static(&[0x17, 0, 0, 0, 0, 1, 0x42, 0, 0x1e, 0xfc, 0xe0, 0]);
    state.demux_body(FLVTagType::Video, 0, config).unwrap();
    let command = Bytes::from_static(&[0x57, 0, 0, 0, 0, 0]);
    assert!(
        state
            .demux_body(FLVTagType::Video, 1, command)
            .unwrap()
            .is_empty()
    );
    let sample = Bytes::from_static(&[0x17, 1, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0, 0x10]);
    assert!(matches!(
        state
            .demux_body(FLVTagType::Video, 2, sample)
            .unwrap()
            .as_slice(),
        [MediaFrame::Video { .. }]
    ));
}

fn mp3_frame(header: [u8; 4], len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    bytes[..4].copy_from_slice(&header);
    bytes
}

#[test]
fn inband_mp3_reconfiguration_is_atomic_and_vbr_does_not_repeat_headers() {
    let first = mp3_frame([0xff, 0xfb, 0xa4, 0x44], 480);
    let second = mp3_frame([0xff, 0xfb, 0x96, 0x04], 385);
    let low = mp3_frame([0xff, 0xf3, 0x84, 0xc0], 192);
    let mut state = FlvDemuxState::default();
    let demux = |state: &mut FlvDemuxState, data: &[&[u8]]| {
        state.demux_body(FLVTagType::Audio, 11, data.concat().into())
    };
    let err = demux(&mut state, &[&[0x2f], &first, &second[..20]]).unwrap_err();
    assert!(matches!(err, FlvAdapterError::DecodeAudioConfig(_)));
    assert!(err.diagnostic().is_some());
    let frames = demux(&mut state, &[&[0x2f], &first, &second]).unwrap();
    let [config, a, b] = frames.as_slice() else {
        panic!()
    };
    assert!(
        matches!(config, MediaFrame::AudioConfig { audio_format, .. }
        if audio_format.sample_rate.as_hz() == 48000)
    );
    assert_eq!(a.get_decode_timestamp_ns(), 11_000_000);
    assert_eq!(b.get_decode_timestamp_ns(), 35_000_000);
    assert!(
        matches!(b, MediaFrame::Audio {frame_info, ..} if frame_info.duration_nano.unwrap().get() == 24_000_000)
    );
    let mut mux = FlvMuxState::default();
    for (options, prefix) in [
        (FlvMuxOptions::STANDARD, &b"\x2f"[..]),
        (FlvMuxOptions::enhanced(false), &b"\x91.mp3"[..]),
    ] {
        assert!(mux.mux(config, options).unwrap().is_none());
        let tag = mux.mux(a, options).unwrap().unwrap();
        assert_eq!(
            tag.body_with_filter.encode_to_bytes().unwrap(),
            [prefix, &first].concat()
        );
    }
    assert_eq!(demux(&mut state, &[b"\x91.mp3", &second]).unwrap().len(), 1);
    let mut mislabeled = a.clone();
    let MediaFrame::Audio { payload, .. } = &mut mislabeled else {
        panic!()
    };
    *payload = Bytes::copy_from_slice(&low);
    assert!(matches!(
        mux.mux(&mislabeled, FlvMuxOptions::STANDARD),
        Err(FlvAdapterError::AudioConfigMismatch(AudioCodecCommon::MP3))
    ));
    assert!(mux.mux(b, FlvMuxOptions::STANDARD).unwrap().is_some());
    assert!(matches!(
        demux(&mut state, &[&[0xef], &first]),
        Err(FlvAdapterError::AudioConfigMismatch(_))
    ));
    let changed = demux(&mut state, &[b"\x91.mp3", &low]).unwrap();
    assert!(
        matches!(changed.as_slice(), [MediaFrame::AudioConfig {audio_format, ..}, MediaFrame::Audio { .. }]
        if audio_format.sample_rate.as_hz() == 24000 && audio_format.channels.count() == 1)
    );
    let eight = mp3_frame([0xff, 0xe3, 0x48, 0xc0], 288);
    let changed = demux(&mut state, &[&[0xe6], &eight]).unwrap();
    assert!(
        mux.mux(&changed[0], FlvMuxOptions::STANDARD)
            .unwrap()
            .is_none()
    );
    let tag = mux
        .mux(&changed[1], FlvMuxOptions::STANDARD)
        .unwrap()
        .unwrap();
    assert_eq!(tag.body_with_filter.encode_to_bytes().unwrap()[0] >> 4, 14);
}

#[test]
fn mp3_8khz_wire_id_cannot_bypass_mp3_validation() {
    let sample = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::MP38KHZ,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            0,
        ),
        payload: Bytes::from_static(b"not an MP3 frame"),
    };
    let mut mux = FlvMuxState::default();
    for options in [FlvMuxOptions::STANDARD, FlvMuxOptions::enhanced(false)] {
        assert!(!options.supports_audio(AudioCodecCommon::MP38KHZ));
        assert!(matches!(
            mux.mux(&sample, options),
            Err(FlvAdapterError::UnsupportedAudioCodec(
                AudioCodecCommon::MP38KHZ
            ))
        ));
        assert!(matches!(
            media_frame_to_flv_tag_with_options(&sample, 4, options),
            Err(FlvAdapterError::UnsupportedAudioCodec(
                AudioCodecCommon::MP38KHZ
            ))
        ));
    }
}

#[test]
fn eac3_vbr_tag_advertises_its_peak_once_in_either_order() {
    let raw = include_bytes!("../../../codec/ac3/tests/mono.eac3");
    // Same mono service with 2048 additional fill bytes, 576 kb/s.
    let mut large = raw[..raw.len() - 2].to_vec();
    large[2..4].copy_from_slice(&0x047f_u16.to_be_bytes());
    large.resize(large.len() + 2048, 0);
    large.extend_from_slice(&0xfa0f_u16.to_be_bytes());
    for (a, b) in [
        (raw.as_slice(), large.as_slice()),
        (large.as_slice(), raw.as_slice()),
    ] {
        let mut state = FlvDemuxState::default();
        let body = Bytes::from([b"\x91ec-3".as_slice(), a, b].concat());
        let frames = state
            .demux_body(FLVTagType::Audio, 0, body.clone())
            .unwrap();
        assert!(matches!(frames.as_slice(), [
            MediaFrame::AudioConfig { config, .. },
            MediaFrame::Audio { payload: first, .. },
            MediaFrame::Audio { payload: second, .. },
        ] if matches!(config.as_ref(), AudioConfig::Eac3(c) if c.data_rate_kbps() == 576)
            && first.as_ref() == a && second.as_ref() == b));
        assert_eq!(
            state.demux_body(FLVTagType::Audio, 64, body).unwrap().len(),
            2
        );
    }
}

#[test]
fn eac3_coded_frames_keep_packet_boundaries_and_require_explicit_enhanced_support() {
    let raw = include_bytes!("../../../codec/ac3/tests/mono.eac3");
    let packet = [b"\x91ec-3".as_slice(), raw].concat();
    let mut state = FlvDemuxState::default();
    let mut push =
        |data: &[u8]| state.demux_body(FLVTagType::Audio, 10, Bytes::copy_from_slice(data));
    assert!(push(b"\x90ec-3").unwrap().is_empty());
    assert!(push(b"\x90ec-3\x02\x00\x20\x02\x00").is_err());
    assert!(push(&[b"\x91ac-3".as_slice(), raw].concat()).is_err());
    let mut aggregate = [packet.as_slice(), raw].concat();
    *aggregate.last_mut().unwrap() ^= 1;
    assert!(matches!(
        push(&aggregate),
        Err(FlvAdapterError::DecodeAudioConfig(_))
    ));
    *aggregate.last_mut().unwrap() ^= 1;
    let frames = push(&aggregate).unwrap();
    let [config, first, second] = frames.as_slice() else {
        panic!()
    };
    assert!(
        matches!(config, MediaFrame::AudioConfig { config, audio_format, .. }
        if matches!(config.as_ref(), AudioConfig::Eac3(cfg) if cfg.data_rate_kbps() == 64)
        && audio_format.channels == ChannelLayout::Mono)
    );
    for (sample, ts) in [(first, 10_000_000), (second, 42_000_000)] {
        assert!(matches!(sample, MediaFrame::Audio { frame_info, payload }
            if frame_info.codec_id == AudioCodecCommon::EAC3 && frame_info.timestamp_nano == ts
            && frame_info.duration_nano.unwrap().get() == 32_000_000 && payload.as_ref() == raw));
    }
    assert_eq!(push(&packet).unwrap().len(), 1);
    let mut mux = FlvMuxState::default();
    for options in [
        FlvMuxOptions::STANDARD,
        FlvMuxOptions::negotiated(false, true, true, false),
    ] {
        assert!(matches!(
            mux.mux(config, options),
            Err(FlvAdapterError::UnsupportedAudioCodec(
                AudioCodecCommon::EAC3
            ))
        ));
    }
    let options = FlvMuxOptions::negotiated(false, false, false, true);
    assert!(mux.mux(config, options).unwrap().is_none());
    let tag = mux.mux(first, options).unwrap().unwrap();
    assert_eq!(tag.body_with_filter.encode_to_bytes().unwrap(), packet);
}

#[test]
fn ffmpeg_ac3_signals_are_validated_before_exposing_the_first_sample() {
    let raw = include_bytes!("../../../codec/ac3/tests/surround.ac3");
    let packet = [b"\x91ac-3".as_slice(), raw].concat();
    for mask in [0x060f_u32, 0x003f] {
        let mut state = FlvDemuxState::default();
        let mut push =
            |data: &[u8]| state.demux_body(FLVTagType::Audio, 10, Bytes::copy_from_slice(data));
        assert!(push(b"\x90ac-3").unwrap().is_empty());
        assert!(push(b"\x94ac-3\x01\x02\0\0\0\x03").unwrap().is_empty());
        assert!(matches!(
            push(&packet),
            Err(FlvAdapterError::AudioConfigMismatch(AudioCodecCommon::AC3))
        ));
        assert!(
            push(&[b"\x94ac-3\x01\x06".as_slice(), &mask.to_be_bytes()].concat())
                .unwrap()
                .is_empty()
        );
        let mut corrupt = packet.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(matches!(
            push(&corrupt),
            Err(FlvAdapterError::DecodeAudioConfig(_))
        ));
        let frames = push(&packet).unwrap();
        let [config, audio] = frames.as_slice() else {
            panic!()
        };
        assert!(matches!(config, MediaFrame::AudioConfig {audio_format, ..}
            if audio_format.channels == ChannelLayout::ThreeFrontSidePair {lfe: true}));
        assert_eq!(push(&packet).unwrap().len(), 1);
        let mut mux = FlvMuxState::default();
        assert!(matches!(
            mux.mux(config, FlvMuxOptions::STANDARD),
            Err(FlvAdapterError::UnsupportedAudioCodec(
                AudioCodecCommon::AC3
            ))
        ));
        let options = FlvMuxOptions::enhanced(false);
        assert!(mux.mux(config, options).unwrap().is_none());
        let tag = mux.mux(audio, options).unwrap().unwrap();
        assert_eq!(tag.body_with_filter.encode_to_bytes().unwrap(), packet);
        assert!(matches!(
            push(b"\x91ec-3"),
            Err(FlvAdapterError::DecodeAudioConfig(_))
        ));
    }
}
