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
    let sdp = Sdp::parse(&format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
         m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 mpeg4-generic/48000/2\r\n\
         a=fmtp:98 streamtype=5;profile-level-id=1;{layout};config={config};{params}\r\n"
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
    let out = ingest.push_rtp(now, column(100, 0, 0)).unwrap();
    assert!(out.frames.is_empty());
    assert!(matches!(
        find_source::<RtpMpeg4Error>(&out.rejected_packets[0].1),
        Some(RtpMpeg4Error::RtpError(RtpError::ReorderCapacity))
    ));
    assert!(
        ids(ingest
            .push_rtp(now, rtp(101, 0, true, &[0, 16, 0, 8, 42]))
            .unwrap())
        .is_empty()
    );
    assert_eq!(ids(ingest.finish()), [42]);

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
