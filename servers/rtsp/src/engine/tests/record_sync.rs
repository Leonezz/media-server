use rtp_formats::rtcp::{sdes::RtcpSourceDescriptionPacket, sender_report::RtcpSenderReport};

use super::*;

const OPUS_SDP: &str = "m=audio 0 RTP/AVP 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=control:streamid=1\r\n";
const OPUS_WITH_EVENTS: &str = "m=audio 0 RTP/AVP 111 101\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-16\r\n\
a=control:streamid=1\r\n";
const OPUS: &[u8] = &[0xf8, 0, 0xfe];
const BASE: &str = "rtsp://127.0.0.1/live/pair";
const VIDEO: u32 = 0x1111;
const AUDIO: u32 = 0x3333;

struct Recorder {
    engine: RtspServerEngine,
    frames: Vec<MediaFrame>,
}

impl Recorder {
    fn new(now: Instant, audio_sdp: &str) -> Self {
        let mut recorder = Self::setup(now, audio_sdp, 2);
        recorder.record(now);
        recorder
    }

    fn setup(now: Instant, audio_sdp: &str, tracks: u32) -> Self {
        let mut engine = RtspServerEngine::new(ClockAnchor::new(now, UNIX_EPOCH));
        engine
            .set_presentation(
                format!("{VP8_ANNOUNCE_SDP}{audio_sdp}").parse().unwrap(),
                BASE.parse().unwrap(),
                RtspDirection::Record,
            )
            .unwrap();
        for index in 0..tracks {
            let request = RtspRequest::builder(
                RtspMethod::Setup,
                format!("{BASE}/streamid={index}").parse::<Url>().unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, (index + 1).to_string())
            .unwrap()
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
            .unwrap();
            let request = if index == 0 {
                request
            } else {
                request.header(RtspHeader::Session, "pair").unwrap()
            };
            engine.feed_inbound(&encode_client_msg(RtspMessage::Request(
                request.build().unwrap(),
            )));
            let Some(RtspEngineEvent::ControlRequest(req)) = engine.step(now).unwrap() else {
                panic!("expected SETUP");
            };
            let commit = engine
                .prepare_setup(&req)
                .unwrap()
                .stage(now, 0xaaaa + index, "pair".to_owned(), None, 1.0)
                .unwrap()
                .commit();
            engine.send_response(&req, commit.response).unwrap();
            engine.on_outbound_written(now, engine.pending_outbound_len());
        }
        Self {
            engine,
            frames: Vec::new(),
        }
    }

    fn record(&mut self, now: Instant) {
        self.engine.feed_inbound(
            format!("RECORD {BASE} RTSP/1.0\r\nCSeq: 3\r\nSession: pair\r\n\r\n").as_bytes(),
        );
        let Some(RtspEngineEvent::ControlRequest(req)) = self.engine.step(now).unwrap() else {
            panic!("expected RECORD");
        };
        self.engine
            .send_response(&req, rtsp_server_simple_response(RtspStatus::OK))
            .unwrap();
        assert_eq!(self.engine.mode(), RtspEngineMode::Recording);
        self.engine
            .on_outbound_written(now, self.engine.pending_outbound_len());
    }

    fn reject_duplicate_record(&mut self, now: Instant) {
        self.engine.feed_inbound(
            format!("RECORD {BASE} RTSP/1.0\r\nCSeq: 4\r\nSession: pair\r\n\r\n").as_bytes(),
        );
        assert!(self.engine.step(now).unwrap().is_none());
        let mut buf = BytesMut::from(self.engine.out_buf());
        let Some(RtspMessage::Response(reply)) =
            RtspMessageFramed::default().decode(&mut buf).unwrap()
        else {
            panic!("missing duplicate RECORD rejection");
        };
        assert_eq!(reply.status(), RtspStatus::MethodNotValidInThisState);
        self.engine
            .on_outbound_written(now, self.engine.pending_outbound_len());
    }

    fn expire(&mut self, now: Instant) {
        self.engine.handle_timeout(now, 1.0).unwrap();
        self.collect(now);
    }

    fn finish(&mut self, now: Instant) {
        loop {
            let (frames, finished) = self.engine.finish_recording(now);
            self.frames.extend(frames);
            if finished {
                break;
            }
        }
        let (frames, finished) = self.engine.finish_recording(now);
        assert!(
            finished && frames.is_empty(),
            "duplicate output after drain"
        );
    }

    fn collect(&mut self, now: Instant) {
        while let Some(event) = self.engine.step(now).unwrap() {
            let RtspEngineEvent::IngressMediaFrames(frames) = event else {
                panic!("expected recording output");
            };
            self.frames.extend(frames);
        }
    }

    fn send(&mut self, now: Instant, channel: u8, bytes: Bytes) {
        let packet = RtspInterleavedPacket::try_new(channel, bytes).unwrap();
        self.engine
            .feed_inbound(&encode_client_msg(RtspMessage::Interleaved(packet)));
        self.collect(now);
    }

    fn sr(&mut self, now: Instant, channel: u8, ssrc: u32, ts: u32, cname: &str) {
        self.sr_at(now, channel, ssrc, ts, cname, 10u64 << 32);
    }

    fn sr_at(&mut self, now: Instant, channel: u8, ssrc: u32, ts: u32, cname: &str, ntp: u64) {
        let compound = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::SenderReport(
                RtcpSenderReport::builder()
                    .ssrc(ssrc)
                    .ntp(ntp.into())
                    .rtp_timestamp(ts)
                    .build(),
            ))
            .packet(RtcpPacket::SourceDescription(
                RtcpSourceDescriptionPacket::builder()
                    .cname(ssrc, cname.to_owned())
                    .unwrap()
                    .build()
                    .unwrap(),
            ))
            .build()
            .unwrap();
        self.send(now, channel, compound.encode_to_bytes().unwrap());
    }

    fn video(&mut self, now: Instant, ts: u32) {
        let packet = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .marker(true)
                .sequence_number(1)
                .timestamp(ts)
                .ssrc(VIDEO)
                .build(),
            Bytes::from_static(&[
                0x10, 0x10, 0, 0, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0, 0xaa,
            ]),
        );
        self.send(now, 0, packet.encode_to_bytes().unwrap());
    }

    fn opus(&mut self, now: Instant, seq: u16, ts: u32) {
        self.audio(now, AUDIO, 111, seq, ts, OPUS);
    }

    fn audio(
        &mut self,
        now: Instant,
        ssrc: u32,
        pt: u8,
        seq: u16,
        ts: u32,
        payload: &'static [u8],
    ) {
        let packet = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(pt.try_into().unwrap())
                .marker(true)
                .sequence_number(seq)
                .timestamp(ts)
                .ssrc(ssrc)
                .build(),
            Bytes::from_static(payload),
        );
        self.send(now, 2, packet.encode_to_bytes().unwrap());
    }

    fn assert_samples(&self, audio: &[u64], video: &[u64]) {
        let mut audio_times = Vec::new();
        let mut video_times = Vec::new();
        for frame in &self.frames {
            let times = match frame {
                MediaFrame::Audio { .. } => &mut audio_times,
                MediaFrame::Video { .. } => &mut video_times,
                _ => continue,
            };
            let pts = frame.get_presentation_timestamp_ns();
            assert_eq!(frame.get_decode_timestamp_ns(), pts);
            times.push(pts);
        }
        assert_eq!(audio_times, audio, "audio PTS");
        assert_eq!(video_times, video, "video PTS");
    }
}

#[test]
fn record_sr_preserves_opus_lead_across_wrap_before_or_after_rtp() {
    for early in [false, true] {
        for video_first in [false, true] {
            let now = Instant::now();
            let mut recorder = Recorder::new(now, OPUS_SDP);
            let reports = |r: &mut Recorder, at| {
                // A report on the right channel from a different SSRC cannot
                // select the primary. The first accepted video AU selects it.
                r.sr(at, 1, 0x7777, 0, "pair");
                r.sr(at, 3, AUDIO, 48_000, "pair");
                r.sr(at, 1, VIDEO, 0u32.wrapping_sub(585), "pair");
            };
            if early {
                reports(&mut recorder, now);
            }
            // 585 ticks at 90 kHz put the first picture 6.5 ms after the
            // first audio AU, independently of the order and 40 ms arrival lag.
            let later = now + Duration::from_millis(40);
            if video_first {
                recorder.video(now, 0);
                recorder.opus(later, 1, 48_000);
            } else {
                recorder.opus(now, 1, 48_000);
                recorder.video(later, 0);
            }
            if !early {
                reports(&mut recorder, later + Duration::from_millis(1));
            }
            recorder.assert_samples(&[0], &[6_500_000]);
        }
    }
}

#[test]
fn record_sr_preserves_one_aac_frame_of_lead_and_both_aggregated_aus() {
    let now = Instant::now();
    let mut recorder = Recorder::new(
        now,
        "m=audio 0 RTP/AVP 98\r\n\
a=rtpmap:98 MPEG4-GENERIC/48000/2\r\n\
a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1190;sizeLength=13;indexLength=3;indexDeltaLength=3\r\n\
a=control:streamid=1\r\n",
    );
    recorder.video(now, 90_000);
    // The reports differ by a full second, plus 1024 extra audio ticks
    // on the RTP timeline. Each AU has its own timestamp (RFC 3640).
    recorder.sr(now, 1, VIDEO, 90_000, "pair");
    recorder.sr_at(now, 3, AUDIO, 48_000 + 1_024, "pair", 11u64 << 32);
    recorder.audio(now, AUDIO, 98, 1, 0, &[0, 32, 0, 8, 0, 8, 0xe0, 0xe0]);
    recorder.assert_samples(&[0, 21_333_333], &[21_333_333]);
}

#[test]
fn record_sr_missing_or_unrelated_reports_expire_once_without_more_input() {
    for report in [None, Some((AUDIO, "other")), Some((0x7777, "pair"))] {
        let now = Instant::now();
        let mut recorder = Recorder::new(now, OPUS_SDP);
        recorder.video(now, 90_000);
        let deadline = recorder.engine.poll_timeout().expect("startup deadline");
        assert!(now < deadline && deadline <= now + Duration::from_millis(250));
        let later = now + Duration::from_millis(10);
        recorder.sr(later, 1, VIDEO, 90_000, "pair");
        if let Some((ssrc, cname)) = report {
            recorder.sr(later, 3, ssrc, 0u32.wrapping_sub(1_200), cname);
        }
        recorder.opus(later, 1, 0);
        recorder.opus(later, 2, 960);
        assert_eq!(recorder.engine.poll_timeout(), Some(deadline));
        recorder.expire(deadline - Duration::from_nanos(1));
        recorder.assert_samples(&[], &[]);
        recorder.expire(deadline);
        recorder.assert_samples(&[0, 20_000_000], &[0]);
        assert!(
            recorder
                .engine
                .poll_timeout()
                .is_none_or(|next| next > deadline)
        );
        // A late SR cannot jump the clock or release another copy of the prefix.
        recorder.sr(deadline, 3, AUDIO, 0u32.wrapping_sub(1_200), "pair");
        recorder.opus(deadline, 3, 1_920);
        recorder.assert_samples(&[0, 20_000_000, 40_000_000], &[0]);
    }
}

#[test]
fn record_sr_waits_only_for_tracks_that_completed_setup() {
    let now = Instant::now();
    for tracks in [1, 2] {
        // A second m-line in the SDP does not imply a second SETUP.
        let mut recorder = Recorder::setup(now, OPUS_SDP, tracks);
        recorder.record(now);
        recorder.video(now, 0);
        if tracks == 2 {
            recorder.assert_samples(&[], &[]);
            let deadline = recorder.engine.poll_timeout().unwrap();
            assert!(now < deadline && deadline <= now + Duration::from_millis(250));
            recorder.expire(deadline);
        }
        recorder.assert_samples(&[], &[0]);
    }
}

#[test]
fn record_sr_applies_the_same_phase_to_reordering_watchdog_and_drain() {
    let now = Instant::now();
    let mut recorder = Recorder::setup(now, OPUS_SDP, 2);
    // Control reports may arrive between SETUP and RECORD. Data arriving
    // in that gap cannot become an anchor or enter the eventual recording.
    recorder.sr(now, 1, VIDEO, 90_000, "pair");
    recorder.sr(now, 3, AUDIO, 0u32.wrapping_sub(1_200), "pair");
    recorder.opus(now, 0, 0u32.wrapping_sub(960));
    recorder.record(now);
    recorder.video(now, 90_000);
    recorder.opus(now, 1, 0);
    recorder.opus(now, 3, 1_920);
    recorder.assert_samples(&[25_000_000], &[0]);
    recorder.opus(now, 2, 960);
    recorder.assert_samples(&[25_000_000, 45_000_000, 65_000_000], &[0]);
    recorder.opus(now, 5, 3_840);
    let deadline = recorder.engine.poll_timeout().expect("missing packet");
    assert!(now < deadline && deadline < now + Duration::from_secs(1));
    recorder.expire(deadline);
    recorder.assert_samples(&[25_000_000, 45_000_000, 65_000_000, 105_000_000], &[0]);
    recorder.opus(deadline, 7, 5_760);
    recorder.finish(deadline);
    recorder.assert_samples(
        &[25_000_000, 45_000_000, 65_000_000, 105_000_000, 145_000_000],
        &[0],
    );
}

#[test]
fn record_end_releases_pending_startup_and_gap_once_without_reports() {
    let now = Instant::now();
    let mut recorder = Recorder::new(now, OPUS_SDP);
    recorder.video(now, 90_000);
    recorder.opus(now, 1, 0);
    recorder.opus(now, 3, 1_920);
    recorder.assert_samples(&[], &[]);
    recorder.finish(now);
    recorder.assert_samples(&[0, 40_000_000], &[0]);
}

#[test]
fn record_sr_scopes_identical_ssrc_values_to_their_own_rtp_sessions() {
    let now = Instant::now();
    let mut recorder = Recorder::new(now, OPUS_SDP);
    // Independent SETUP transports are distinct RTP sessions, so the same
    // numeric SSRC can legitimately carry a different clock on each one.
    recorder.video(now, 90_000);
    recorder.audio(now, VIDEO, 111, 1, 48_000, OPUS);
    recorder.sr(now, 1, VIDEO, 90_000, "pair");
    recorder.assert_samples(&[], &[]);
    recorder.sr(now, 3, VIDEO, 48_000 - 1_200, "pair");
    recorder.assert_samples(&[25_000_000], &[0]);
}

#[test]
fn record_sr_telephone_events_cannot_select_the_audio_clock() {
    let now = Instant::now();
    let mut recorder = Recorder::new(now, OPUS_WITH_EVENTS);
    recorder.sr(now, 1, VIDEO, 90_000, "pair");
    recorder.sr(now, 3, AUDIO, 0, "pair");
    recorder.video(now, 90_000);
    // An RFC 4733 event shares the Opus sequence space, but its 8 kHz
    // timestamp does not describe an AU on the negotiated 48 kHz clock.
    recorder.audio(now, AUDIO, 101, 1, 8_000, &[5, 0x8a, 0, 160]);
    recorder.assert_samples(&[], &[]);
    recorder.opus(now, 2, 960);
    recorder.assert_samples(&[20_000_000], &[0]);
    let tones = recorder.frames.iter().filter(|frame| {
        matches!(frame, MediaFrame::Metadata { metadata, .. } if metadata.dtmf.is_some())
    }).count();
    assert_eq!(tones, 1);
}

#[test]
fn record_expired_setup_reports_do_not_consume_the_first_media_sync_window() {
    let now = Instant::now();
    let mut recorder = Recorder::setup(now, OPUS_SDP, 2);
    recorder.sr(now, 1, VIDEO, 90_000, "pair");
    recorder.sr(now, 3, AUDIO, 0u32.wrapping_sub(1_200), "pair");

    // Delayed RECORD, still well inside the RTSP session lease. A stale
    // 25 ms phase must neither be used nor force permanent local fallback.
    let later = now + Duration::from_secs(5);
    recorder.expire(later);
    recorder.record(later);
    recorder.video(later, 90_000);
    recorder.opus(later, 1, 0);
    recorder.assert_samples(&[], &[]);

    recorder.sr_at(later, 1, VIDEO, 90_000, "pair", 15u64 << 32);
    recorder.sr_at(later, 3, AUDIO, 0u32.wrapping_sub(480), "pair", 15u64 << 32);
    recorder.assert_samples(&[10_000_000], &[0]);
}

fn departing_audio() -> Bytes {
    use rtp_formats::rtcp::bye::RtcpByePacket;

    RtcpCompoundPacket::builder()
        .packet(RtcpPacket::SenderReport(
            RtcpSenderReport::builder()
                .ssrc(AUDIO)
                .ntp((10u64 << 32).into())
                .rtp_timestamp(0u32.wrapping_sub(1_200))
                .build(),
        ))
        .packet(RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(AUDIO, "pair".to_owned())
                .unwrap()
                .build()
                .unwrap(),
        ))
        .packet(RtcpPacket::Bye(
            RtcpByePacket::builder().ssrc(AUDIO).build().unwrap(),
        ))
        .build()
        .unwrap()
        .encode_to_bytes()
        .unwrap()
}

#[test]
fn record_ending_a_sampled_source_invalidates_the_entire_uncommitted_mapping() {
    for bye in [false, true] {
        let now = Instant::now();
        let mut r = Recorder::new(now, OPUS_SDP);
        r.video(now, 90_000);
        r.opus(now, 1, 0);
        r.sr(now, 1, VIDEO, 90_000, "pair");
        r.assert_samples(&[], &[]);
        if bye {
            // The final SR, SDES and BYE form one compound. Its otherwise
            // usable report must not commit a phase before processing BYE.
            r.send(now, 3, departing_audio());
        } else {
            r.sr(now, 3, AUDIO, 0, "previous");
            r.sr_at(now, 3, AUDIO, 48_000 - 1_200, "pair", 11u64 << 32);
        }
        r.assert_samples(&[0], &[0]);
        r.opus(now, 2, 960);
        r.finish(now);
        r.assert_samples(&[0, 20_000_000], &[0]);
    }
}

#[test]
fn record_repeated_record_and_replaced_ssrc_preserve_the_committed_track_origin() {
    let now = Instant::now();
    let mut r = Recorder::new(now, OPUS_SDP);
    r.video(now, 90_000);
    r.reject_duplicate_record(now);
    r.opus(now, 1, 0);
    r.sr(now, 1, VIDEO, 90_000, "pair");
    r.sr(now, 3, AUDIO, 0u32.wrapping_sub(1_200), "pair");
    r.opus(now, 2, 960);
    r.assert_samples(&[25_000_000, 45_000_000], &[0]);

    r.send(now, 3, departing_audio());
    r.reject_duplicate_record(now);
    r.audio(now, AUDIO + 1, 111, 25, 5_000, OPUS);
    r.opus(now, 3, 1920); // late, retired source
    r.audio(now, AUDIO + 1, 111, 26, 5_960, OPUS);
    r.finish(now);
    r.assert_samples(&[25_000_000, 45_000_000, 45_000_000, 65_000_000], &[0]);
}

#[test]
fn record_prefix_capacity_releases_all_samples_once_without_waiting_for_the_timer() {
    let now = Instant::now();
    let mut r = Recorder::new(now, OPUS_SDP);
    let max = u16::try_from(
        media_core::delivery::DeliveryPolicy::live()
            .limits()
            .max_frames(),
    )
    .unwrap();
    for i in 0..=max {
        r.opus(now, i + 1, 960 * u32::from(i));
    }
    let expected: Vec<_> = (0..=max).map(|i| u64::from(i) * 20_000_000).collect();
    r.assert_samples(&expected, &[]);
    r.sr(now, 1, VIDEO, 90_000, "pair");
    r.sr(now, 3, AUDIO, 0u32.wrapping_sub(1_200), "pair");
    r.video(now, 90_000);
    r.finish(now);
    r.assert_samples(&expected, &[0]);
}

#[test]
fn rejected_payload_cannot_redirect_a_record_pli_to_an_unaccepted_ssrc() {
    use rtp_formats::rtcp::feedback::RtcpFeedbackPacket;
    let now = Instant::now();
    let mut r = Recorder::new(now, OPUS_SDP);
    r.video(now, 90_000);
    let wrong = RtpTrivialPacket::new(
        RtpHeaderBuilder::new(120u8.try_into().unwrap())
            .marker(true)
            .sequence_number(2)
            .timestamp(93_000)
            .ssrc(VIDEO + 1)
            .build(),
        Bytes::from_static(&[0x10, 0x10, 0]),
    );
    r.send(now, 0, wrong.encode_to_bytes().unwrap());
    r.engine.request_publisher_keyframe(now, 1.0).unwrap();
    let mut buf = BytesMut::from(r.engine.out_buf());
    let Some(RtspMessage::Interleaved(message)) =
        RtspMessageFramed::default().decode(&mut buf).unwrap()
    else {
        panic!("missing RTCP report");
    };
    assert_eq!(message.channel_id, 1);
    let compound = RtcpCompoundPacket::decode_exact(&message.payload()[..]).unwrap();
    let targets: Vec<_> = compound
        .packets()
        .iter()
        .filter_map(|p| match p {
            RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)) => Some(pli.media_ssrc),
            _ => None,
        })
        .collect();
    assert_eq!(targets, [VIDEO]);
}

#[test]
fn record_early_telephone_event_cannot_exhaust_the_first_media_sync_window() {
    let now = Instant::now();
    let mut r = Recorder::new(now, OPUS_WITH_EVENTS);
    r.audio(now, AUDIO, 101, 1, 8_000, &[5, 0x8a, 0, 160]);
    let later = now + Duration::from_millis(310);
    r.expire(later);
    assert_eq!(
        r.frames.iter().filter(|frame| frame.is_metadata()).count(),
        1
    );
    r.sr(later, 1, VIDEO, 90_000, "pair");
    r.sr(later, 3, AUDIO, 0, "pair");
    r.video(later, 90_000);
    r.opus(later, 2, 960);
    r.assert_samples(&[20_000_000], &[0]);
}

#[test]
fn record_simultaneous_access_units_do_not_cross_the_first_gop_boundary() {
    // A common instant 1.011 ms after a simultaneous pair projects to
    // 49 audio ticks and 91 video ticks. The apparent 9,722 ns audio lead
    // would sort the only audio packet before the first replayable GOP.
    // At 1.006 ms the same clocks round in the other direction.
    for audio_ticks in [49, 48] {
        let now = Instant::now();
        let mut r = Recorder::new(now, OPUS_SDP);
        r.video(now, 90_000);
        r.opus(now, 1, 48_000);
        r.sr(now, 1, VIDEO, 90_000 + 91, "pair");
        r.sr(now, 3, AUDIO, 48_000 + audio_ticks, "pair");
        r.assert_samples(&[0], &[0]);
        r.opus(now, 2, 48_960);
        r.assert_samples(&[0, 20_000_000], &[0]);
    }
}

#[test]
fn record_simultaneous_first_aus_after_a_same_rate_tone_stay_in_one_gop() {
    let sdp = OPUS_WITH_EVENTS.replace("telephone-event/8000", "telephone-event/48000");
    for (audio_ticks, video_ticks) in [(49, 91), (48, 91), (0, 0)] {
        let now = Instant::now();
        let mut r = Recorder::new(now, &sdp);
        // An earlier 20 ms event sets the local audio origin. The two
        // primary AUs are simultaneous, even though only video starts at zero.
        r.audio(now, AUDIO, 101, 1, 47_040, &[5, 0x8a, 3, 192]);
        r.opus(now, 2, 48_000);
        r.video(now, 90_000);
        r.sr(now, 1, VIDEO, 90_000 + video_ticks, "pair");
        r.sr(now, 3, AUDIO, 48_000 + audio_ticks, "pair");
        r.opus(now, 3, 48_960);
        r.assert_samples(&[20_000_000, 40_000_000], &[20_000_000]);
        assert!(r.frames.iter().any(|frame| matches!(frame,
            MediaFrame::Metadata { metadata, timestamp_nano: 0 } if metadata.dtmf.is_some()
        )));
        assert!(
            r.frames
                .iter()
                .find(|f| matches!(f, MediaFrame::Audio { .. } | MediaFrame::Video { .. }))
                .unwrap()
                .is_video_key_frame()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn record_tone_then_simultaneous_aus_replay_once_before_the_next_live_opus() {
    use stream_center::{
        events::{PublishRequest, SubscribeRequest},
        stream_center::StreamCenter,
        stream_source::{PlayProtocol, PublishProtocol},
    };
    use stream_types::StreamIdentifier;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let task = tokio::spawn(async move { center.run_until(shutdown.cancelled()).await });
    let id = StreamIdentifier::new("live".into(), "pair".into()).unwrap();
    let publisher = handle
        .publish(PublishRequest::new(PublishProtocol::RTSP, id.clone()))
        .await
        .unwrap();
    let request = || SubscribeRequest::current(PlayProtocol::RTSP, id.clone(), Default::default());
    let mut live = handle.subscribe(request()).await.unwrap();

    let now = Instant::now();
    let sdp = OPUS_WITH_EVENTS.replace("telephone-event/8000", "telephone-event/48000");
    let mut r = Recorder::new(now, &sdp);
    r.audio(now, AUDIO, 101, 1, 47_040, &[5, 0x8a, 3, 192]);
    r.opus(now, 2, 48_000);
    r.video(now, 90_000);
    r.sr(now, 1, VIDEO, 90_091, "pair");
    r.sr(now, 3, AUDIO, 48_049, "pair");
    let through = r.frames.len() as u64;
    for frame in r.frames.drain(..) {
        publisher.send(frame).await.unwrap();
    }
    let mut first = Vec::new();
    for _ in 0..through {
        let frame = timeout(Duration::from_secs(2), live.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }) {
            first.push((frame.is_video_key_frame(), frame.get_decode_timestamp_ns()));
        }
    }
    assert_eq!(first, [(true, 20_000_000), (false, 20_000_000)]);
    assert_eq!(live.delivery_stats().last_sequence, through);

    let mut late = handle.subscribe(request()).await.unwrap();
    assert_eq!(late.delivery_stats().last_sequence, through);
    r.opus(now, 3, 48_960);
    r.assert_samples(&[40_000_000], &[]);
    publisher.send(r.frames.pop().unwrap()).await.unwrap();
    let next = timeout(Duration::from_secs(2), live.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(next.is_audio());
    assert_eq!(next.get_decode_timestamp_ns(), 40_000_000);
    assert_eq!(live.delivery_stats().last_sequence, through + 1);
    let stats = late.delivery_stats();
    assert_eq!((stats.last_sequence, stats.live_frames), (through + 1, 1));
    let samples: Vec<_> = (0..late.len())
        .map(|_| late.try_recv().unwrap().unwrap())
        .filter(|frame| matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }))
        .map(|frame| (frame.is_video_key_frame(), frame.get_decode_timestamp_ns()))
        .collect();
    assert_eq!(
        samples,
        [(true, 20_000_000), (false, 20_000_000), (false, 40_000_000)]
    );
    assert!(live.is_empty() && late.is_empty());
    late.close().await.unwrap();
    live.close().await.unwrap();
    publisher.close().await.unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[test]
fn record_same_rate_tone_preserves_one_whole_tick_of_real_au_lead() {
    let sdp = OPUS_WITH_EVENTS.replace("telephone-event/8000", "telephone-event/48000");
    for (ticks, video_ns) in [(49, 20_020_833), (47, 19_979_166)] {
        let now = Instant::now();
        let mut r = Recorder::new(now, &sdp);
        r.audio(now, AUDIO, 101, 1, 47_040, &[5, 0x8a, 3, 192]);
        r.opus(now, 2, 48_000);
        r.video(now, 90_000);
        r.sr(now, 3, AUDIO, 48_000 + ticks, "pair");
        r.sr(now, 1, VIDEO, 90_000 + 90, "pair");
        r.assert_samples(&[20_000_000], &[video_ns]);
    }
}

#[test]
fn record_distinguishable_phase_survives_either_side_of_the_rounding_interval() {
    // One whole audio tick is larger than the sum of both half ticks.
    for (ticks, audio_ns, video_ns) in [(49, 0, 20_833), (47, 20_834, 0)] {
        let now = Instant::now();
        let mut r = Recorder::new(now, OPUS_SDP);
        r.opus(now, 1, 48_000);
        r.video(now, 90_000);
        r.sr(now, 3, AUDIO, 48_000 + ticks, "pair");
        r.sr(now, 1, VIDEO, 90_000 + 90, "pair");
        r.assert_samples(&[audio_ns], &[video_ns]);
    }
}

#[test]
fn record_simultaneous_audio_arriving_first_stays_in_the_replayable_gop() {
    let now = Instant::now();
    let mut r = Recorder::new(now, OPUS_SDP);
    r.opus(now, 1, 48_000);
    r.opus(now, 2, 48_960);
    r.video(now, 90_000);
    r.sr(now, 1, VIDEO, 90_000, "pair");
    r.sr(now, 3, AUDIO, 48_000, "pair");
    r.opus(now, 3, 49_920);
    r.assert_samples(&[0, 20_000_000, 40_000_000], &[0]);
    // The mix queue uses arrival order to break a DTS tie. A keyframe
    // creates a new GOP, so an earlier audio entry would not be replayed.
    assert!(
        r.frames
            .iter()
            .find(|f| !f.is_sequence_header())
            .unwrap()
            .is_video_key_frame()
    );
}
