use std::time::{Duration, Instant};

use bytes::Bytes;
use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, Mp3Config, MpegVersion},
    errors::CodecCommonError,
};
use media_core::MediaFrame;
use rtp_adapter::{
    RtpEgressTrackEngine, RtpIngestTrackEngine,
    errors::RtpAdapterError,
    sdp::{RtpMediaParameters, RtpTrackSpec},
};
use rtp_formats::{
    codec::framed_audio::{
        Ac3FrameType, Ac3Payload, FramedAudio, FramedAudioPacketizer, MpaPayload,
    },
    errors::{ReassemblyError, RtpError},
    header::RtpHeaderBuilder,
    packet::{
        RtpTrivialPacket,
        packetizer::{RtpPacketizerAudioItem, RtpPacketizerItem, RtpTrivialPacketPacketizer},
    },
};
use sdp_formats::{attributes::rtpmap::RtpMap, session::SDPMediaType};
use wire_codec::{WireDecode, WireEncode};
use yams_diagnostics::{Diagnostic, find_source};

const SURROUND: &[u8] = include_bytes!("../../../codec/ac3/tests/surround.ac3");

fn mp3() -> Bytes {
    // MPEG-1 Layer III, 128 kb/s, 44.1 kHz stereo with no reservoir references.
    let mut data = vec![0; 417];
    data[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
    data.into()
}

fn sample(codec: AudioCodecCommon, payload: Bytes, ns: u64) -> MediaFrame {
    let format = AudioConfig::from_inband_frame(codec, payload.clone())
        .unwrap()
        .audio_format()
        .unwrap();
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            codec,
            FrameType::CodedFrames,
            format.sample_rate,
            format.sample_format,
            format.channels,
            ns,
        ),
        payload,
    }
}

fn map(codec: AudioCodecCommon, data: &Bytes) -> RtpMap {
    let config = AudioConfig::from_inband_frame(codec, data.clone()).unwrap();
    RtpMediaParameters::from_audio_config(&config)
        .unwrap()
        .rtpmap
}

fn receiver(map: &RtpMap) -> RtpIngestTrackEngine {
    RtpIngestTrackEngine::from_sdp(
        SDPMediaType::Audio,
        map,
        None,
        64,
        Duration::from_millis(20),
    )
    .unwrap()
}

fn packet(pt: u8, seq: u16, timestamp: u32, marker: bool, payload: Bytes) -> RtpTrivialPacket {
    RtpTrivialPacket::new(
        RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(123)
            .sequence_number(seq)
            .timestamp(timestamp)
            .marker(marker)
            .build(),
        payload,
    )
}

fn send(tx: &mut RtpEgressTrackEngine, frame: MediaFrame) -> Vec<RtpTrivialPacket> {
    tx.begin_frame(frame).unwrap();
    let mut packets = Vec::new();
    while tx.has_pending() {
        packets.extend(tx.take_batch(2, 4_096).unwrap().packets);
    }
    packets
}

#[test]
fn interoperable_headers_fragment_reorder_and_loss_recovery() {
    let now = Instant::now();
    for (codec, data, ns, ticks, pt) in [
        (AudioCodecCommon::MP3, mp3(), 26_122_449, 2351, 14),
        (
            AudioCodecCommon::AC3,
            Bytes::from_static(SURROUND),
            32_000_000,
            1536,
            112,
        ),
    ] {
        let map = map(codec, &data);
        let mut tx = RtpEgressTrackEngine::from_sdp(123, &map, None, 116).unwrap();
        let mut rx = receiver(&map);
        let mut packets = send(&mut tx, sample(codec, data.clone(), 0));
        assert!(packets.len() > 3);
        let seq = packets[0].header.sequence_number;
        let ts = packets[0].header.timestamp;
        let total = packets.len();
        for (i, p) in packets.iter_mut().enumerate() {
            assert_eq!(p.header.payload_type(), pt);
            assert_eq!(p.header.timestamp, ts);
            assert_eq!(p.header.sequence_number, seq.wrapping_add(i as u16));
            let raw = p.encode_to_bytes().unwrap();
            assert!(raw.len() <= 116);
            *p = RtpTrivialPacket::decode_exact(raw).unwrap();
            if codec == AudioCodecCommon::MP3 {
                assert_eq!(p.header.marker, i == 0);
                let part = MpaPayload::decode_exact(p.payload.clone()).unwrap();
                assert_eq!(usize::from(part.frag_offset), 100 * i);
            } else {
                assert_eq!(p.header.marker, i + 1 == total);
                let part = Ac3Payload::decode_exact(p.payload.clone()).unwrap();
                assert_eq!(part.ft as u8, if i == 0 { 2 } else { 3 });
                assert_eq!(usize::from(part.nf), total);
            }
        }
        packets.swap(1, 2);
        for (i, p) in packets.into_iter().enumerate() {
            let out = rx.push_rtp(now, p).unwrap();
            assert!(out.rejected_packets.is_empty());
            if i + 1 != total {
                assert!(out.frames.is_empty());
            } else {
                assert!(out.inband_config_updated);
                let got = out.into_media_frames();
                assert!(
                    matches!(&got[..], [MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }] if payload == &data)
                );
            }
        }

        let config = AudioConfig::from_inband_frame(codec, data.clone()).unwrap();
        tx.cache_config(MediaFrame::audio_config(ns, config).unwrap())
            .unwrap();
        let next = send(&mut tx, sample(codec, data.clone(), ns));
        assert_eq!(next[0].header.timestamp, ts.wrapping_add(ticks));
        assert_eq!(
            next[0].header.sequence_number,
            seq.wrapping_add(total as u16)
        );
        for (i, p) in next.into_iter().enumerate() {
            if i != 1 {
                assert!(rx.push_rtp(now, p).unwrap().frames.is_empty());
            }
        }
        let skipped = rx.poll_watchdog(now + Duration::from_millis(21)).unwrap();
        assert!(skipped.frames.is_empty());
        assert!(matches!(
            skipped.rejected_packets[0].1,
            RtpError::IncompleteAccessUnit(ReassemblyError::SequenceGap { .. })
        ));
        let mut got = Vec::new();
        for p in send(&mut tx, sample(codec, data.clone(), 2 * ns)) {
            let out = rx.push_rtp(now + Duration::from_millis(22), p).unwrap();
            assert!(!out.inband_config_updated);
            got.extend(out.into_media_frames());
        }
        assert!(matches!(&got[..], [MediaFrame::Audio { payload, .. }] if payload == &data));
    }
}

#[test]
fn aggregates_use_sample_positions_across_wrap_and_reject_bad_suffix_atomically() {
    let now = Instant::now();
    for (format, codec, data, count) in [
        (FramedAudio::Mpa, AudioCodecCommon::MP3, mp3(), 40),
        (
            FramedAudio::Ac3,
            AudioCodecCommon::AC3,
            Bytes::from_static(SURROUND),
            3,
        ),
    ] {
        let map = map(codec, &data);
        let mut rx = receiver(&map);
        let mut tx = FramedAudioPacketizer::try_new(
            format,
            20_000,
            77,
            map.payload_type.try_into().unwrap(),
            map.clock_rate,
        )
        .unwrap();
        let frames = vec![data.clone(); count];
        let item = match format {
            FramedAudio::Mpa => RtpPacketizerAudioItem::Mpa(frames),
            FramedAudio::Ac3 => RtpPacketizerAudioItem::Ac3(frames),
        };
        tx.packetize(RtpPacketizerItem::Audio(item)).unwrap();
        let mut packets = tx.build().unwrap();
        assert_eq!(packets.len(), 1);
        let mut good = packets.pop().unwrap();
        good.header.timestamp = u32::MAX - 500;
        good.header.sequence_number = 0;
        if format == FramedAudio::Ac3 {
            assert_eq!(&good.payload[..2], &[0, 3]);
        } else {
            assert_eq!(&good.payload[..4], &[0; 4]);
        }
        let mut bad = good.clone();
        bad.header.sequence_number = u16::MAX;
        bad.header.timestamp = 900;
        bad.payload.truncate(bad.payload.len() - 1);
        let invalid = rx.push_rtp(now, bad).unwrap();
        assert!(invalid.frames.is_empty());
        let error = &invalid.rejected_packets[0].1;
        assert!(matches!(error, RtpError::InbandAudioFrame(_)));
        assert!(find_source::<CodecCommonError>(error).is_some());
        let out = rx.push_rtp(now, good).unwrap();
        assert_eq!(out.frames.len(), count + 1);
        assert!(out.frames[0].frame.is_sequence_header());
        assert!(
            out.frames
                .iter()
                .all(|item| item.packet_timestamp == Some(u32::MAX - 500))
        );
        for (i, item) in out.frames[1..].iter().enumerate() {
            let ticks = match format {
                FramedAudio::Mpa => (i as u64 * 1152 * 90_000 + 22_050) / 44_100,
                FramedAudio::Ac3 => i as u64 * 1536,
            };
            assert_eq!(
                item.rtp_timestamp,
                Some((u32::MAX - 500).wrapping_add(ticks as u32))
            );
            assert_eq!(
                item.frame.get_presentation_timestamp_ns(),
                ticks * 1_000_000_000 / map.clock_rate
            );
        }
    }
}

#[test]
fn ac3_ft_nf_marker_crc_and_sdp_must_agree() {
    let now = Instant::now();
    let data = Bytes::from_static(SURROUND);
    let map = map(AudioCodecCommon::AC3, &data);
    let mut tx = RtpEgressTrackEngine::from_sdp(123, &map, None, 256).unwrap();
    let packets = send(&mut tx, sample(AudioCodecCommon::AC3, data.clone(), 0));
    assert_eq!(packets.len(), 2);
    assert_eq!(&packets[0].payload[..2], &[1, 2]);
    assert_eq!(&packets[1].payload[..2], &[3, 2]);
    assert_eq!(
        Ac3FrameType::initial(138, 84),
        Ac3FrameType::InitialWithFiveEighths
    );
    for case in 0..6 {
        let mut rx = receiver(&map);
        let mut pair = packets.clone();
        let mut a = pair[0].payload.to_vec();
        let mut b = pair[1].payload.to_vec();
        match case {
            0 => a[0] = 2,
            1 => b[1] = 3,
            2 => pair[1].header.marker = false,
            3 => pair[1].header.timestamp = pair[1].header.timestamp.wrapping_add(1),
            4 => b[4] ^= 1,
            _ => a[7] = 16 << 3, // E-AC-3 bsid
        }
        pair[0].payload = a.into();
        pair[1].payload = b.into();
        assert!(rx.push_rtp(now, pair.remove(0)).unwrap().frames.is_empty());
        let bad = rx.push_rtp(now, pair.remove(0)).unwrap();
        assert!(bad.frames.is_empty());
        assert_eq!(bad.rejected_packets.len(), 1);
        if case == 4 {
            assert_eq!(
                bad.rejected_packets[0].1.diagnostic().unwrap().code(),
                "ac3.crc"
            );
        }
    }
    let mut rx = receiver(&map);
    for nf in [2, 1] {
        let payload = Ac3Payload {
            ft: Ac3FrameType::Complete,
            nf,
            data: data.clone(),
        }
        .encode_to_bytes()
        .unwrap();
        let out = rx
            .push_rtp(now, packet(112, 3 - u16::from(nf), 500, true, payload))
            .unwrap();
        if nf == 2 {
            assert!(out.frames.is_empty());
            assert!(matches!(
                out.rejected_packets[0].1,
                RtpError::PayloadField {
                    field: "audio.frames",
                    ..
                }
            ));
        } else {
            assert_eq!(out.frames.len(), 2);
        }
    }
    for (rate, channels) in [(44_100, 6), (48_000, 2)] {
        let mut map = map.clone();
        map.clock_rate = rate;
        map.encoding_params = Some(channels);
        let mut rx = receiver(&map);
        let mut tx = RtpEgressTrackEngine::from_sdp(123, &map, None, 1200).unwrap();
        assert!(matches!(
            tx.begin_frame(sample(AudioCodecCommon::AC3, data.clone(), 0)),
            Err(RtpAdapterError::PacketizeSample(_))
        ));
        assert!(!tx.has_pending());
        let payload = Ac3Payload {
            ft: Ac3FrameType::Complete,
            nf: 1,
            data: data.clone(),
        }
        .encode_to_bytes()
        .unwrap();
        let bad = rx
            .push_rtp(now, packet(112, 1, 100, true, payload))
            .unwrap();
        assert!(bad.frames.is_empty());
        assert!(matches!(
            bad.rejected_packets[0].1,
            RtpError::PayloadField { .. }
        ));
    }
}

#[test]
fn mpa_offset_errors_do_not_poison_dynamic_pt_or_config_changes() {
    let now = Instant::now();
    let spec = RtpTrackSpec::negotiated(
        rtp_formats::payload_types::RtpAudioCodec::Mpa,
        104,
        90_000,
        None,
        None,
    )
    .unwrap();
    let mut rx = receiver(&spec.map);
    let data = mp3();
    let part = |pt, seq, ts, offset, data| {
        packet(
            pt,
            seq,
            ts,
            false,
            MpaPayload {
                frag_offset: offset,
                data,
            }
            .encode_to_bytes()
            .unwrap(),
        )
    };
    assert!(
        rx.push_rtp(now, part(104, 0, 0, 0, data.slice(..2)))
            .unwrap()
            .frames
            .is_empty()
    );
    let bad = rx
        .push_rtp(now, part(104, 1, 0, 3, data.slice(2..)))
        .unwrap();
    assert!(matches!(
        bad.rejected_packets[0].1,
        RtpError::PayloadField {
            field: "mpa.frag_offset",
            ..
        }
    ));
    let wrong_pt = rx.push_rtp(now, part(14, 2, 1, 0, data.clone())).unwrap();
    assert!(wrong_pt.frames.is_empty());
    let [sample] = wrong_pt.diagnostics.samples() else {
        panic!("missing payload rejection sample")
    };
    assert_eq!(sample.context.operation(), "rtp.ingest");
    assert_eq!(sample.report.code(), "rtp.unexpected_payload_type");
    assert_eq!(sample.count, 2);
    assert!(matches!(
        wrong_pt.rejected_packets[0].1,
        RtpError::UnexpectedPayloadType {
            expected: 104,
            received: 14
        }
    ));
    let fresh = rx.push_rtp(now, part(104, 2, 1, 0, data)).unwrap();
    assert_eq!(fresh.frames.len(), 2);
    let mut mpeg2 = vec![0u8; 24];
    mpeg2[..4].copy_from_slice(&[0xff, 0xf3, 0x14, 0xc4]);
    let changed = rx
        .push_rtp(now, part(104, 3, 2352, 0, mpeg2.into()))
        .unwrap();
    assert!(changed.inband_config_updated);
    let [config, frame] = &changed.frames[..] else {
        panic!("missing configuration change");
    };
    assert!(
        matches!(&config.frame, MediaFrame::AudioConfig { audio_format, .. }
        if audio_format.sample_rate.as_hz() == 24_000 && audio_format.channels == ChannelLayout::Mono)
    );
    assert_eq!(
        config.frame.get_presentation_timestamp_ns(),
        frame.frame.get_presentation_timestamp_ns()
    );
    let low = AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg25, 8000, 1).unwrap());
    assert!(matches!(
        RtpMediaParameters::from_audio_config(&low),
        Err(RtpAdapterError::Rtp(RtpError::UnsupportedMpaVersion))
    ));
}

#[test]
fn audio_aggregate_expansion_is_bounded_per_reorder_drain() {
    let now = Instant::now();
    let mut frame = [0; 24];
    frame[..4].copy_from_slice(&[0xff, 0xf3, 0x14, 0xc4]);
    let mut rx = receiver(&map(AudioCodecCommon::MP3, &mp3()));
    let aggregate = |seq: u16, n: usize| {
        let payload = MpaPayload {
            frag_offset: 0,
            data: frame.repeat(n).into(),
        };
        packet(
            14,
            seq,
            u32::from(seq) * 600_000,
            false,
            payload.encode_to_bytes().unwrap(),
        )
    };
    assert_eq!(rx.push_rtp(now, aggregate(0, 1)).unwrap().frames.len(), 2);
    for seq in 2..=5 {
        assert!(
            rx.push_rtp(now, aggregate(seq, 255))
                .unwrap()
                .frames
                .is_empty()
        );
    }
    let burst = rx.push_rtp(now, aggregate(1, 255)).unwrap();
    // The final packet would exceed the limit with its fifth frame.
    // Its first four frames must roll back without losing the prior packets.
    assert_eq!(burst.frames.len(), 4 * 255);
    assert!(matches!(
        burst.rejected_packets.as_slice(),
        [(5, RtpError::AudioFrameLimit { limit: 1024 })]
    ));
    assert_eq!(rx.push_rtp(now, aggregate(6, 1)).unwrap().frames.len(), 1);
}

#[test]
fn invalid_audio_packet_plans_do_not_commit_the_rtp_clock_or_sequence() {
    let pt = 112.try_into().unwrap();
    let mut tx = FramedAudioPacketizer::try_new(FramedAudio::Ac3, 16, 33, pt, 48_000).unwrap();
    let initial = tx.rtp_header().clone();
    let item = |frames| RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Ac3(frames));
    tx.set_frame_timestamp_ns(1234);
    assert!(matches!(
        tx.packetize(item(vec![vec![0; 512].into()])),
        Err(RtpError::PayloadField {
            field: "ac3.nf",
            value: 256,
            ..
        })
    ));
    assert!(matches!(
        tx.packetize(item(vec![Bytes::from_static(SURROUND); 2])),
        Err(RtpError::MTUTooSmall(16))
    ));
    assert!(tx.build().unwrap().is_empty());
    tx.set_frame_timestamp_ns(1_000_000_000);
    tx.packetize(item(vec![Bytes::from_static(SURROUND)]))
        .unwrap();
    let packets = tx.build().unwrap();
    assert_eq!(packets.len(), SURROUND.len() / 2);
    assert_eq!(packets[0].header.timestamp, initial.timestamp);
    assert_eq!(packets[0].header.sequence_number, initial.sequence_number);
    assert_eq!(packets[0].payload[1], packets.len() as u8);
}
