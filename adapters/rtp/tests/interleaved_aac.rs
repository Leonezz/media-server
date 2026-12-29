use std::time::{Duration, Instant};

use media_core::MediaFrame;
use rtp_adapter::{
    RtpIngestOutput, RtpIngestTrackEngine, errors::RtpAdapterResult, sdp::RtpTrackSpec,
};
use rtp_formats::{
    codec::mpeg4_generic::errors::RtpMpeg4Error, errors::RtpError, packet::RtpTrivialPacket,
};
use sdp_formats::session::{SDPMediaType, Sdp};
use wire_codec::WireDecode;
use yams_diagnostics::find_source;

const INTERLEAVED: &str = "constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=4";

fn offer(config: &str, params: &str) -> RtpAdapterResult<RtpTrackSpec> {
    offer_with_layout(
        config,
        "mode=AAC-hbr;sizeLength=13;indexLength=3;indexDeltaLength=3",
        params,
    )
}

fn offer_with_layout(config: &str, layout: &str, params: &str) -> RtpAdapterResult<RtpTrackSpec> {
    let separator = if params.is_empty() { "" } else { ";" };
    let sdp = Sdp::parse(&format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
         m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 mpeg4-generic/48000/2\r\n\
         a=fmtp:98 streamtype=5;profile-level-id=1;{layout};config={config}{separator}{params}\r\n"
    ))
    .unwrap();
    Ok(RtpTrackSpec::select(&sdp.media_description[0])?.unwrap())
}

fn receiver(params: &str) -> RtpIngestTrackEngine {
    configured_receiver("1194", params)
}

fn configured_receiver(config: &str, params: &str) -> RtpIngestTrackEngine {
    ingest_spec(offer(config, params).unwrap())
}

fn ingest_spec(spec: RtpTrackSpec) -> RtpIngestTrackEngine {
    RtpIngestTrackEngine::from_sdp(
        SDPMediaType::Audio,
        &spec.map,
        spec.fmtp.as_ref(),
        64,
        Duration::from_millis(100),
    )
    .unwrap()
}

fn rtp(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> RtpTrivialPacket {
    let mut raw = vec![0x80, (u8::from(marker) << 7) | 98];
    raw.extend_from_slice(&seq.to_be_bytes());
    raw.extend_from_slice(&ts.to_be_bytes());
    raw.extend_from_slice(&123u32.to_be_bytes());
    raw.extend_from_slice(payload);
    RtpTrivialPacket::decode_exact(&raw[..]).unwrap()
}

fn column(seq: u16, ts: u32, n: u8) -> RtpTrivialPacket {
    // Five one-byte AUs, 13-bit size, first index 0, then four deltas of 1.
    rtp(
        seq,
        ts,
        true,
        &[
            0,
            80,
            0,
            8,
            0,
            9,
            0,
            9,
            0,
            9,
            0,
            9,
            n,
            n + 2,
            n + 4,
            n + 6,
            n + 8,
        ],
    )
}

fn audio(output: RtpIngestOutput) -> Vec<(u8, u32, u32, u64)> {
    assert!(
        output.rejected_packets.is_empty(),
        "{:?}",
        output.rejected_packets
    );
    assert!(output.rejected_units.is_empty());
    output
        .frames
        .into_iter()
        .filter_map(|item| match item.frame {
            MediaFrame::Audio {
                frame_info,
                payload,
            } => Some((
                payload[0],
                item.rtp_timestamp.unwrap(),
                item.packet_timestamp.unwrap(),
                frame_info.timestamp_nano,
            )),
            MediaFrame::AudioConfig { .. } => None,
            _ => panic!("expected AAC"),
        })
        .collect()
}

#[test]
fn usac_without_speaker_mapping_fails_before_rtp_audio_format_conversion() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::AudioConfig;
    use rtp_adapter::sdp::RtpMediaParameters;

    let asc = AudioSpecificConfig::parse(&[0xf9, 0x46, 0x03, 0x20, 0, 0]).unwrap();
    assert_eq!(asc.output_channels(), None);
    let error = RtpMediaParameters::from_audio_config(&AudioConfig::from(asc)).unwrap_err();
    assert!(
        matches!(
            find_source::<RtpMpeg4Error>(&error),
            Some(RtpMpeg4Error::IncompatibleFmtp { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn usac_configuration_never_selects_an_aac_packetizer() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::AudioConfig;
    use rtp_adapter::sdp::RtpMediaParameters;

    let config = "F94643221CC058520020009F704698B800";
    let bytes = [
        0xf9, 0x46, 0x43, 0x22, 0x1c, 0xc0, 0x58, 0x52, 0, 0x20, 0, 0x9f, 0x70, 0x46, 0x98, 0xb8, 0,
    ];
    let audio = AudioConfig::from(AudioSpecificConfig::parse(&bytes).unwrap());
    let format = audio.audio_format().unwrap();
    assert_eq!(format.sample_rate.as_hz(), 48_000);
    assert_eq!(format.channels.count(), 2);
    let low_rate = "mode=AAC-lbr;sizeLength=6;indexLength=2;indexDeltaLength=2";
    // Each SDP must work with an AAC-LC configuration under the same clock.
    offer("1190", "").unwrap();
    offer("1190", "constantDuration=1024").unwrap();
    offer_with_layout("1190", low_rate, "constantDuration=1024").unwrap();
    for error in [
        offer(config, "").unwrap_err(),
        offer(config, "constantDuration=1024").unwrap_err(),
        offer_with_layout(config, low_rate, "constantDuration=1024").unwrap_err(),
        RtpMediaParameters::from_audio_config(&audio).unwrap_err(),
    ] {
        assert!(
            matches!(
                find_source::<RtpMpeg4Error>(&error),
                Some(RtpMpeg4Error::IncompatibleFmtp { .. })
            ),
            "{error:?}"
        );
    }
}

#[test]
fn a_matching_celp_mode_cannot_bind_an_aac_track() {
    use codec_aac::mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, audio_object_type::AudioObjectType,
    };
    use rtp_formats::codec::mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp;
    const LAYOUT: &str = "mode=CELP-vbr;sizeLength=6;indexLength=2;indexDeltaLength=2";
    let params = format!("{LAYOUT};config=419000;constantDuration=480")
        .parse::<RtpMpeg4Fmtp>()
        .unwrap();
    assert_eq!(
        AudioSpecificConfig::try_from(&params)
            .unwrap()
            .audio_object_type,
        AudioObjectType::CELP
    );
    assert!(offer_with_layout("419000", LAYOUT, "constantDuration=480").is_err());
    let mismatch = offer_with_layout("1190", LAYOUT, "constantDuration=480").unwrap_err();
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&mismatch),
        Some(RtpMpeg4Error::IncompatibleFmtp { .. })
    ));
}

#[test]
fn interleaved_columns_use_media_time_across_packets_and_wraps() {
    let now = Instant::now();
    for (start, base) in [(100u16, 0u32), (u16::MAX - 1, u32::MAX - 4_799)] {
        let mut ingest = receiver(INTERLEAVED);
        let mut got = Vec::new();
        for (i, n) in [0u8, 1, 10, 11].into_iter().enumerate() {
            let packet = column(
                start.wrapping_add(i as u16),
                base.wrapping_add(u32::from(n) * 960),
                n,
            );
            got.extend(audio(ingest.push_rtp(now, packet).unwrap()));
        }
        let expected: Vec<_> = (0u8..20)
            .map(|n| {
                (
                    n,
                    base.wrapping_add(u32::from(n) * 960),
                    base.wrapping_add(u32::from(n / 10 * 10 + n % 2) * 960),
                    u64::from(n) * 20_000_000,
                )
            })
            .collect();
        assert_eq!(got, expected);
    }
}

fn ids(out: RtpIngestOutput) -> Vec<u8> {
    audio(out).into_iter().map(|frame| frame.0).collect()
}

#[test]
fn interleaving_uses_negotiated_duration_for_lc_ld_eld_and_sbr() {
    for (config, step) in [
        ("1190", 1024u32),
        ("1194", 960),
        ("b99100", 512),
        ("f8e65000", 480),
        ("2b118800", 2048),
    ] {
        let mut ingest = configured_receiver(
            config,
            &format!("constantDuration={step};maxDisplacement={}", 7 * step,),
        );
        let now = Instant::now();
        let mut frames = audio(ingest.push_rtp(now, column(1, 0, 0)).unwrap());
        frames.extend(audio(ingest.push_rtp(now, column(2, step, 1)).unwrap()));
        assert_eq!(frames.len(), 10);
        for (index, (id, ts, _, pts)) in frames.into_iter().enumerate() {
            assert_eq!(usize::from(id), index);
            assert_eq!(ts, index as u32 * step);
            assert_eq!(pts, u64::from(ts) * 1_000_000_000 / 48_000);
        }
    }
}

#[test]
fn the_startup_window_does_not_charge_consecutive_audio_as_early_bytes() {
    let mut ingest = receiver(INTERLEAVED);
    let packet = rtp(
        100,
        0,
        true,
        &[0, 80, 0, 8, 0, 8, 0, 8, 0, 8, 0, 8, 0, 1, 2, 3, 4],
    );
    assert_eq!(
        ids(ingest.push_rtp(Instant::now(), packet).unwrap()),
        [0, 1, 2, 3, 4]
    );
    assert!(ingest.finish().frames.is_empty());
}

#[test]
fn low_bit_rate_mode_reads_six_bit_sizes_and_two_bit_deltas() {
    let now = Instant::now();
    let mut ingest = ingest_spec(
        offer_with_layout(
            "1194",
            "mode=AAC-lbr;sizeLength=6;indexLength=2;indexDeltaLength=2",
            "constantDuration=960;maxDisplacement=960;de-interleaveBufferSize=1",
        )
        .unwrap(),
    );
    assert_eq!(
        ids(ingest
            .push_rtp(now, rtp(1, 0, true, &[0, 16, 4, 5, 0, 2]))
            .unwrap()),
        [0]
    );
    assert_eq!(
        ids(ingest
            .push_rtp(now, rtp(2, 960, true, &[0, 16, 4, 5, 1, 3]))
            .unwrap()),
        [1, 2, 3]
    );
}

#[test]
fn repeated_packets_and_aus_do_not_replace_pending_or_delivered_audio() {
    let mut ingest = receiver(INTERLEAVED);
    let now = Instant::now();
    let mut got = Vec::new();
    for (seq, n) in [
        (100, 0u8),
        (100, 0),
        (102, 1),
        (101, 0),
        (103, 1),
        (104, 10),
        (105, 11),
    ] {
        got.extend(ids(ingest
            .push_rtp(now, column(seq, u32::from(n) * 960, n))
            .unwrap()));
    }
    assert_eq!(got, (0..20).collect::<Vec<_>>());
    assert!(ingest.poll_timeout().is_none());
    assert!(ingest.finish().frames.is_empty());
}

#[test]
fn loss_advances_on_the_rtp_watchdog_and_media_displacement() {
    let mut ingest = receiver(INTERLEAVED);
    let now = Instant::now();
    let mut got = audio(ingest.push_rtp(now, column(100, 0, 0)).unwrap());
    assert_eq!(got.len(), 1);
    for (seq, n) in [(102, 10u8), (103, 11)] {
        assert!(
            audio(
                ingest
                    .push_rtp(now, column(seq, u32::from(n) * 960, n))
                    .unwrap()
            )
            .is_empty()
        );
    }
    let deadline = now + Duration::from_millis(100);
    assert_eq!(ingest.poll_timeout(), Some(deadline));
    got.extend(audio(ingest.poll_watchdog(deadline).unwrap()));
    assert_eq!(
        got.iter().map(|frame| frame.0).collect::<Vec<_>>(),
        [0, 2, 4, 6, 8, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]
    );
    for (id, _, _, pts) in got {
        assert_eq!(pts, u64::from(id) * 20_000_000);
    }
    assert!(ingest.poll_timeout().is_none());
}

#[test]
fn a_lost_packet_does_not_turn_the_negotiated_early_window_into_more_loss() {
    // Only AU 4 is early, so the signalled window is exactly large enough.
    // Use the variable sizes of eight consecutive 48 kHz AAC-LC samples.
    let sizes = [757u16, 657, 621, 325, 727, 733, 749, 724];
    let now = Instant::now();
    for lost in [false, true] {
        for eof in [false, true] {
            let mut ingest = configured_receiver(
                "1190",
                "constantDuration=1024;maxDisplacement=3072;de-interleaveBufferSize=727",
            );
            let mut got = Vec::new();
            for (seq, id) in [0u8, 4, 1, 2, 3, 5, 6, 7].into_iter().enumerate() {
                if lost && id == 1 {
                    continue;
                }
                let size = sizes[usize::from(id)];
                let mut payload = vec![0, 16];
                payload.extend_from_slice(&(size << 3).to_be_bytes());
                payload.resize(4 + usize::from(size), id);
                let packet = rtp(100 + seq as u16, u32::from(id) * 1024, true, &payload);
                got.extend(audio(ingest.push_rtp(now, packet).unwrap()));
            }
            if !eof {
                got.extend(audio(
                    ingest
                        .poll_watchdog(now + Duration::from_millis(100))
                        .unwrap(),
                ));
            }
            got.extend(audio(ingest.finish()));
            let expected: Vec<_> = (0u8..8).filter(|&id| !lost || id != 1).collect();
            assert_eq!(got.iter().map(|f| f.0).collect::<Vec<_>>(), expected);
            for (id, ts, packet_ts, pts) in got {
                assert_eq!(ts, u32::from(id) * 1024);
                assert_eq!(packet_ts, ts);
                assert_eq!(pts, u64::from(ts) * 1_000_000_000 / 48_000);
            }
        }
    }
}

#[test]
fn joining_after_an_early_packet_does_not_discard_the_rest_of_the_stream() {
    // Sixteen 48 kHz AAC-LC sample sizes. Only AU 4 is early. When
    // reception starts at AU 0, all observed sequence numbers are contiguous.
    let sizes = [
        259u16, 109, 176, 137, 122, 135, 147, 144, 152, 164, 179, 180, 182, 203, 198, 202,
    ];
    let now = Instant::now();
    for join_late in [false, true] {
        let mut ingest = configured_receiver(
            "1190",
            "constantDuration=1024;maxDisplacement=4096;de-interleaveBufferSize=122",
        );
        let mut got = Vec::new();
        let order = [4u8, 0, 1, 2, 3].into_iter().chain(5..16);
        for (seq, id) in order.enumerate().skip(usize::from(join_late)) {
            let size = sizes[usize::from(id)];
            let mut payload = vec![0, 16];
            payload.extend_from_slice(&(size << 3).to_be_bytes());
            payload.resize(4 + usize::from(size), id);
            let ts = (u32::MAX - 2047).wrapping_add(u32::from(id) * 1024);
            let packet = rtp(100 + seq as u16, ts, true, &payload);
            got.extend(ids(ingest.push_rtp(now, packet).unwrap()));
        }
        assert_eq!(
            got,
            (0..16)
                .filter(|&id| !join_late || id != 4)
                .collect::<Vec<_>>()
        );
        assert!(ids(ingest.finish()).is_empty());
    }
}

#[test]
fn the_first_aggregate_can_follow_an_unobserved_early_au() {
    // RFC 3640 §3.2.3.3 counts only AUs sent ahead of a later packet.
    // After [1], [0,2,4,6,8], only 4,6,8 must wait for [3,5,7]. A receiver
    // joining at the second packet cannot assume that 1 is still coming.
    let now = Instant::now();
    for join_late in [false, true] {
        let mut ingest =
            receiver("constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=3");
        let mut got = Vec::new();
        if !join_late {
            let first = rtp(99, 960, true, &[0, 16, 0, 8, 1]);
            assert!(ids(ingest.push_rtp(now, first).unwrap()).is_empty());
        }
        got.extend(ids(ingest.push_rtp(now, column(100, 0, 0)).unwrap()));
        let tail = rtp(101, 3 * 960, true, &[0, 48, 0, 8, 0, 9, 0, 9, 3, 5, 7]);
        got.extend(ids(ingest.push_rtp(now, tail).unwrap()));
        assert_eq!(
            got,
            (0..9)
                .filter(|&id| !join_late || id != 1)
                .collect::<Vec<_>>()
        );
        assert!(ids(ingest.finish()).is_empty());
    }
}

#[test]
fn a_damaged_packet_or_unfinished_fragment_cannot_cost_more_complete_aus() {
    let now = Instant::now();
    for (marker, broken) in [
        (true, &[0, 16, 0][..]),           // short AU header
        (true, &[0, 16, 0, 24, 9, 9][..]), // short final fragment
        (false, &[0, 16, 0, 24, 9][..]),   // following packet starts a different AU
    ] {
        let mut ingest =
            receiver("constantDuration=960;maxDisplacement=2880;de-interleaveBufferSize=1");
        let mut got = Vec::new();
        // Start beyond the join window. AU 12 occupies the entire early
        // buffer while the damaged AU 9 and its successors arrive.
        for (i, id) in (0u8..9).chain([12, 9, 10, 11, 13, 14, 15]).enumerate() {
            let seq = 100 + i as u16;
            let ts = u32::from(id) * 960;
            if id == 9 {
                // A malformed header cannot advance the media clock, even
                // if the rejected packet advertises a distant timestamp.
                let timestamp = if broken.len() == 3 { 1 << 30 } else { ts };
                let out = ingest
                    .push_rtp(now, rtp(seq, timestamp, marker, broken))
                    .unwrap();
                assert!(out.frames.is_empty());
                if marker {
                    let [(rejected, err)] = out.rejected_packets.as_slice() else {
                        panic!("expected one rejection: {out:?}");
                    };
                    assert_eq!(*rejected, seq);
                    match find_source::<RtpMpeg4Error>(err) {
                        Some(RtpMpeg4Error::Wire(_)) if broken.len() == 3 => {}
                        Some(RtpMpeg4Error::InvalidFragment) if broken.len() == 6 => {}
                        other => panic!("unexpected error: {other:?}"),
                    }
                } else {
                    assert!(out.rejected_packets.is_empty());
                }
                continue;
            }
            let packet = rtp(seq, ts, true, &[0, 16, 0, 8, id]);
            got.extend(ids(ingest.push_rtp(now, packet).unwrap()));
        }
        assert_eq!(got, (0..16).filter(|&id| id != 9).collect::<Vec<_>>());
        let mut pending = Vec::new();
        ingest.visit_pending_packet_timestamps(|ts| pending.push(ts));
        assert!(pending.is_empty());
        assert!(ids(ingest.finish()).is_empty());
    }
}

#[test]
fn the_transport_batch_size_does_not_change_aggregate_delivery() {
    // A mono AAC-LC silence AU. Even a 200-AU packet fits in 1214 bytes.
    let packet = |seq: u16| {
        let (first, n) = if seq == 0 {
            (0, 1u16)
        } else {
            (1 + (u32::from(seq) - 1) * 200, 200)
        };
        let mut payload = (16 * n).to_be_bytes().to_vec();
        payload.extend_from_slice(&[0, 32].repeat(usize::from(n)));
        payload.extend_from_slice(&[1, 0x18, 0x20, 7].repeat(usize::from(n)));
        rtp(seq, first * 1024, true, &payload)
    };
    let now = Instant::now();
    for window in ["", ";maxDisplacement=1024;de-interleaveBufferSize=8"] {
        let sdp = Sdp::parse(&format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
             m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 mpeg4-generic/44100/1\r\n\
             a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1208;\
             sizeLength=13;indexLength=3;indexDeltaLength=3;constantDuration=1024{window}\r\n"
        ))
        .unwrap();
        for reordered in [false, true] {
            let mut ingest = ingest_spec(
                RtpTrackSpec::select(&sdp.media_description[0])
                    .unwrap()
                    .unwrap(),
            );
            let mut order: Vec<_> = (1..=42).collect();
            if reordered {
                order.rotate_left(1);
            }
            let mut got = audio(ingest.push_rtp(now, packet(0)).unwrap());
            for seq in order {
                got.extend(audio(ingest.push_rtp(now, packet(seq)).unwrap()));
            }
            if reordered {
                assert_eq!(ingest.poll_timeout(), Some(now));
                assert_eq!(got.len(), 8201);
                let mut pending = Vec::new();
                ingest.visit_pending_packet_timestamps(|ts| pending.push(ts));
                assert_eq!(pending, [8201 * 1024]);
                got.extend(audio(ingest.poll_watchdog(now).unwrap()));
            }
            assert!(ingest.poll_timeout().is_none());
            got.extend(audio(ingest.finish()));
            assert_eq!(got.len(), 8401);
            for (i, (_, ts, _, _)) in got.into_iter().enumerate() {
                assert_eq!(ts, i as u32 * 1024);
            }
        }

        // A permanent hole can also leave the entire aggregate burst for
        // EOF. The first finish must not flush the codec ahead of its tail.
        let mut ingest = ingest_spec(
            RtpTrackSpec::select(&sdp.media_description[0])
                .unwrap()
                .unwrap(),
        );
        let mut got = audio(ingest.push_rtp(now, packet(0)).unwrap());
        for seq in 2..=43 {
            assert!(audio(ingest.push_rtp(now, packet(seq)).unwrap()).is_empty());
        }
        let first = ingest.finish();
        assert!(first.more);
        got.extend(audio(first));
        let tail = ingest.finish();
        assert!(!tail.more);
        got.extend(audio(tail));
        assert_eq!(got.len(), 8401);
        for (n, (_, ts, _, _)) in [0].into_iter().chain(201..=8600).zip(got) {
            assert_eq!(ts, n * 1024);
        }
        assert!(ingest.finish().frames.is_empty());
    }
}

#[test]
fn a_full_early_window_can_release_before_the_next_ordered_packet() {
    let mut ingest =
        receiver("constantDuration=960;maxDisplacement=7864320;de-interleaveBufferSize=8192");
    let now = Instant::now();
    let mut got = Vec::new();
    let mut send = |seq: u16, first: u32, n: u16| {
        let mut payload = (16 * n).to_be_bytes().to_vec();
        payload.extend_from_slice(&[0, 8].repeat(usize::from(n)));
        payload.extend((first..first + u32::from(n)).map(|i| i as u8));
        got.extend(audio(
            ingest
                .push_rtp(now, rtp(seq, first * 960, true, &payload))
                .unwrap(),
        ));
    };
    send(0, 0, 1);
    for i in 0..=20u16 {
        send(
            i + 1,
            2 + u32::from(i) * 400,
            if i == 20 { 192 } else { 400 },
        );
    }
    // The transport releases both together. AU 1 unlocks all 8192 early AUs.
    send(23, 8194, 1);
    send(22, 1, 1);
    assert_eq!(ingest.poll_timeout(), Some(now));
    got.extend(audio(ingest.finish()));
    assert_eq!(got.len(), 8195);
    for (i, (id, ts, _, _)) in got.into_iter().enumerate() {
        assert_eq!(id, i as u8);
        assert_eq!(ts, i as u32 * 960);
    }
}

#[test]
fn an_old_loss_cannot_mask_a_later_window_overrun() {
    let mut ingest =
        receiver("constantDuration=960;maxDisplacement=2880;de-interleaveBufferSize=1");
    let now = Instant::now();
    let packet = |seq, id: u8| rtp(seq, u32::from(id) * 960, true, &[0, 16, 0, 8, id]);
    let mut got = Vec::new();
    for (seq, id) in [(0, 0), (1, 4), (3, 2), (4, 3), (5, 5), (6, 6)] {
        got.extend(ids(ingest.push_rtp(now, packet(seq, id)).unwrap()));
    }
    got.extend(ids(ingest.mark_abandoned(now, &[2]).unwrap()));
    assert_eq!(got, [0, 2, 3, 4, 5, 6]);
    let mut continuous =
        receiver("constantDuration=960;maxDisplacement=2880;de-interleaveBufferSize=1");
    let prefix = (0..=6)
        .flat_map(|i| ids(continuous.push_rtp(now, packet(i, i as u8)).unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(prefix, [0, 1, 2, 3, 4, 5, 6]);
    // Both the initial join window and the explicit loss above have
    // expired. Rejecting the first overrun must not excuse the next one.
    for mut receiver in [ingest, continuous] {
        assert!(ids(receiver.push_rtp(now, packet(7, 8)).unwrap()).is_empty());
        for (seq, id) in [(8, 9), (9, 10)] {
            let out = receiver.push_rtp(now, packet(seq, id)).unwrap();
            assert!(out.frames.is_empty());
            assert!(matches!(
                find_source::<RtpMpeg4Error>(&out.rejected_packets[0].1),
                Some(RtpMpeg4Error::RtpError(RtpError::ReorderCapacity))
            ));
        }
        assert_eq!(ids(receiver.push_rtp(now, packet(10, 7)).unwrap()), [7, 8]);
        assert!(ids(receiver.finish()).is_empty());
    }
}

#[test]
fn eof_releases_complete_aus_behind_both_transport_and_media_gaps_once() {
    let mut ingest = receiver(INTERLEAVED);
    let now = Instant::now();
    assert_eq!(ids(ingest.push_rtp(now, column(100, 0, 0)).unwrap()), [0]);
    assert!(ids(ingest.push_rtp(now, column(102, 9600, 10)).unwrap()).is_empty());
    assert_eq!(ids(ingest.finish()), [2, 4, 6, 8, 10, 12, 14, 16, 18]);
    assert!(ingest.poll_timeout().is_none());
    assert!(ingest.finish().frames.is_empty());
}

#[test]
fn fragmented_aus_are_reassembled_before_deinterleaving_and_truncated_tails_are_discarded() {
    let mut ingest = receiver(INTERLEAVED);
    let now = Instant::now();
    for pkt in [
        rtp(u16::MAX, 960, false, &[0, 16, 0, 24, 1]),
        rtp(0, 960, true, &[0, 16, 0, 24, 2, 3]),
        rtp(1, 0, true, &[0, 16, 0, 8, 0]),
        rtp(2, 1920, false, &[0, 16, 0, 24, 4]),
    ] {
        assert!(ids(ingest.push_rtp(now, pkt).unwrap()).is_empty());
    }
    let out = ingest.finish();
    let bytes = out
        .frames
        .iter()
        .filter_map(|item| match &item.frame {
            MediaFrame::Audio { payload, .. } => Some(payload.as_ref()),
            _ => None,
        })
        .collect::<Vec<&[u8]>>();
    assert_eq!(bytes, [&[0][..], &[1, 2, 3][..]]);
    assert_eq!(ids(out), [0, 1]);
}

#[test]
fn fragment_loss_cannot_splice_unrelated_units_or_leave_an_undrainable_gap() {
    let mut ingest = receiver(INTERLEAVED);
    let now = Instant::now();
    for pkt in [
        rtp(100, 0, false, &[0, 16, 0, 24, 1]),
        rtp(102, 0, true, &[0, 16, 0, 24, 3]),
        rtp(103, 960, true, &[0, 16, 0, 8, 42]),
    ] {
        assert!(ids(ingest.push_rtp(now, pkt).unwrap()).is_empty());
    }
    let out = ingest.mark_abandoned(now, &[101]).unwrap();
    assert!(out.frames.is_empty());
    assert_eq!(out.rejected_packets[0].0, 102);
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&out.rejected_packets[0].1),
        Some(RtpMpeg4Error::InvalidFragment)
    ));
    assert_eq!(ids(ingest.finish()), [42]);
}

#[test]
fn negotiation_rejects_unsupported_windows_and_layouts() {
    let wrong_layout = offer_with_layout(
        "1194",
        "mode=AAC-hbr;sizeLength=13;indexLength=2;indexDeltaLength=3",
        INTERLEAVED,
    )
    .unwrap_err();
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&wrong_layout),
        Some(RtpMpeg4Error::IncompatibleFmtp { .. })
    ));
    for params in [
        "maxDisplacement=6720",
        "constantDuration=960;maxDisplacement=1",
        "constantDuration=960;de-interleaveBufferSize=4096",
        "constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=0",
        "constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=8388609",
        "constantDuration=960;maxDisplacement=7865280;de-interleaveBufferSize=4096",
        "constantDuration=960;maxDisplacement=6720;CTSDeltaLength=2",
        "constantDuration=4294967295;maxDisplacement=4294967295",
    ] {
        let error = offer("1194", params).unwrap_err();
        assert!(
            matches!(
                find_source::<RtpMpeg4Error>(&error),
                Some(RtpMpeg4Error::IncompatibleFmtp { .. })
            ),
            "{params}: {error:?}"
        );
    }
}

#[test]
fn a_rejected_packet_cannot_commit_a_partial_prefix_or_move_the_clock() {
    let now = Instant::now();
    let mut ingest =
        receiver("constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=3");
    // Beyond the join window AU 10 cannot have been sent before reception.
    // Admitting 9 would require retaining four early AUs on a three-byte budget.
    let mut prefix = Vec::new();
    for id in 0u8..9 {
        let packet = rtp(
            91 + u16::from(id),
            u32::from(id) * 960,
            true,
            &[0, 16, 0, 8, id],
        );
        prefix.extend(ids(ingest.push_rtp(now, packet).unwrap()));
    }
    assert_eq!(prefix, (0..9).collect::<Vec<_>>());
    let ts = 9 * 960;
    let out = ingest.push_rtp(now, column(100, ts, 9)).unwrap();
    assert!(out.frames.is_empty());
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&out.rejected_packets[0].1),
        Some(RtpMpeg4Error::RtpError(RtpError::ReorderCapacity))
    ));
    let retry = rtp(101, ts, true, &[0, 16, 0, 8, 42]);
    assert_eq!(
        audio(ingest.push_rtp(now, retry).unwrap()),
        [(42, ts, ts, 180_000_000)]
    );
    assert!(ids(ingest.finish()).is_empty());

    let mut interleaved = receiver(INTERLEAVED);
    let out = interleaved
        .push_rtp(now, rtp(100, 0, true, &[0, 16, 0, 9, 42]))
        .unwrap();
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&out.rejected_packets[0].1),
        Some(RtpMpeg4Error::IncompatibleFmtp { .. })
    ));
    assert!(interleaved.finish().frames.is_empty());

    let mut ordinary = receiver("constantDuration=960");
    let out = ordinary.push_rtp(now, column(100, 0, 0)).unwrap();
    assert!(out.frames.is_empty());
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&out.rejected_packets[0].1),
        Some(RtpMpeg4Error::IncompatibleFmtp { .. })
    ));
    assert_eq!(
        ids(ordinary
            .push_rtp(now, rtp(101, 0, true, &[0, 32, 0, 8, 0, 8, 7, 8]))
            .unwrap()),
        [7, 8]
    );
}
