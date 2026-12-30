//! Cross the same negotiated track and transport window used by RTSP in both directions.
use std::time::{Duration, Instant};

use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcNalUnit, VvcNaluHeader, VvcNaluType,
};
use media_core::MediaFrame;
use rtp_adapter::{
    RtpEgressTrackEngine, RtpIngestTrackEngine,
    errors::RtpAdapterError,
    sdp::{RtpMediaParameters, RtpTrackSpec},
};
use rtp_formats::{
    codec::vvc::{
        RtpVvcFmtp, VvcDonMode, VvcFragment, VvcPacketizer, VvcRtpPacket, VvcRtpPayload,
        VvcSendMode,
    },
    errors::{ReassemblyError, RtpError},
    header::RtpHeaderBuilder,
    packet::{RtpTrivialPacket, sequencer::PacketOrigins},
    payload_types::RtpVideoCodec,
};
use sdp_formats::session::{SDPMediaType, Sdp};
use wire_codec::{WireDecode, WireDecodeWith, WireEncode};
use yams_diagnostics::find_source;

const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
const VTM_OLS: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-ols.vvc");
const VTM_SPATIAL: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-spatial.vvc");
const VVENC_B: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
const MTU: usize = 48;
const GAP: Duration = Duration::from_millis(20);

fn pictures() -> Vec<VvcAccessUnit> {
    let pictures = assemble(VTM);
    assert_eq!(pictures.len(), 3);
    pictures
}

fn assemble(bytes: &'static [u8]) -> Vec<VvcAccessUnit> {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(bytes)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for record in stream.units() {
        pictures.extend(assembler.push(record.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    pictures
}

fn projected(bytes: &'static [u8], ols: u16, tid: u8) -> Vec<VvcAccessUnit> {
    use codec_vvc::access::{VvcAccessUnitSplitter, VvcLayerSurvey, VvcOperatingPoint};

    let stream = VvcAnnexB::decode_exact(Bytes::from_static(bytes)).unwrap();
    let mut survey = VvcLayerSurvey::default();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut physical = Vec::new();
    for record in stream.units() {
        survey.observe(record.nal.header());
        physical.extend(splitter.push(record.nal.clone(), ()).unwrap());
    }
    physical.extend(splitter.finish().unwrap());
    let point = VvcOperatingPoint::try_new(ols, tid).unwrap();
    let plan = survey.select_ols(&physical[0], Some(point), None).unwrap();
    let mut reader = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for au in physical {
        for (nal, _) in plan.extract_au(au).unwrap() {
            pictures.extend(reader.push(nal, ()).unwrap());
        }
    }
    pictures.extend(reader.finish().unwrap());
    pictures
}

fn declared_track(params: &RtpVvcFmtp) -> RtpTrackSpec {
    RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some(&params.to_string()),
    )
    .unwrap()
}

fn receiver(spec: &RtpTrackSpec) -> RtpIngestTrackEngine {
    RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &spec.map, spec.fmtp.as_ref(), 64, GAP)
        .unwrap()
}

fn picture(au: &VvcAccessUnit, pts: u64) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            if au.is_random_access() {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::new(pts, 0),
        ),
        payload: VideoFrameUnit::Vvc {
            unit: Box::new(au.clone()),
        },
    }
}

// Only the first successful handoff owns the sample's clock. A retryable
// byte limit leaves that correspondence available, a continuation does not.
fn take_packets(
    tx: &mut RtpEgressTrackEngine,
    max_packets: usize,
    max_bytes: usize,
    first_pts_ns: Option<u64>,
) -> Vec<RtpTrivialPacket> {
    let batch = tx.take_batch(max_packets, max_bytes).unwrap();
    let first = &batch.packets[0].header;
    assert_eq!(
        batch.clock,
        first_pts_ns.map(|pts_ns| rtp_adapter::engine::RtpClockSample {
            ssrc: first.ssrc,
            pts_ns,
            rtp_timestamp: first.timestamp,
        })
    );
    batch.packets
}

fn packetize(tx: &mut RtpEgressTrackEngine, au: &VvcAccessUnit, pts: u64) -> Vec<RtpTrivialPacket> {
    tx.cache_config(MediaFrame::VideoConfig {
        config: Box::new(au.config().clone().into()),
        timestamp_nano: pts,
        layer_id: None,
    })
    .unwrap();
    assert!(!tx.has_pending());
    tx.begin_frame(picture(au, pts)).unwrap();
    let mut packets = Vec::new();
    assert!(matches!(
        tx.take_batch(1, 1),
        Err(RtpAdapterError::BatchTooSmall(_))
    ));
    let mut clock = Some(pts);
    while tx.has_pending() {
        packets.extend(take_packets(tx, 2, 2 * MTU, clock.take()));
    }
    assert!(clock.is_none());
    packets
}

fn payload(packet: &RtpTrivialPacket) -> VvcRtpPayload {
    VvcRtpPacket::decode_with_exact(packet.payload.clone(), VvcDonMode::InOrder)
        .unwrap()
        .payload
}

fn interleaved_receiver(diff: u16, bytes: u32) -> RtpIngestTrackEngine {
    let params = format!("sprop-max-don-diff={diff};sprop-depack-buf-bytes={bytes}");
    let spec =
        RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, Some(&params)).unwrap();
    receiver(&spec)
}

fn interleaved_packet(
    seq: u16,
    ts: u32,
    marker: bool,
    donl: Option<u16>,
    payload: VvcRtpPayload,
) -> RtpTrivialPacket {
    let header = RtpHeaderBuilder::new(117.try_into().unwrap())
        .ssrc(7)
        .sequence_number(seq)
        .timestamp(ts)
        .marker(marker)
        .build();
    let payload = VvcRtpPacket { donl, payload }.encode_to_bytes().unwrap();
    let packet = RtpTrivialPacket::new(header, payload);
    RtpTrivialPacket::decode_exact(packet.encode_to_bytes().unwrap()).unwrap()
}

fn aggregate(seq: u16, ts: u32, donl: u16, au: &VvcAccessUnit) -> RtpTrivialPacket {
    interleaved_packet(
        seq,
        ts,
        true,
        Some(donl),
        VvcRtpPayload::Aggregation(au.clone().into_nals()),
    )
}

fn interleaved_vtm(source: &[VvcAccessUnit]) -> [RtpTrivialPacket; 7] {
    let key = source[0].clone().into_nals();
    let idr = &key[5];
    assert!(idr.header().nal_unit_type.is_idr());
    let data = idr.payload();
    let a = data.len() / 3;
    let b = data.len() * 2 / 3;
    let fragment = |start, end, range| {
        VvcRtpPayload::Fragment(VvcFragment {
            start,
            end,
            picture_end: end,
            fu_type: idr.header().nal_unit_type,
            layer_id: idr.header().nuh_layer_id,
            tid: idr.header().nuh_temporal_id_plus1,
            data: data.slice(range),
        })
    };
    let ts = u32::MAX - 1_499;
    // The final suffix is transmitted first, ahead of both its slice and
    // a different picture. M is on the prefix, P is on the last slice FU.
    [
        interleaved_packet(
            65533,
            ts,
            false,
            Some(2),
            VvcRtpPayload::Single(key[6].clone()),
        ),
        aggregate(65534, 1_500, 3, &source[1]),
        interleaved_packet(65535, ts, false, Some(1), fragment(true, false, 0..a)),
        interleaved_packet(0, ts, false, None, fragment(false, false, a..b)),
        interleaved_packet(1, ts, false, None, fragment(false, true, b..data.len())),
        interleaved_packet(
            2,
            ts,
            true,
            Some(65532),
            VvcRtpPayload::Aggregation(key[..5].to_vec()),
        ),
        aggregate(3, 4_500, 9, &source[2]),
    ]
}

#[test]
fn h266_track_requires_dynamic_pt_and_uses_only_its_own_receive_fmtp() {
    for (pt, clock) in [(35, 90_000), (95, 90_000), (128, 90_000), (96, 48_000)] {
        assert!(RtpTrackSpec::negotiated(RtpVideoCodec::H266, pt, clock, None, None).is_err());
    }
    let interleaved = "sprop-max-don-diff=1;sprop-depack-buf-bytes=512;depack-buf-cap=1";
    let spec =
        RtpTrackSpec::negotiated(RtpVideoCodec::H266, 96, 90_000, None, Some(interleaved)).unwrap();
    assert_eq!(receiver(&spec).clock_rate(), 90_000);
    assert!(spec.packetizer(7, MTU).is_ok());
    let too_small = spec.packetizer(7, 16).err().unwrap();
    assert!(matches!(
        find_source::<RtpError>(&too_small),
        Some(RtpError::MTUTooSmall(16))
    ));
    assert!(spec.packetizer(7, 20).is_ok());
    let other = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        96,
        90_000,
        None,
        Some("sprop-max-don-diff=2;sprop-depack-buf-bytes=512"),
    )
    .unwrap();
    assert_eq!(receiver(&other).clock_rate(), 90_000);
    let err = other.packetizer(7, MTU).err().unwrap();
    assert!(matches!(
        find_source::<RtpError>(&err),
        Some(RtpError::VvcInterleavingUnsupported)
    ));
    let unsupported = "sprop-max-don-diff=1;sprop-depack-buf-bytes=4294967295";
    let sdp = Sdp::reader()
        .read_from(&format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
         m=video 9 RTP/AVP 96 117 118\r\n\
         a=rtpmap:96 H266/90000\r\na=rtpmap:117 H266/90000\r\na=rtpmap:118 rtx/90000\r\n\
         a=fmtp:118 apt=117\r\na=fmtp:117 sprop-max-don-diff=0\r\na=fmtp:96 {unsupported}\r\n"
        ))
        .unwrap();
    let mut spec = RtpTrackSpec::select(&sdp.media_description[0])
        .unwrap()
        .unwrap();
    assert_eq!(spec.map.payload_type, 117);
    assert_eq!(spec.fmtp.as_ref().unwrap().fmt, 117);
    assert_eq!(spec.packetizer(7, MTU).unwrap().payload_type(), 117);
    assert_eq!(receiver(&spec).clock_rate(), 90_000);
    spec.fmtp.as_mut().unwrap().fmt = 96;
    assert!(spec.packetizer(7, MTU).is_err());
    assert!(
        RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &spec.map, spec.fmtp.as_ref(), 64, GAP)
            .is_err()
    );
}

#[test]
fn slice_first_instances_round_trip_vtm_at_exact_peak_with_reordered_rtp() {
    let source = pictures();
    // Independent VTM byte counts. At max-don-diff=1 the IDR slice
    // (116) stays buffered when the delayed APS (21) leaves, then the
    // suffix SEI (55) arrives and the actual peak is 171 bytes.
    let lengths: Vec<_> = source[0]
        .units()
        .iter()
        .map(|(nal, _)| nal.encoded_len())
        .collect();
    assert_eq!(lengths, [3, 113, 16, 14, 21, 116, 55]);
    let config = VideoConfig::from(source[0].config().clone());
    for capacity in [170, 171] {
        let mode = VvcSendMode::slice_first(capacity).unwrap();
        let params = RtpMediaParameters::from_video_config_with_vvc_mode(&config, mode).unwrap();
        let fmtp = params.fmtp.as_ref().unwrap();
        assert!(fmtp.params.contains("sprop-max-don-diff=1;"));
        assert!(
            fmtp.params
                .ends_with(&format!("sprop-depack-buf-bytes={capacity}"))
        );
        let mut sender =
            RtpEgressTrackEngine::from_sdp(7, &params.rtpmap, Some(fmtp), MTU).unwrap();
        // The remote instance knows only the serialized SDP and RTP.
        let sdp = Sdp::reader()
            .read_from(&format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
             m=video 9 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\na=fmtp:108 {}\r\n",
                fmtp.params
            ))
            .unwrap();
        let spec = RtpTrackSpec::select(&sdp.media_description[0])
            .unwrap()
            .unwrap();
        let mut rx = receiver(&spec);
        rx.enable_packet_lineage();
        if capacity < 171 {
            let error = sender.begin_frame(picture(&source[0], 0)).unwrap_err();
            assert!(matches!(
                find_source::<RtpError>(&error),
                Some(RtpError::VvcDepackBufferTooSmall {
                    required: 171,
                    declared: 170
                })
            ));
            assert!(!sender.has_pending());
            continue;
        }
        let now = Instant::now();
        let mut frames = Vec::new();
        let mut sources = Vec::new();
        let mut timestamps = Vec::new();
        for (i, unit) in source.iter().enumerate() {
            let mut packets = packetize(&mut sender, unit, i as u64 * 33_333_333);
            timestamps.push(packets[0].header.timestamp);
            sources.push(
                packets
                    .iter()
                    .map(|p| p.header.sequence_number)
                    .collect::<Vec<_>>(),
            );
            assert!(packets.len() >= 3);
            packets.swap(1, 2);
            for packet in packets {
                let wire = packet.encode_to_bytes().unwrap();
                assert!(wire.len() <= MTU);
                let out = rx
                    .push_rtp(now, RtpTrivialPacket::decode_exact(wire).unwrap())
                    .unwrap();
                assert!(
                    out.rejected_packets.is_empty(),
                    "{:?}",
                    out.rejected_packets
                );
                frames.extend(out.frames);
            }
            assert_eq!(frames.len(), [0, 2, 3][i]);
        }
        let tail = rx.finish();
        assert!(tail.rejected_packets.is_empty() && !tail.more);
        frames.extend(tail.frames);
        assert_eq!(frames.len(), 4);
        assert!(frames[0].frame.is_sequence_header());
        for (i, frame) in frames[1..].iter().enumerate() {
            assert_eq!(frame.rtp_timestamp, Some(timestamps[i]));
            assert_eq!(frame.packet_timestamp, Some(timestamps[i]));
            assert_eq!(
                frame.packet_sequences.as_deref(),
                Some(sources[i].as_slice())
            );
            assert!(matches!(&frame.frame, MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit }, ..
            } if unit.as_ref() == &source[i]));
        }
    }
}

#[test]
fn slice_first_rejects_aus_that_cannot_fit_the_local_receive_window() {
    const MAX_PACKETS: usize = 8192;
    let key = &pictures()[0];
    let config = VideoConfig::from(key.config().clone());
    let mode = VvcSendMode::slice_first(8 * 1024 * 1024).unwrap();
    let params = RtpMediaParameters::from_video_config_with_vvc_mode(&config, mode).unwrap();
    for (mtu, size) in [(MTU, 25), (1200, 8_320_000)] {
        let sender = || {
            RtpEgressTrackEngine::from_sdp(7, &params.rtpmap, params.fmtp.as_ref(), mtu).unwrap()
        };
        let mut reference = sender();
        reference.begin_frame(picture(key, 0)).unwrap();
        let plain = take_packets(&mut reference, usize::MAX, usize::MAX, Some(0));
        let count = if mtu == MTU {
            MAX_PACKETS - plain.len()
        } else {
            1
        };
        // At MTU 48 each 25-byte FD_NUT needs its own packet. The larger
        // case fits the payload budget but not the full RTP wire budget.
        let mut data = vec![0xff; size];
        *data.last_mut().unwrap() = 0x80;
        let filler =
            VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::FdNut), data.into()).unwrap();
        let mut units = key.clone().into_nals();
        units.extend(std::iter::repeat_n(filler, count));
        let oversized = VvcAccessUnit::try_new(None, units).unwrap();
        let mut tx = sender();
        let err = tx.begin_frame(picture(&oversized, 0)).unwrap_err();
        assert!(matches!(
            find_source::<RtpError>(&err),
            Some(RtpError::ReorderCapacity)
        ));
        assert!(!tx.has_pending());
        tx.begin_frame(picture(key, 0)).unwrap();
        let retried = take_packets(&mut tx, usize::MAX, usize::MAX, Some(0));
        assert_eq!(retried.len(), plain.len());
        let first = &retried[0];
        assert_eq!(
            VvcRtpPacket::decode_with_exact(first.payload.clone(), VvcDonMode::Donl)
                .unwrap()
                .donl,
            Some(first.header.sequence_number)
        );
    }
}

#[test]
fn cancelled_unmarked_au_stays_charged_until_three_new_nals_complete() {
    let key = &pictures()[0];
    let spec = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some("sprop-max-don-diff=1;sprop-depack-buf-bytes=512"),
    )
    .unwrap();
    let mut data = vec![0xff; 25];
    *data.last_mut().unwrap() = 0x80;
    let filler = VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::FdNut), data.into()).unwrap();
    let mut units = key.clone().into_nals();
    units.extend(std::iter::repeat_n(filler, 8177));
    let large = VvcAccessUnit::try_new(None, units).unwrap();
    let now = Instant::now();
    // At MTU 48 the first three NALs of the retry occupy six packets
    // (AUD, four SPS fragments, PPS). Until then the unmarked AU may
    // still get its suffix. The admission limit is 8192 packets.
    for cut in [8186, 8187, 8188, 8190] {
        let mut tx = spec.packetizer(7, MTU).unwrap();
        let mut rx = receiver(&spec);
        tx.begin_frame(picture(&large, 0)).unwrap();
        for (count, clock) in [(7, Some(0)), (cut - 7, None)] {
            let batch = take_packets(&mut tx, count, usize::MAX, clock);
            assert_eq!(batch.len(), count);
            for packet in batch {
                assert!(!packet.header.marker);
                let out = rx.push_rtp(now, packet).unwrap();
                assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
            }
        }
        assert!(tx.has_pending());
        tx.cancel_pending();
        let retry = tx.begin_frame(picture(key, 1_000_000_000));
        if cut > 8186 {
            assert!(
                matches!(
                    find_source::<RtpError>(&retry.unwrap_err()),
                    Some(RtpError::ReorderCapacity)
                ),
                "cut {cut}"
            );
            assert!(!tx.has_pending());
            continue;
        }
        retry.unwrap();
        let packets = take_packets(&mut tx, usize::MAX, usize::MAX, Some(1_000_000_000));
        assert_eq!(packets.len(), 14);
        for (i, packet) in packets.into_iter().enumerate() {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.frames.is_empty());
            if i == 5 {
                assert!(matches!(
                    out.rejected_packets.as_slice(),
                    [(
                        _,
                        RtpError::IncompleteAccessUnit(ReassemblyError::MissingMarker { .. })
                    )]
                ));
            } else {
                assert!(out.rejected_packets.is_empty());
            }
        }
        let tail = rx.finish();
        assert!(tail.rejected_packets.is_empty() && !tail.more);
        assert_eq!(tail.frames.len(), 2);
        assert!(tail.frames[1].frame.is_video_key_frame());
    }
}

#[test]
fn cancelling_unsent_aus_preserves_committed_don_across_the_half_range() {
    let key = &pictures()[0];
    let spec = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some("sprop-max-don-diff=1;sprop-depack-buf-bytes=1048576"),
    )
    .unwrap();
    let mut sender = spec.packetizer(7, 1200).unwrap();
    let mut rx = receiver(&spec);
    let now = Instant::now();
    let filler = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::FdNut),
        Bytes::from_static(&[0x80]),
    )
    .unwrap();
    let mut last = None;
    let mut videos = 0;
    for (round, cancelled) in [0, 32767, 32768, 33000].into_iter().enumerate() {
        // Each cancelled AU is well below the NAL limit. Together they
        // cross the maximum unambiguous DON delta in both directions.
        for i in 0..3 {
            if cancelled == 0 {
                break;
            }
            let count = cancelled / 3 + usize::from(i < cancelled % 3);
            let mut nals = key.clone().into_nals();
            nals.extend(std::iter::repeat_n(filler.clone(), count - nals.len()));
            let unsent = VvcAccessUnit::try_new(None, nals).unwrap();
            sender.begin_frame(picture(&unsent, 1_000_000_000)).unwrap();
            assert!(matches!(
                sender.take_batch(1, 1),
                Err(RtpAdapterError::BatchTooSmall(_))
            ));
            sender.cancel_pending();
        }
        let pts = round as u64 * 33_333_333;
        sender.begin_frame(picture(key, pts)).unwrap();
        let packets = take_packets(&mut sender, usize::MAX, usize::MAX, Some(pts));
        let seq = packets[0].header.sequence_number;
        let don = VvcRtpPacket::decode_with_exact(packets[0].payload.clone(), VvcDonMode::Donl)
            .unwrap()
            .donl
            .unwrap();
        if let Some(expected) = last {
            assert_eq!((seq, don), expected);
        }
        last = Some((
            seq.wrapping_add(packets.len() as u16),
            don.wrapping_add(key.units().len() as u16),
        ));
        for packet in packets {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.rejected_packets.is_empty());
            videos += out
                .frames
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                .count();
        }
    }
    let out = rx.finish();
    assert!(out.rejected_packets.is_empty());
    videos += out
        .frames
        .iter()
        .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
        .count();
    assert_eq!(videos, 4);
}

#[test]
fn slice_first_partial_handoff_keeps_sequence_progress_and_refreshes_the_prefix() {
    let source = pictures();
    let spec = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some("sprop-max-don-diff=1;sprop-depack-buf-bytes=512"),
    )
    .unwrap();
    let now = Instant::now();
    let don = |p: &RtpTrivialPacket| {
        VvcRtpPacket::decode_with_exact(p.payload.clone(), VvcDonMode::Donl)
            .unwrap()
            .donl
            .unwrap()
    };
    // Try every boundary, including a cancelled SPS, slice or suffix FU.
    let total = packetize(&mut spec.packetizer(7, MTU).unwrap(), &source[0], 0).len();
    assert_eq!(total, 14);
    for cut in 1..total {
        let mut sender = spec.packetizer(7, MTU).unwrap();
        let mut rx = receiver(&spec);
        sender.begin_frame(picture(&source[0], 0)).unwrap();
        let prefix = take_packets(&mut sender, cut, usize::MAX, Some(0));
        assert!(prefix.iter().all(|p| !p.header.marker));
        let first = prefix[0].header.sequence_number;
        let first_don = don(&prefix[0]);
        for packet in prefix {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        sender.cancel_pending();
        let retry = packetize(&mut sender, &source[0], 1_000_000_000);
        assert_eq!(
            retry[0].header.sequence_number,
            first.wrapping_add(cut as u16)
        );
        assert_eq!(
            don(&retry[0]).wrapping_sub(first_don),
            source[0].units().len() as u16
        );
        let ts = retry[0].header.timestamp;
        let mut rejected = Vec::new();
        for packet in retry {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.frames.is_empty());
            rejected.extend(out.rejected_packets);
        }
        let tail = rx.finish();
        rejected.extend(tail.rejected_packets);
        assert!(
            matches!(rejected.as_slice(), [(seq, RtpError::IncompleteAccessUnit(
            ReassemblyError::MissingMarker { .. } | ReassemblyError::UnfinishedFragment { .. }
        ))] if *seq == first),
            "cut {cut}: {rejected:?}"
        );
        assert_eq!(tail.frames.len(), 2, "cut {cut}");
        assert_eq!(tail.frames[1].rtp_timestamp, Some(ts));
        assert!(tail.frames[1].frame.is_video_key_frame());
    }
}

#[test]
fn vtm_marked_aggregates_are_assembled_in_don_order_and_flush_at_eof() {
    let source = pictures();
    let mut rx = interleaved_receiver(9, 1024);
    let now = Instant::now();
    let mut frames = Vec::new();
    // The second picture arrives before its IDR. The last AP raises
    // the high water mark to 15, releasing exactly the IDR (DON 0..=6).
    for (seq, index, donl) in [(65535, 1usize, 7), (0, 0, 0), (1, 2, 13)] {
        let out = rx
            .push_rtp(
                now,
                aggregate(seq, 90_000 + 3_000 * index as u32, donl, &source[index]),
            )
            .unwrap();
        assert!(
            out.rejected_packets.is_empty(),
            "{:?}",
            out.rejected_packets
        );
        frames.extend(out.frames);
    }
    assert_eq!(frames.len(), 2);
    frames.extend(rx.finish().frames);
    assert!(rx.finish().frames.is_empty());
    assert_eq!(frames.len(), 4);
    for (i, item) in frames[1..].iter().enumerate() {
        assert_eq!(item.rtp_timestamp, Some(90_000 + 3_000 * i as u32));
        assert_eq!(item.packet_timestamp, item.rtp_timestamp);
        assert!(matches!(&item.frame, MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit }, ..
        } if unit.as_ref() == &source[i]));
    }
}

#[test]
fn interleaved_sdp_bootstrap_preserves_nonmonotonic_presentation_times() {
    let source = pictures();
    let cfg = source[0].config();
    let mut params = RtpVvcFmtp::try_from(cfg).unwrap();
    params.sprop_max_don_diff = Some(7);
    params.sprop_depack_buf_bytes = Some(1024);
    let sdp = Sdp::reader()
        .read_from(&format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
         m=video 9 RTP/AVP 117\r\na=rtpmap:117 H266/90000\r\na=fmtp:117 {params}\r\n"
        ))
        .unwrap();
    let spec = RtpTrackSpec::select(&sdp.media_description[0])
        .unwrap()
        .unwrap();
    let mut rx = receiver(&spec);
    let mut key = source[0].clone().into_nals();
    key.retain(|n| n != cfg.sps() && n != cfg.pps());
    assert_eq!(key.len(), 5);
    // Transmission order, decode order and presentation order differ.
    // Only the SDP supplies SPS/PPS, only the IDR carries both APS.
    for packet in [
        aggregate(1, 15000, 5, &source[1]),
        interleaved_packet(
            2,
            9000,
            true,
            Some(0),
            VvcRtpPayload::Aggregation(key.clone()),
        ),
        aggregate(3, 12000, 8, &source[2]),
    ] {
        let out = rx.push_rtp(Instant::now(), packet).unwrap();
        assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
    }
    let out = rx.finish();
    assert!(out.inband_config_updated && out.rejected_packets.is_empty());
    assert_eq!(out.frames.len(), 4);
    assert!(
        matches!(&out.frames[0].frame, MediaFrame::VideoConfig { config, .. }
        if matches!(config.as_ref(), VideoConfig::Vvc(config) if config.as_ref() == cfg))
    );
    for (i, item) in out.frames[1..].iter().enumerate() {
        assert_eq!(item.packet_timestamp, Some([9000, 15000, 12000][i]));
        assert_eq!(
            item.frame.get_presentation_timestamp_ns(),
            [0, 66_666_666, 33_333_333][i]
        );
        let MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit },
            ..
        } = &item.frame
        else {
            panic!("expected a VVC picture");
        };
        if i == 0 {
            assert!(unit.units().iter().map(|(n, _)| n).eq(&key));
        } else {
            assert_eq!(unit.as_ref(), &source[i]);
        }
    }
}

#[test]
fn sdp_restart_after_a_gap_redeclares_only_the_reassembled_picture_configuration() {
    let source = pictures();
    let cfg = source[0].config();
    let mut params = RtpVvcFmtp::try_from(cfg).unwrap();
    params.sprop_max_don_diff = Some(1);
    params.sprop_depack_buf_bytes = Some(1024);
    let spec = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some(&params.to_string()),
    )
    .unwrap();
    let mut key = source[0].clone().into_nals();
    key.retain(|n| n != cfg.sps() && n != cfg.pps());
    let idr = |seq, ts, don, include_aps| {
        let mut units = key.clone();
        if !include_aps {
            units.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixApsNut);
        }
        interleaved_packet(seq, ts, true, Some(don), VvcRtpPayload::Aggregation(units))
    };
    let now = Instant::now();
    for include_aps in [true, false] {
        let mut rx = receiver(&spec);
        rx.enable_packet_lineage();
        assert!(
            rx.push_rtp(now, idr(1, 100, 0, true))
                .unwrap()
                .frames
                .is_empty()
        );
        let first = rx.push_rtp(now, aggregate(2, 200, 5, &source[1])).unwrap();
        assert_eq!(first.frames.len(), 2);
        assert!(first.frames[0].frame.is_sequence_header());
        for packet in [
            idr(4, 400, 15, include_aps),
            aggregate(5, 500, 20, &source[1]),
        ] {
            assert!(rx.push_rtp(now, packet).unwrap().frames.is_empty());
        }
        let restarted = rx.mark_abandoned(now, &[3]).unwrap();
        let tail = rx.finish();
        if !include_aps {
            assert!(restarted.frames.is_empty() && tail.frames.is_empty());
            assert!(!restarted.inband_config_updated);
            assert!(!restarted.rejected_packets.is_empty());
            continue;
        }
        assert_eq!(restarted.frames.len(), 2);
        assert!(restarted.inband_config_updated);
        assert!(
            matches!(&restarted.frames[0].frame, MediaFrame::VideoConfig { config, .. }
            if matches!(config.as_ref(), VideoConfig::Vvc(v) if v.as_ref() == cfg))
        );
        for item in &restarted.frames {
            assert_eq!(item.packet_timestamp, Some(400));
            assert_eq!(item.packet_sequences.as_deref(), Some([4].as_slice()));
        }
        assert_eq!(tail.frames.len(), 1);
        assert!(!tail.inband_config_updated);
        assert_eq!(tail.frames[0].rtp_timestamp, Some(500));
    }
}

#[test]
fn interleaved_vtm_singles_aps_and_fus_keep_contributors_across_repair_and_wrap() {
    let source = pictures();
    let packets = interleaved_vtm(&source);
    let now = Instant::now();
    for capture in [false, true] {
        let mut rx = interleaved_receiver(9, 1024);
        if capture {
            rx.enable_packet_lineage();
        }
        let mut frames = Vec::new();
        for (arrival, i) in [0, 1, 3, 3, 2, 4, 5, 6].into_iter().enumerate() {
            let mut packet = packets[i].clone();
            packet.header.origins = PacketOrigins::single(arrival as u64);
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(
                out.rejected_packets.is_empty(),
                "{:?}",
                out.rejected_packets
            );
            if i == 3 {
                assert_eq!(rx.poll_timeout(), Some(now + GAP));
            }
            if i != 6 {
                assert!(out.frames.is_empty());
                assert_eq!(rx.last_dimensions(), None);
            }
            frames.extend(out.frames);
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(rx.poll_timeout(), None);
        let mut pending = Vec::new();
        rx.visit_pending_packet_timestamps(|ts| pending.push(ts));
        pending.sort_unstable();
        assert_eq!(pending, [1_500, 4_500]);
        let tail = rx.finish();
        assert!(tail.rejected_packets.is_empty() && !tail.more);
        frames.extend(tail.frames);
        rx.visit_pending_packet_timestamps(|_| panic!("stale VVC contributor"));
        assert_eq!(frames.len(), 4);
        // Keep the admitted copy at arrival 2. A retransmission cannot
        // replace it. Packet 1 belongs to another interleaved picture.
        let key_origins = &[0, 4, 2, 5, 6][..];
        assert_eq!(
            frames[0].origins.units(),
            if capture { key_origins } else { &[] }
        );
        assert_eq!(frames[1].origins.units(), key_origins);
        assert_eq!(frames[2].origins.units(), &[1]);
        assert_eq!(frames[3].origins.units(), &[7]);
        let key = &[65533, 65535, 0, 1, 2][..];
        for (i, expected) in [key, key, &[65534], &[3]].into_iter().enumerate() {
            assert_eq!(
                frames[i].packet_sequences.as_deref(),
                capture.then_some(expected)
            );
            assert_eq!(frames[i].packet_timestamp, frames[i].rtp_timestamp);
        }
        for (i, item) in frames[1..].iter().enumerate() {
            assert_eq!(
                item.packet_timestamp,
                Some([u32::MAX - 1499, 1500, 4500][i])
            );
            assert_eq!(
                item.frame.get_presentation_timestamp_ns(),
                [0, 33_333_333, 66_666_666][i]
            );
            assert!(matches!(&item.frame, MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit }, ..
            } if unit.as_ref() == &source[i]));
        }
    }
}

#[test]
fn interleaved_fu_loss_discards_affected_aus_until_a_fresh_idr() {
    let source = pictures();
    let packets = interleaved_vtm(&source);
    let now = Instant::now();
    for abandon in [false, true] {
        let mut rx = interleaved_receiver(9, 1024);
        for i in [0, 1, 2, 4, 5, 6] {
            let out = rx.push_rtp(now, packets[i].clone()).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
        let lost = if abandon {
            rx.mark_abandoned(now, &[0]).unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(lost.frames.is_empty() && !lost.inband_config_updated);
        assert_eq!(rx.last_dimensions(), None);
        assert_eq!(rx.poll_timeout(), None);
        assert!(lost.rejected_packets.iter().any(|(seq, error)| {
            *seq == 1
                && matches!(
                    error,
                    RtpError::IncompleteAccessUnit(ReassemblyError::SequenceGap {
                        expected: 0,
                        received: 1
                    })
                )
        }));
        let late = rx.push_rtp(now + GAP, packets[3].clone()).unwrap();
        assert!(late.accepted_ssrc().is_none() && late.frames.is_empty());
        let next = rx
            .push_rtp(now + GAP, aggregate(4, 7500, 16, &source[0]))
            .unwrap();
        assert!(next.frames.is_empty());
        assert!(next.rejected_packets.iter().any(|(seq, _)| *seq == 3));
        let recovered = rx.finish();
        assert!(recovered.rejected_packets.is_empty());
        assert!(recovered.inband_config_updated);
        assert_eq!(recovered.frames.len(), 2);
        assert_eq!(recovered.frames[1].rtp_timestamp, Some(7500));
        assert_eq!(recovered.frames[1].frame.get_presentation_timestamp_ns(), 0);
    }
}

#[test]
fn gap_or_bad_packet_cannot_turn_an_open_au_suffix_into_a_new_idr() {
    let key = &pictures()[0];
    let now = Instant::now();
    for gap in [false, true] {
        let mut rx = interleaved_receiver(20, 1024);
        // A complete-looking IDR after a lost prefix is still a suffix.
        // The gap may have affected *both* open timestamps.
        for (seq, ts) in [(10, 100), (11, 200)] {
            let mut prefix = aggregate(seq, ts, 0, key);
            prefix.header.marker = false;
            let out = rx.push_rtp(now, prefix).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        if !gap {
            let mut bad = aggregate(12, 100, 7, key);
            bad.header.marker = false;
            bad.payload = Bytes::from_static(&[0, 0xe1, 0]);
            let out = rx.push_rtp(now, bad).unwrap();
            assert_eq!(out.rejected_packets.len(), 1);
        }
        let first = rx.push_rtp(now, aggregate(13, 200, 7, key)).unwrap();
        let first = if gap {
            assert!(first.frames.is_empty());
            rx.mark_abandoned(now, &[12]).unwrap()
        } else {
            first
        };
        // This fresh AU is interposed between the two discarded suffixes.
        let clean = rx.push_rtp(now, aggregate(14, 300, 21, key)).unwrap();
        assert!(clean.frames.is_empty() && clean.rejected_packets.is_empty());
        let second = rx.push_rtp(now, aggregate(15, 100, 14, key)).unwrap();
        for out in [first, second] {
            assert!(out.frames.is_empty());
            assert!(out.rejected_packets.iter().any(|(_, e)| matches!(
                (gap, e),
                (
                    true,
                    RtpError::IncompleteAccessUnit(ReassemblyError::SequenceGap {
                        expected: 12,
                        received: 13
                    })
                ) | (
                    false,
                    RtpError::IncompleteAccessUnit(ReassemblyError::RejectedPrefix {
                        sequence: 12
                    })
                )
            )));
        }
        let end = rx.finish();
        assert!(end.rejected_packets.is_empty());
        assert_eq!(end.frames.len(), 2);
        assert_eq!(end.frames[1].rtp_timestamp, Some(300));
    }
}

#[test]
fn a_don_gap_reports_the_original_au_before_the_discarded_suffix_at_wrap() {
    let source = pictures();
    let now = Instant::now();
    let mut rx = interleaved_receiver(9, 1024);
    let mut prefix = aggregate(u16::MAX, 9000, 0, &source[0]);
    prefix.header.marker = false;
    rx.push_rtp(now, prefix).unwrap();
    rx.push_rtp(now, aggregate(1, 9000, 7, &source[1])).unwrap();
    let out = rx.mark_abandoned(now, &[0]).unwrap();
    assert!(out.frames.is_empty());
    assert_eq!(
        out.rejected_packets
            .iter()
            .map(|(n, _)| *n)
            .collect::<Vec<_>>(),
        [u16::MAX, 1],
    );
    for (_, error) in out.rejected_packets {
        assert!(matches!(
            error,
            RtpError::IncompleteAccessUnit(ReassemblyError::SequenceGap {
                expected: 0,
                received: 1
            })
        ));
    }
    rx.push_rtp(now, aggregate(2, 12000, 10, &source[0]))
        .unwrap();
    let end = rx.finish();
    assert!(end.rejected_packets.is_empty());
    assert_eq!(end.frames.len(), 2);
    assert_eq!(end.frames[1].rtp_timestamp, Some(12000));
}

#[test]
fn a_discarded_suffix_cannot_reopen_a_gap_after_a_fresh_sequence_has_started() {
    let source = pictures();
    let now = Instant::now();
    let mut rx = interleaved_receiver(3, 1024);
    let mut prefix = aggregate(0, 9000, 0, &source[0]);
    prefix.header.marker = false;
    rx.push_rtp(now, prefix).unwrap();
    rx.push_rtp(now, aggregate(2, 12000, 10, &source[0]))
        .unwrap();
    let out = rx.mark_abandoned(now, &[1]).unwrap();
    assert!(out.frames.is_empty() && !out.rejected_packets.is_empty());
    let refresh = rx
        .push_rtp(now, aggregate(3, 15000, 17, &source[1]))
        .unwrap();
    assert_eq!(refresh.frames.len(), 2);
    assert_eq!(refresh.frames[1].rtp_timestamp, Some(12000));
    let suffix = interleaved_packet(
        4,
        9000,
        true,
        Some(6),
        VvcRtpPayload::Single(source[0].units()[6].0.clone()),
    );
    let late = rx.push_rtp(now, suffix).unwrap();
    assert_eq!(late.rejected_packets.len(), 1);
    let out = rx
        .push_rtp(now, aggregate(5, 18000, 20, &source[2]))
        .unwrap();
    assert!(out.rejected_packets.is_empty());
    assert_eq!(out.frames.len(), 1);
    assert_eq!(out.frames[0].rtp_timestamp, Some(15000));
    assert_eq!(rx.finish().frames.len(), 1);
}

#[test]
fn interleaved_source_switch_forgets_early_nals_and_preserves_negotiation() {
    let source = pictures();
    let mut rx = interleaved_receiver(9, 1024);
    rx.enable_packet_lineage();
    let now = Instant::now();
    let mut send = |ssrc, seq, index: usize, don| {
        let mut packet = aggregate(seq, u32::from(seq) * 3000, don, &source[index]);
        packet.header.ssrc = ssrc;
        rx.push_rtp(now, packet).unwrap()
    };
    assert!(send(7, 1, 0, 0).frames.is_empty());
    assert_eq!(send(7, 2, 1, 15).frames.len(), 2);
    assert_eq!(send(8, 1, 1, 0).accepted_ssrc(), Some(8));
    assert!(send(7, 3, 2, 18).accepted_ssrc().is_none());
    let missing_sets = send(8, 2, 0, 10);
    assert!(missing_sets.frames.is_empty());
    assert_eq!(missing_sets.rejected_packets.len(), 1);
    assert_eq!(missing_sets.rejected_packets[0].0, 1);
    assert_eq!(rx.last_dimensions(), None);
    let recovered = rx.finish();
    assert!(recovered.inband_config_updated && recovered.rejected_packets.is_empty());
    assert_eq!(recovered.frames.len(), 2);
    for item in recovered.frames {
        assert_eq!(item.packet_sequences.as_deref(), Some(&[2][..]));
        assert_eq!(item.rtp_timestamp, Some(6000));
    }
}

#[test]
fn interleaved_marker_can_close_at_an_equal_don_but_cannot_stall_a_later_idr() {
    let source = pictures();
    let now = Instant::now();
    let key = source[0].clone().into_nals();
    let prefix = interleaved_packet(
        1,
        9000,
        false,
        Some(0),
        VvcRtpPayload::Aggregation(key[..6].to_vec()),
    );
    let mut rx = interleaved_receiver(11, 1024);
    for packet in [
        prefix.clone(),
        aggregate(2, 12000, 6, &source[1]),
        aggregate(3, 15000, 15, &source[2]),
    ] {
        let out = rx.push_rtp(now, packet).unwrap();
        assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
    }
    // Highest DON is now 17. The suffix may still close the IDR on
    // the shared boundary at 6, even though the next AU has begun.
    let suffix = interleaved_packet(
        4,
        9000,
        true,
        Some(6),
        VvcRtpPayload::Single(key[6].clone()),
    );
    let out = rx.push_rtp(now, suffix).unwrap();
    assert!(out.rejected_packets.is_empty());
    assert_eq!(out.frames.len(), 2);
    assert_eq!(out.frames[1].rtp_timestamp, Some(9000));
    assert_eq!(rx.finish().frames.len(), 2);

    let mut rx = interleaved_receiver(11, 1024);
    for packet in [prefix, aggregate(2, 12000, 6, &source[0])] {
        let out = rx.push_rtp(now, packet).unwrap();
        assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
    }
    // A new high of 24 makes it impossible to complete the old AU
    // without overlapping the second IDR. Recover that IDR before EOF.
    let out = rx
        .push_rtp(now, aggregate(3, 15000, 22, &source[1]))
        .unwrap();
    assert!(matches!(
        out.rejected_packets.as_slice(),
        [(
            1,
            RtpError::IncompleteAccessUnit(ReassemblyError::MissingMarker { sequence: 1, .. })
        )]
    ));
    assert_eq!(out.frames.len(), 2);
    assert_eq!(out.frames[1].rtp_timestamp, Some(12000));
    assert_eq!(rx.finish().frames.len(), 1);
}

#[test]
fn interleaved_gap_reports_the_lost_delayed_au_even_if_the_next_idr_is_complete() {
    let now = Instant::now();
    let source = pictures();
    let mut rx = interleaved_receiver(20, 1024);
    for packet in [
        aggregate(41, 9000, 0, &source[0]),
        aggregate(43, 15000, 14, &source[0]),
    ] {
        let out = rx.push_rtp(now, packet).unwrap();
        assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
    }
    let out = rx.finish();
    assert!(matches!(
        out.rejected_packets.as_slice(),
        [(
            41,
            RtpError::IncompleteAccessUnit(ReassemblyError::SequenceGap {
                expected: 42,
                received: 43
            })
        )]
    ));
    assert_eq!(out.frames.len(), 2);
    assert_eq!(out.frames[1].rtp_timestamp, Some(15000));
    assert_eq!(out.frames[1].frame.get_presentation_timestamp_ns(), 0);
}

#[test]
fn interleaved_eof_rejects_unmarked_or_fragmented_tails_with_their_source_sequence() {
    let source = pictures();
    let packets = interleaved_vtm(&source);
    let now = Instant::now();
    for partial_fu in [false, true] {
        let mut rx = interleaved_receiver(100, 1024);
        let good = aggregate(42, 100, 0, &source[0]);
        let mut tail = if partial_fu {
            packets[2].clone()
        } else {
            aggregate(43, 200, 7, &source[1])
        };
        tail.header.sequence_number = 43;
        tail.header.marker = false;
        for packet in [good, tail] {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        let out = rx.finish();
        assert_eq!(out.frames.len(), 2);
        assert_eq!(out.frames[1].rtp_timestamp, Some(100));
        assert!(!out.more);
        let [(43, RtpError::IncompleteAccessUnit(reason))] = out.rejected_packets.as_slice() else {
            panic!("expected one unfinished AU, got {:?}", out.rejected_packets);
        };
        assert!(matches!(
            (partial_fu, reason),
            (
                true,
                ReassemblyError::UnfinishedFragment { sequence: 43, .. }
            ) | (false, ReassemblyError::MissingMarker { sequence: 43, .. })
        ));
        let end = rx.finish();
        assert!(end.frames.is_empty() && end.rejected_packets.is_empty() && !end.more);
    }
}

#[test]
fn unfinished_interleaved_fu_blocks_later_dependencies_at_its_own_don() {
    let source = pictures();
    let now = Instant::now();
    let trail = &source[1]
        .units()
        .iter()
        .find(|(n, _)| n.header().nal_unit_type.is_vcl())
        .unwrap()
        .0;
    for recover in [false, true] {
        let mut rx = interleaved_receiver(100, 65536);
        let mut packets = vec![
            aggregate(40, 100, 0, &source[0]),
            aggregate(41, 300, 10, &source[2]),
        ];
        if recover {
            packets.push(aggregate(42, 400, 13, &source[0]));
        }
        let seq = if recover { 43 } else { 42 };
        packets.push(interleaved_packet(
            seq,
            200,
            false,
            Some(7),
            VvcRtpPayload::Fragment(VvcFragment {
                start: true,
                end: false,
                picture_end: false,
                fu_type: trail.header().nal_unit_type,
                layer_id: trail.header().nuh_layer_id,
                tid: trail.header().nuh_temporal_id_plus1,
                data: trail.payload().slice(..10),
            }),
        ));
        for packet in packets {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        let out = rx.finish();
        let timestamps: Vec<_> = out
            .frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .map(|f| f.rtp_timestamp.unwrap())
            .collect();
        assert_eq!(timestamps, if recover { vec![100, 400] } else { vec![100] });
        assert!(matches!(out.rejected_packets.as_slice(), [
            (s, RtpError::IncompleteAccessUnit(ReassemblyError::UnfinishedFragment { sequence, .. })),
            (41, RtpError::IncompleteAccessUnit(ReassemblyError::RejectedPrefix { sequence: rejected }))
        ] if *s == seq && *sequence == seq && *rejected == seq));
        assert!(!out.more && rx.finish().frames.is_empty());
    }
}

#[test]
fn interleaved_eos_takes_effect_in_decoding_order_before_a_new_sequence() {
    let source = pictures();
    let mut rx = interleaved_receiver(20, 2048);
    let now = Instant::now();
    let eos = VvcNalUnit::decode_exact(Bytes::from_static(&[0, 0xa9])).unwrap();
    let mut first = source[0].clone().into_nals();
    first.push(eos.clone());
    // A P picture preceding EOS on the wire must still be rejected if
    // it actually follows the end of the sequence in decoding order.
    for packet in [
        aggregate(1, 3000, 8, &source[1]),
        interleaved_packet(2, 0, true, Some(0), VvcRtpPayload::Aggregation(first)),
        aggregate(3, 6000, 11, &source[0]),
    ] {
        let out = rx.push_rtp(now, packet).unwrap();
        assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
    }
    let out = rx.finish();
    assert_eq!(out.rejected_packets.len(), 1);
    assert_eq!(out.rejected_packets[0].0, 1);
    let pictures = out
        .frames
        .iter()
        .filter_map(|item| {
            if let MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } = &item.frame
            {
                Some((item.rtp_timestamp.unwrap(), unit.as_ref()))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(pictures.len(), 2);
    assert_eq!(pictures[0].0, 0);
    assert_eq!(pictures[0].1.units().last().unwrap().0, eos);
    assert_eq!(pictures[1], (6000, &source[0]));
}

fn bye(ssrc: u32) -> rtp_formats::rtcp::compound_packet::RtcpCompoundPacket {
    use rtp_formats::rtcp::{RtcpPacket, bye::RtcpByePacket, compound_packet::RtcpCompoundPacket};
    RtcpCompoundPacket::builder()
        .packet(RtcpPacket::Bye(
            RtcpByePacket::builder()
                .ssrc(99)
                .ssrc(ssrc)
                .build()
                .unwrap(),
        ))
        .build_reduced()
        .unwrap()
}

#[test]
fn matching_bye_drains_once_in_batches_without_closing_the_track() {
    let key = &pictures()[0];
    let now = Instant::now();
    let mut rx = interleaved_receiver(1024, 64 * 1024);
    assert!(rx.on_rtcp_bye(now, &bye(7)).is_none());
    for seq in 0..70 {
        let packet = aggregate(seq, u32::from(seq) * 3000, seq * 7, key);
        let out = rx.push_rtp(now, packet).unwrap();
        assert!(out.rejected_packets.is_empty() && out.frames.is_empty());
    }
    assert!(rx.on_rtcp_bye(now, &bye(8)).is_none());
    let mut out = rx.on_rtcp_bye(now, &bye(7)).unwrap();
    assert!(out.more);
    let mut frames = Vec::new();
    loop {
        assert!(out.rejected_packets.is_empty());
        frames.extend(out.frames);
        assert!(rx.on_rtcp_bye(now, &bye(7)).is_none());
        if !out.more {
            break;
        }
        assert_eq!(rx.poll_timeout(), Some(now));
        out = rx.poll_watchdog(now).unwrap();
    }
    assert_eq!(frames.len(), 71);
    assert_eq!(frames.last().unwrap().rtp_timestamp, Some(69 * 3000));
    assert_eq!(rx.poll_timeout(), None);
    let mut packet = aggregate(70, 210_000, 490, key);
    let late = rx.push_rtp(now, packet.clone()).unwrap();
    assert!(late.accepted_ssrc().is_none() && late.frames.is_empty());
    packet.header.ssrc = 8;
    assert_eq!(rx.push_rtp(now, packet).unwrap().accepted_ssrc(), Some(8));
    assert!(rx.on_rtcp_bye(now, &bye(7)).is_none());
    assert_eq!(rx.on_rtcp_bye(now, &bye(8)).unwrap().frames.len(), 2);
    assert!(rx.finish().frames.is_empty());
}

#[test]
fn matching_bye_finishes_before_a_replacement_source_can_publish() {
    let key = &pictures()[0];
    let now = Instant::now();
    for live in [false, true] {
        let mut rx = interleaved_receiver(1024, 64 * 1024);
        rx.enable_packet_lineage();
        for seq in 0..70 {
            let out = rx
                .push_rtp(now, aggregate(seq, u32::from(seq) * 3000, seq * 7, key))
                .unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        let first = rx.on_rtcp_bye(now, &bye(7)).unwrap();
        assert!(first.more);
        assert_eq!(first.frames.len(), 33);
        let mut frames = first.frames;
        // Deliberately reuse both the sequence and timestamp of an old AU.
        let mut replacement = aggregate(65, 65 * 3000, 0, key);
        replacement.header.ssrc = 8;
        let mut out = rx.push_rtp(now, replacement).unwrap();
        assert_eq!(out.accepted_ssrc(), Some(8));
        loop {
            assert!(out.frames.len() <= 33 && out.rejected_packets.is_empty());
            frames.extend(out.frames);
            if !out.more {
                break;
            }
            out = if live {
                assert_eq!(rx.poll_timeout(), Some(now));
                rx.poll_watchdog(now).unwrap()
            } else {
                rx.finish()
            };
        }
        if live {
            frames.extend(rx.on_rtcp_bye(now, &bye(8)).unwrap().frames);
        }
        let video: Vec<_> = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .collect();
        assert_eq!(video.len(), 71);
        for (i, f) in video[..70].iter().enumerate() {
            assert_eq!(f.rtp_timestamp, Some(i as u32 * 3000));
            assert_eq!(f.packet_sequences.as_deref(), Some([i as u16].as_slice()));
        }
        assert_eq!(video[70].rtp_timestamp, Some(65 * 3000));
        assert_eq!(
            video[70].frame.get_presentation_timestamp_ns(),
            video[69].frame.get_presentation_timestamp_ns()
        );
        assert!(rx.finish().frames.is_empty());
    }
}

#[test]
fn interleaved_large_release_resumes_without_new_input_in_live_and_eof_batches() {
    let key = &pictures()[0];
    let now = Instant::now();
    for eof in [false, true] {
        let mut rx = interleaved_receiver(1024, 64 * 1024);
        for seq in 0..70 {
            let out = rx
                .push_rtp(now, aggregate(seq, u32::from(seq) * 3000, seq * 7, key))
                .unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        let mut out = if eof {
            rx.finish()
        } else {
            rx.push_rtp(now, aggregate(70, 210_000, 2000, key)).unwrap()
        };
        assert!(out.more);
        let mut timestamps = Vec::new();
        loop {
            assert!(out.rejected_packets.is_empty());
            timestamps.extend(
                out.frames
                    .into_iter()
                    .filter(|item| matches!(item.frame, MediaFrame::Video { .. }))
                    .map(|item| item.rtp_timestamp.unwrap()),
            );
            if !out.more {
                break;
            }
            if eof {
                out = rx.finish();
            } else {
                assert_eq!(rx.poll_timeout(), Some(now));
                out = rx.poll_watchdog(now).unwrap();
            }
        }
        assert_eq!(timestamps, (0..70).map(|i| i * 3000).collect::<Vec<_>>());
        assert_eq!(rx.poll_timeout(), None);
        assert_eq!(rx.finish().frames.len(), usize::from(!eof));
        assert!(rx.finish().frames.is_empty());
    }
}

#[test]
fn declarative_fmtp_ignores_receiver_limits_but_not_ssrc_specific_parameter_sets() {
    const DECLARATION: &str = "profile-id=1;level-id=51;sprop-sublayer-id=0;recv-sublayer-id=6;recv-ols-id=256;max-recv-level-id=16;max-lsr=1;max-fps=3000;depack-buf-cap=1";
    assert!(
        RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, Some(DECLARATION))
            .is_err()
    );
    let select = |offers: &str, attrs: &str| {
        let sdp = Sdp::reader()
            .read_from(&format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
                 m=video 0 RTP/AVP {offers}\r\na=rtpmap:117 H266/90000\r\n\
                 a=ssrc:7 cname:camera\r\n{attrs}"
            ))
            .unwrap();
        RtpTrackSpec::select(&sdp.media_description[0])
    };
    let declaration = format!("a=fmtp:117 {DECLARATION}\r\n");
    let spec = select("117", &declaration).unwrap().unwrap();
    assert_eq!(spec.map.payload_type, 117);
    assert_eq!(spec.fmtp.as_ref().unwrap().params, DECLARATION);
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    let key = &pictures()[0];
    let frames: Vec<_> = packetize(&mut tx, key, 0)
        .into_iter()
        .flat_map(|packet| {
            rx.push_rtp(Instant::now(), packet)
                .unwrap()
                .into_media_frames()
        })
        .collect();
    assert!(
        matches!(frames.as_slice(), [MediaFrame::VideoConfig { .. }, MediaFrame::Video {
        payload: VideoFrameUnit::Vvc { unit }, ..
    }] if unit.as_ref() == key)
    );

    let sets = RtpVvcFmtp {
        sprop_sps: vec![key.config().sps().clone()],
        sprop_pps: vec![key.config().pps().clone()],
        ..Default::default()
    };
    assert!(sets.to_declarative_video_config().unwrap().is_some());
    let source = format!("a=ssrc:7 fmtp:117 {sets}\r\n");
    for attrs in [&source, &format!("{declaration}{source}")] {
        let err = select("117", attrs).unwrap_err();
        assert!(matches!(err, RtpAdapterError::InvalidPayload(_)));
        assert!(matches!(
            find_source::<RtpError>(&err),
            Some(RtpError::VvcConfiguration("source-specific fmtp"))
        ));
        assert!(!format!("{err:?}").contains("sprop-sps"));
    }
    let fallback = select("117 118", &format!("{source}a=rtpmap:118 H266/90000\r\n"))
        .unwrap()
        .unwrap();
    assert_eq!(fallback.map.payload_type, 118);
    assert!(fallback.fmtp.is_none());
}

#[test]
fn selected_independent_vtm_ols_and_slice_first_share_the_wire_declaration() {
    for (input, ols, tid, layer, count) in [(VTM_OLS, 1, 0, 3, 3), (VTM_SPATIAL, 0, 4, 0, 5)] {
        let pictures = projected(input, ols, tid);
        assert_eq!(pictures.len(), count);
        let cfg = pictures[0].config();
        assert_eq!(cfg.layer_id().get(), layer);
        for order in [
            VvcSendMode::IN_ORDER,
            VvcSendMode::slice_first(1 << 16).unwrap(),
        ] {
            let mode = order
                .with_ols_id(ols)
                .unwrap()
                .with_sublayer_id(tid)
                .unwrap();
            let params = RtpVvcFmtp::from_config(cfg, mode).unwrap();
            assert_eq!(params.sprop_ols_id, Some(ols));
            assert_eq!(params.sprop_sublayer_id, Some(tid));
            assert_eq!(params.sprop_vps.as_slice(), [cfg.vps().unwrap().clone()]);
            assert_eq!(
                params.declarative_binding().unwrap().send_mode().unwrap(),
                mode
            );
            let spec = declared_track(&params);
            let mut sender = spec.packetizer(7, MTU).unwrap();
            let mut rx = receiver(&spec);
            let mut frames = Vec::new();
            let mut timestamps = Vec::new();
            for (i, au) in pictures.iter().enumerate() {
                let mut packets = packetize(&mut sender, au, i as u64 * 33_333_333);
                timestamps.push(packets[0].header.timestamp);
                assert_eq!(packets.iter().filter(|p| p.header.marker).count(), 1);
                assert!(packets.last().unwrap().header.marker);
                if packets.len() > 2 {
                    packets.swap(1, 2);
                }
                for packet in packets {
                    let wire = packet.encode_to_bytes().unwrap();
                    assert!(wire.len() <= MTU);
                    let out = rx
                        .push_rtp(
                            Instant::now(),
                            RtpTrivialPacket::decode_exact(wire).unwrap(),
                        )
                        .unwrap();
                    assert!(
                        out.rejected_packets.is_empty(),
                        "{:?}",
                        out.rejected_packets
                    );
                    frames.extend(out.frames);
                }
            }
            let end = rx.finish();
            assert!(
                end.rejected_packets.is_empty(),
                "{:?}",
                end.rejected_packets
            );
            frames.extend(end.frames);
            let decoded: Vec<_> = frames
                .iter()
                .filter_map(|f| match &f.frame {
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Vvc { unit },
                        ..
                    } => Some((unit, f.rtp_timestamp)),
                    _ => None,
                })
                .collect();
            assert_eq!(decoded.len(), count);
            for (i, (au, ts)) in decoded.iter().enumerate() {
                assert_eq!(*ts, Some(timestamps[i]));
                assert_eq!(au.operating_point().ols_index(), ols);
                assert_eq!(au.operating_point().highest_tid(), tid);
                assert_eq!(au.layer_id().get(), layer);
                assert_eq!(au.units(), pictures[i].units());
            }
        }
    }
}

#[test]
fn vps_only_selection_survives_bad_opi_wrong_layer_replacement_and_source_switch() {
    let source = projected(VTM_OLS, 1, 0);
    let other = projected(VTM_OLS, 0, 0);
    let spatial = projected(VTM_SPATIAL, 0, 4);
    let mode = VvcSendMode::IN_ORDER.with_ols_id(1).unwrap();
    let mut params = RtpVvcFmtp::from_config(source[0].config(), mode).unwrap();
    assert!(RtpVvcFmtp::from_config(other[0].config(), mode).is_err());
    assert!(RtpVvcFmtp::from_config(spatial[0].config(), mode).is_err()); // OLS 1 needs both layers
    for id in [0, 2, 256] {
        let mut wrong = params.clone();
        wrong.sprop_ols_id = Some(id);
        assert!(wrong.declarative_binding().is_err());
    }
    params.sprop_sps.clear();
    params.sprop_pps.clear();
    let binding = params.declarative_binding().unwrap();
    assert!(binding.config().is_none());
    assert_eq!(binding.ols_id(), Some(1));
    for altered in [
        RtpVvcFmtp {
            level_id: Some(16),
            ..params.clone()
        },
        RtpVvcFmtp {
            profile_id: Some(2),
            ..params.clone()
        },
        RtpVvcFmtp {
            tier_flag: Some(true),
            ..params.clone()
        },
        RtpVvcFmtp {
            sub_profile_id: vec![0x01020304],
            ..params.clone()
        },
        RtpVvcFmtp {
            interop_constraints: "interop-constraints=AA=="
                .parse::<RtpVvcFmtp>()
                .unwrap()
                .interop_constraints,
            ..params.clone()
        },
    ] {
        assert!(altered.declarative_binding().is_err());
    }
    let mut altered = params.clone();
    altered.sprop_vps = vec![spatial[0].config().vps().unwrap().clone()];
    assert!(altered.declarative_binding().is_err());
    let spec = declared_track(&params);
    let mut tx = spec.packetizer(7, MTU).unwrap();
    assert!(tx.begin_frame(picture(&other[0], 0)).is_err());
    assert!(!tx.has_pending());
    assert!(!packetize(&mut tx, &source[0], 0).is_empty());

    // Supply SPS/PPS in-band. Neither an OPI nor an in-band VPS is
    // necessary when sprop-ols-id and sprop-vps bind layer 3.
    let mut valid = source[0].clone().into_nals();
    valid.retain(|n| {
        !matches!(
            n.header().nal_unit_type,
            VvcNaluType::VpsNut | VvcNaluType::OpiNut
        )
    });
    let mut wrong_opi = valid.clone();
    wrong_opi.insert(1, other[0].units()[1].0.clone());
    let mut wrong_vps = valid.clone();
    wrong_vps.insert(1, spatial[0].config().vps().unwrap().clone());
    let mut rx = receiver(&spec);
    for (seq, (ssrc, units, accepted)) in (0u16..).zip([
        (7, wrong_opi, false),
        (7, other[0].clone().into_nals(), false),
        (7, wrong_vps, false),
        (7, valid.clone(), true),
        (8, valid, true),
    ]) {
        let mut packet = interleaved_packet(
            seq,
            u32::from(seq) * 3000,
            true,
            None,
            VvcRtpPayload::Aggregation(units),
        );
        packet.header.ssrc = ssrc;
        let out = rx.push_rtp(Instant::now(), packet).unwrap();
        if accepted {
            assert!(
                out.rejected_packets.is_empty(),
                "{:?}",
                out.rejected_packets
            );
            assert!(
                out.frames
                    .iter()
                    .any(|f| matches!(&f.frame, MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit }, ..
            } if unit.operating_point().ols_index() == 1 && unit.layer_id().get() == 3))
            );
        } else {
            assert_eq!(out.rejected_packets.len(), 1);
            assert!(!out.inband_config_updated && out.frames.is_empty());
        }
    }
}

#[test]
fn selected_temporal_ceiling_rejects_real_fu_without_consuming_the_next_sequence() {
    let source = assemble(VVENC_B);
    for (i, expected) in [0, 3, 4, 5].into_iter().enumerate() {
        assert_eq!(source[i].temporal_id(), expected);
    }
    let params = RtpVvcFmtp::from_config(
        source[0].config(),
        VvcSendMode::IN_ORDER.with_sublayer_id(3).unwrap(),
    )
    .unwrap();
    let spec = declared_track(&params);
    let mut sender = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    let mut expected_seq = None;
    let mut accepted = Vec::new();
    for (i, index) in [0, 1, 3, 0].into_iter().enumerate() {
        let timestamp = i as u64 * 33_333_333;
        if index == 3 {
            assert!(
                sender
                    .begin_frame(picture(&source[index], timestamp))
                    .is_err()
            );
            assert!(!sender.has_pending());
            continue;
        }
        let packets = packetize(&mut sender, &source[index], timestamp);
        if let Some(seq) = expected_seq {
            assert_eq!(packets[0].header.sequence_number, seq);
        }
        expected_seq = Some(
            packets
                .last()
                .unwrap()
                .header
                .sequence_number
                .wrapping_add(1),
        );
        for packet in packets {
            let out = rx.push_rtp(Instant::now(), packet).unwrap();
            assert!(out.rejected_packets.is_empty());
            accepted.extend(out.frames);
        }
    }
    accepted.extend(rx.finish().frames);
    let tids = accepted.into_iter().filter_map(|frame| {
        let MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit },
            ..
        } = frame.frame
        else {
            return None;
        };
        assert_eq!(unit.operating_point().highest_tid(), 3);
        Some(unit.temporal_id())
    });
    assert!(tids.eq([0, 3, 0]));

    // A peer ignoring the declaration can still send a valid high-TID FU
    // train. Only the complete rejected picture must fail, then IDR recovers.
    let mut unbound = declared_track(&RtpVvcFmtp::default())
        .packetizer(7, MTU)
        .unwrap();
    for with_config in [false, true] {
        let mut rx = if with_config {
            receiver(&spec)
        } else {
            receiver(&declared_track(&RtpVvcFmtp {
                sprop_sublayer_id: Some(3),
                ..Default::default()
            }))
        };
        let mut accepted = Vec::new();
        for (i, index) in [0, 3, 0].into_iter().enumerate() {
            let packets = packetize(&mut unbound, &source[index], i as u64 * 33_333_333);
            if index == 3 {
                assert!(
                    packets
                        .iter()
                        .any(|p| matches!(payload(p), VvcRtpPayload::Fragment(_)))
                );
            }
            let mut rejected = Vec::new();
            let mut frames = Vec::new();
            for packet in packets {
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                rejected.extend(out.rejected_packets);
                frames.extend(out.frames);
            }
            if index == 3 {
                assert!(frames.is_empty());
                assert!(matches!(
                    rejected.as_slice(),
                    [(_, RtpError::VvcConfiguration(_))]
                ));
            } else {
                assert!(rejected.is_empty());
                accepted.extend(frames);
            }
        }
        accepted.extend(rx.finish().frames);
        assert_eq!(
            accepted
                .iter()
                .filter(|f| f.frame.is_video_key_frame())
                .count(),
            2
        );
    }
}

#[test]
fn opi_zero_applies_to_later_pictures_and_an_unsent_restart_cannot_lift_it() {
    let source = pictures();
    let keys = [0x42, 0x4a].map(|opi| {
        let mut units = source[0].clone().into_nals();
        units.insert(1, VvcNalUnit::decode_exact(&[0, 0x61, opi][..]).unwrap());
        VvcAccessUnit::try_new(None, units).unwrap()
    });
    let selected = VvcSendMode::IN_ORDER.with_sublayer_id(0).unwrap();
    for mode in [
        selected,
        VvcSendMode::IN_ORDER,
        VvcSendMode::slice_first(65_536).unwrap(),
    ] {
        let spec = declared_track(&RtpVvcFmtp::from_config(source[0].config(), mode).unwrap());
        let mut sender = spec.packetizer(7, MTU).unwrap();
        let initial = packetize(&mut sender, &keys[0], 0);
        assert!(sender.begin_frame(picture(&source[1], 10_000_000)).is_err());
        sender.begin_frame(picture(&keys[1], 20_000_000)).unwrap();
        sender.cancel_pending();
        assert!(sender.begin_frame(picture(&source[1], 30_000_000)).is_err());
        let restart = packetize(&mut sender, &keys[1], 40_000_000);
        assert_eq!(
            restart[0].header.sequence_number,
            initial
                .last()
                .unwrap()
                .header
                .sequence_number
                .wrapping_add(1)
        );
        let next = packetize(&mut sender, &source[1], 50_000_000);
        assert!(!next.is_empty());
        let mut rx = receiver(&spec);
        let mut delivered = 0;
        for packet in initial.into_iter().chain(restart).chain(next) {
            let out = rx.push_rtp(Instant::now(), packet).unwrap();
            assert!(out.rejected_packets.is_empty(), "{mode:?}");
            delivered += out
                .frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .count();
        }
        let tail = rx.finish();
        assert!(!tail.more && tail.rejected_packets.is_empty());
        delivered += tail
            .frames
            .iter()
            .filter(|f| !f.frame.is_sequence_header())
            .count();
        assert_eq!(delivered, 3, "{mode:?}");
    }

    let spec = declared_track(&RtpVvcFmtp::from_config(source[0].config(), selected).unwrap());
    let mut rx = receiver(&spec);
    for (i, unit) in [&keys[0], &source[1], &keys[1], &source[1]]
        .into_iter()
        .enumerate()
    {
        let packet = interleaved_packet(
            i as u16,
            i as u32 * 3000,
            true,
            None,
            VvcRtpPayload::Aggregation(unit.clone().into_nals()),
        );
        let out = rx.push_rtp(Instant::now(), packet).unwrap();
        if i == 1 {
            assert!(out.frames.is_empty() && !out.inband_config_updated);
            assert!(matches!(
                out.rejected_packets.as_slice(),
                [(1, RtpError::Vvc(_))]
            ));
        } else {
            assert!(out.rejected_packets.is_empty());
            assert!(
                out.frames
                    .iter()
                    .any(|f| matches!(&f.frame, MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit }, ..
            } if unit.operating_point().htid_plus1() == u8::from(i != 0)))
            );
        }
    }
}

#[test]
fn late_opi_settles_after_the_last_don_group_or_reports_the_original_sequence() {
    let d = include_bytes!("../../../codec/vvc/tests/vvenc-cra.vvc");
    let low = &[0, 0, 0, 1, 0, 0x61, 0x4a][..];
    let high = &[0, 0, 0, 1, 0, 0x61, 0x6a][..];
    let idr = &d[..480];
    let cra = &d[2540..3083];
    let low_cra = [low, cra].concat();
    let high_cra = [high, cra].concat();
    for interleaved in [false, true] {
        // A late CRA can replace the inherited OPI. A new IDR starts
        // another CVS and must not be blamed for the preceding RADL.
        for (last, resolves) in [
            (None, false),
            (Some(&high_cra[..]), true),
            (Some(idr), false),
        ] {
            let spec = declared_track(&RtpVvcFmtp {
                sprop_sublayer_id: Some(4),
                sprop_max_don_diff: interleaved.then_some(1),
                sprop_depack_buf_bytes: interleaved.then_some(8192),
                ..Default::default()
            });
            let mut rx = receiver(&spec);
            let mut groups = vec![idr, &low_cra, idr, &d[480..761]];
            groups.extend(last);
            let mut don = 65532u16;
            let mut pictures = 0;
            let mut rejected = Vec::new();
            let expected = groups.len();
            for (i, bytes) in groups.into_iter().enumerate() {
                let stream = VvcAnnexB::decode_exact(bytes).unwrap();
                let units: Vec<_> = stream.units().iter().map(|r| r.nal.clone()).collect();
                let count = units.len() as u16;
                let payload = if count == 1 {
                    VvcRtpPayload::Single(units[0].clone())
                } else {
                    VvcRtpPayload::Aggregation(units)
                };
                let packet = interleaved_packet(
                    100 + i as u16,
                    i as u32 * 3000,
                    true,
                    interleaved.then_some(don),
                    payload,
                );
                don = don.wrapping_add(count);
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                rejected.extend(out.rejected_packets);
                pictures += out
                    .frames
                    .iter()
                    .filter(|f| !f.frame.is_sequence_header())
                    .count();
            }
            let tail = rx.finish();
            assert!(!tail.more);
            rejected.extend(tail.rejected_packets);
            pictures += tail
                .frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .count();
            assert_eq!(pictures, expected);
            if resolves {
                assert!(rejected.is_empty(), "{rejected:?}");
            } else {
                assert!(
                    matches!(rejected.as_slice(), [(103, RtpError::Vvc(_))]),
                    "{rejected:?}"
                );
            }
            assert!(rx.finish().rejected_packets.is_empty());
        }
    }
}

#[test]
fn a_lower_sdp_level_limits_both_configuration_updates_and_received_pictures() {
    let key = &pictures()[0];
    let cfg = key.config();
    let mut restriction = RtpVvcFmtp::try_from(cfg).unwrap();
    // The independent VTM SPS has two prefix bytes, profile/tier, then general_level_idc.
    // Negotiate level 2.1 instead of 3.1 while keeping the original IDR at 3.1.
    let mut data = cfg.sps().payload().to_vec();
    assert_eq!(data[3], 51);
    data[3] = 35;
    restriction.sprop_sps[0] = VvcNalUnit::try_new(cfg.sps().header(), data.into()).unwrap();
    restriction.level_id = Some(35);
    let restricted = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some(&restriction.to_string()),
    )
    .unwrap();
    let mut tx = restricted.packetizer(7, MTU).unwrap();
    let error = tx
        .cache_config(MediaFrame::VideoConfig {
            config: Box::new(cfg.clone().into()),
            timestamp_nano: 0,
            layer_id: None,
        })
        .unwrap_err();
    assert!(matches!(
        find_source::<RtpError>(&error),
        Some(RtpError::VvcConfiguration(_))
    ));
    assert!(!tx.has_pending());
    let mut rx = receiver(&restricted);
    let default = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut sender = default.packetizer(7, MTU).unwrap();
    let mut failures = Vec::new();
    for packet in packetize(&mut sender, key, 0) {
        let out = rx.push_rtp(Instant::now(), packet).unwrap();
        assert!(!out.inband_config_updated && out.frames.is_empty());
        failures.extend(out.rejected_packets);
    }
    assert!(matches!(
        failures.as_slice(),
        [(_, RtpError::VvcConfiguration(_))]
    ));
}

#[test]
fn ordered_padding_uses_a_slot_without_contributing_to_the_vvc_picture() {
    let now = Instant::now();
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    rx.enable_packet_lineage();
    let mut packets = packetize(&mut tx, &pictures()[0], 0);
    assert!(packets.len() >= 3);
    let mut expected = Vec::new();
    for (i, packet) in packets.iter_mut().enumerate() {
        let seq = (i as u16)
            .wrapping_add(u16::MAX)
            .wrapping_add(u16::from(i > 0));
        expected.push(seq);
        packet.header.sequence_number = seq;
        packet.header.origins = PacketOrigins::single(i as u64 + 10);
    }
    let mut header = packets[0].header.clone();
    header.sequence_number = 0;
    header.timestamp = header.timestamp.wrapping_add(10);
    header.origins = PacketOrigins::single(1);
    packets.insert(
        1,
        RtpTrivialPacket::new(header, Bytes::new()).with_padding(4),
    );
    let mut frames = Vec::new();
    for packet in packets {
        let out = rx.push_rtp(now, packet).unwrap();
        assert_eq!(out.accepted_ssrc(), Some(7));
        assert!(out.discontinuity.is_none() && out.rejected_packets.is_empty());
        frames.extend(out.frames);
    }
    assert_eq!(frames.len(), 2);
    let contributors: Vec<_> = (10..10 + expected.len() as u64).collect();
    for frame in frames {
        assert_eq!(frame.packet_sequences.as_deref(), Some(expected.as_slice()));
        assert_eq!(frame.origins.units(), contributors);
    }
}

#[test]
fn three_vtm_aus_preserve_pts_and_nals_across_fragmentation_reordering_and_wrap() {
    let pictures = pictures();
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    let now = Instant::now();
    let origin = 123_456_789;
    rx.set_timestamp_offset_ns(origin);
    let mut next_sequence = None;
    let mut rebased_seq = u16::MAX - 2;
    let mut next_unit = 90_u64;
    let mut first_ts = None;
    for (i, au) in pictures.iter().enumerate() {
        let pts = [0, 33_333_333, 66_666_667][i];
        let mut packets = packetize(&mut tx, au, 1_000_000_000 + pts);
        let timestamp = packets[0].header.timestamp;
        let ticks = (i * 3_000) as u32;
        assert_eq!(
            timestamp.wrapping_sub(*first_ts.get_or_insert(timestamp)),
            ticks
        );
        let rebased_ts = (u32::MAX - 1_499).wrapping_add(ticks);
        let total = packets.len();
        let expected: Vec<_> = (next_unit..next_unit + total as u64).collect();
        next_unit += total as u64;
        let mut picture_ends = 0;
        for (index, packet) in packets.iter_mut().enumerate() {
            let h = &mut packet.header;
            assert_eq!(h.payload_type(), 117);
            assert_eq!(h.ssrc, 7);
            assert_eq!(h.timestamp, timestamp);
            assert_eq!(h.marker, index + 1 == total);
            assert_eq!(
                h.sequence_number,
                *next_sequence.get_or_insert(h.sequence_number)
            );
            next_sequence = Some(h.sequence_number.wrapping_add(1));
            h.sequence_number = rebased_seq;
            h.timestamp = rebased_ts;
            rebased_seq = rebased_seq.wrapping_add(1);
            let raw = packet.encode_to_bytes().unwrap();
            assert!(raw.len() <= MTU);
            *packet = RtpTrivialPacket::decode_exact(raw).unwrap();
            packet.header.origins = PacketOrigins::single(expected[index]);
            if let VvcRtpPayload::Fragment(fu) = payload(packet)
                && fu.picture_end
            {
                assert!(fu.end && fu.fu_type.is_vcl());
                // VTM emits a suffix SEI after the last slice.
                assert!(!packet.header.marker);
                picture_ends += 1;
            }
        }
        if i == 0 {
            assert_eq!(picture_ends, 1);
            packets.swap(1, 2);
        }
        for (index, packet) in packets.into_iter().enumerate() {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.rejected_packets.is_empty() && out.rejected_units.is_empty());
            if index + 1 != total {
                assert!(out.frames.is_empty());
                continue;
            }
            assert_eq!(out.inband_config_updated, i == 0);
            assert_eq!(out.frames.len(), if i == 0 { 2 } else { 1 });
            if i == 0 {
                assert!(out.frames[0].origins.units().is_empty());
                let MediaFrame::VideoConfig {
                    config,
                    timestamp_nano,
                    ..
                } = &out.frames[0].frame
                else {
                    panic!()
                };
                assert!(
                    matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == au.config())
                );
                assert_eq!(*timestamp_nano, origin);
            }
            let item = out.frames.last().unwrap();
            assert_eq!(item.origins.units(), expected.as_slice());
            assert_eq!(item.rtp_timestamp, Some(rebased_ts));
            assert_eq!(item.packet_timestamp, Some(rebased_ts));
            assert_eq!(item.frame.is_video_key_frame(), i == 0);
            assert_eq!(
                item.frame.get_presentation_timestamp_ns(),
                origin + u64::from(ticks) * 1_000_000_000 / 90_000
            );
            assert!(
                matches!(&item.frame, MediaFrame::Video { payload: VideoFrameUnit::Vvc { unit }, .. } if unit.as_ref() == au)
            );
        }
    }
    assert_eq!(rx.last_dimensions(), Some((128, 96)));
    assert!(rx.finish().frames.is_empty());
}

#[test]
fn losing_a_middle_vcl_fragment_commits_neither_config_nor_clock_and_next_idr_recovers() {
    let key = &pictures()[0];
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut damaged = packetize(&mut tx, key, 0);
    let lost = damaged.iter().position(|packet| matches!(
        payload(packet), VvcRtpPayload::Fragment(fu) if fu.fu_type.is_vcl() && !fu.start && !fu.end
    )).unwrap();
    let missing = damaged.remove(lost);
    let recovery = packetize(&mut tx, key, 1_000_000_000);
    for abandon in [false, true] {
        let mut rx = receiver(&spec);
        let now = Instant::now();
        for packet in &damaged {
            let out = rx.push_rtp(now, packet.clone()).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
        let out = if abandon {
            rx.mark_abandoned(now, &[missing.header.sequence_number])
                .unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(out.frames.is_empty() && !out.inband_config_updated);
        assert!(out.rejected_packets.iter().any(|(_, error)| matches!(
            find_source::<ReassemblyError>(error),
            Some(ReassemblyError::SequenceGap { expected, .. }) if *expected == missing.header.sequence_number
        )));
        assert_eq!(rx.last_dimensions(), None);
        assert!(rx.poll_timeout().is_none());
        assert!(
            rx.push_rtp(now + GAP, missing.clone())
                .unwrap()
                .accepted_ssrc()
                .is_none()
        );
        let frames = recovery
            .iter()
            .flat_map(|p| {
                let out = rx.push_rtp(now + GAP, p.clone()).unwrap();
                assert!(out.rejected_packets.is_empty());
                out.into_media_frames()
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(frames.as_slice(), [MediaFrame::VideoConfig { .. }, MediaFrame::Video {payload: VideoFrameUnit::Vvc {unit}, ..}] if unit.as_ref() == key)
        );
        assert_eq!(frames[1].get_presentation_timestamp_ns(), 0);
    }
}

#[test]
fn losing_an_aps_prefix_after_a_marker_requires_a_self_contained_idr() {
    let pictures = pictures();
    let key = pictures[0].clone().into_nals();
    let mut delta = pictures[1].clone().into_nals();
    // VTM's first prefix APS is LMCS 0. Replace its contents under the same
    // ID, so that using the cached APS would silently decode a different picture.
    let mut data = key[3].payload().to_vec();
    *data.last_mut().unwrap() ^= 4;
    let replacement = VvcNalUnit::try_new(key[3].header(), data.into()).unwrap();
    assert_eq!(replacement.parameter_set_id(), Some(0));
    assert_eq!(
        replacement.header().nal_unit_type,
        VvcNaluType::PrefixApsNut
    );
    delta.insert(1, replacement.clone());
    let changed =
        VvcAccessUnit::try_new(Some(pictures[0].config().clone()), delta.clone()).unwrap();
    assert!(changed.config().aps().contains(&replacement));
    assert_ne!(changed.config(), pictures[0].config());

    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let ap = |seq, timestamp, marker, nals: &[VvcNalUnit]| {
        let header = RtpHeaderBuilder::new(spec.map.payload_type.try_into().unwrap())
            .ssrc(7)
            .sequence_number(seq)
            .timestamp(timestamp)
            .build();
        let [mut packet]: [RtpTrivialPacket; 1] = VvcPacketizer::default()
            .packetize(&header, 1400, nals)
            .unwrap()
            .try_into()
            .unwrap();
        assert!(matches!(payload(&packet), VvcRtpPayload::Aggregation(_)));
        packet.header.marker = marker;
        packet
    };
    let now = Instant::now();
    let start = |rx: &mut RtpIngestTrackEngine| {
        let initial = rx.push_rtp(now, ap(1, 3_000, true, &key)).unwrap();
        assert_eq!(initial.frames.len(), 2);
        let waiting = rx.push_rtp(now, ap(3, 6_000, true, &delta[2..])).unwrap();
        assert!(waiting.frames.is_empty() && waiting.rejected_packets.is_empty());
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
    };
    let missing = ap(2, 6_000, false, &delta[..2]);
    // A repair before the deadline still reaches the very same assembly window.
    let mut repaired = receiver(&spec);
    start(&mut repaired);
    let delivered = repaired.push_rtp(now, missing.clone()).unwrap();
    assert!(delivered.inband_config_updated);
    assert!(matches!(delivered.into_media_frames().as_slice(),
        [MediaFrame::VideoConfig { .. }, MediaFrame::Video { payload: VideoFrameUnit::Vvc {unit}, .. }]
        if unit.as_ref() == &changed));
    for abandon in [false, true] {
        let mut rx = receiver(&spec);
        start(&mut rx);
        let out = if abandon {
            rx.mark_abandoned(now, &[2]).unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(out.frames.is_empty() && !out.inband_config_updated);
        assert!(out.rejected_packets.iter().any(|(_, error)| matches!(
            find_source::<ReassemblyError>(error),
            Some(ReassemblyError::SequenceGap {
                expected: 2,
                received: 3
            })
        )));
        assert!(rx.poll_timeout().is_none());
        let later = now + GAP;
        assert!(
            rx.push_rtp(later, missing.clone())
                .unwrap()
                .accepted_ssrc()
                .is_none()
        );
        let dependent = rx
            .push_rtp(later, ap(4, 9_000, true, &pictures[2].clone().into_nals()))
            .unwrap();
        assert!(dependent.frames.is_empty() && !dependent.rejected_packets.is_empty());
        // A nominal IDR missing its parameter sets cannot clear recovery.
        let bare = rx.push_rtp(later, ap(5, 12_000, true, &key[5..])).unwrap();
        assert!(bare.frames.is_empty() && !bare.rejected_packets.is_empty());
        let recovered = rx.push_rtp(later, ap(6, 15_000, true, &key)).unwrap();
        assert!(recovered.rejected_packets.is_empty());
        let video = &recovered.frames.last().unwrap().frame;
        assert_eq!(video.get_presentation_timestamp_ns(), 133_333_333);
        assert!(matches!(video, MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit }, ..
        } if unit.as_ref() == &pictures[0]));
    }
}

#[test]
fn suffix_aps_is_inherited_only_after_the_whole_picture_has_been_handed_off() {
    let mut source = pictures().into_iter();
    let mut first = source.next().unwrap().into_nals();
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        first[3].payload().clone(),
    )
    .unwrap();
    first.push(suffix.clone());
    let first = VvcAccessUnit::try_new(None, first).unwrap();
    let second = VvcAccessUnit::try_new(
        Some(first.config_after_picture().unwrap()),
        source.next().unwrap().into_nals(),
    )
    .unwrap();
    assert!(!first.config().aps().contains(&suffix));
    assert!(second.config().aps().contains(&suffix));
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    for partial in [false, true] {
        let mut tx = spec.packetizer(7, MTU).unwrap();
        let mut next = tx.alloc_sequence().wrapping_add(1);
        tx.begin_frame(picture(&first, 0)).unwrap();
        if partial {
            let packet = take_packets(&mut tx, 1, MTU, Some(0)).remove(0);
            assert_eq!(packet.header.sequence_number, next);
            assert!(!packet.header.marker);
            next = next.wrapping_add(1);
        }
        assert!(tx.has_pending());
        tx.cancel_pending();
        let err = tx.begin_frame(picture(&second, 33_333_333)).unwrap_err();
        assert!(matches!(
            find_source::<RtpError>(&err),
            Some(RtpError::VvcConfiguration(_))
        ));
        assert!(!tx.has_pending());

        let mut rx = receiver(&spec);
        for (index, au) in [&first, &second].into_iter().enumerate() {
            // A retryable byte budget and cancellation with no pending picture
            // must leave the preceding, fully delivered suffix APS intact.
            let timestamp = 1_000_000_000 + index as u64 * 33_333_333;
            if index == 1 {
                tx.begin_frame(picture(au, timestamp)).unwrap();
                tx.cancel_pending();
            }
            let packets = packetize(&mut tx, au, timestamp);
            tx.cancel_pending();
            let mut frames = Vec::new();
            for packet in packets {
                assert_eq!(packet.header.sequence_number, next);
                next = next.wrapping_add(1);
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                assert!(out.rejected_packets.is_empty());
                frames.extend(out.into_media_frames());
            }
            assert!(matches!(frames.as_slice(),
                [MediaFrame::VideoConfig { config, timestamp_nano, .. },
                 MediaFrame::Video {payload: VideoFrameUnit::Vvc {unit}, ..}]
                if matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == au.config())
                    && *timestamp_nano == index as u64 * 33_333_333 && unit.as_ref() == au
            ));
        }
    }
}

#[test]
fn a_new_ssrc_cannot_reuse_parameter_sets_from_the_previous_source() {
    let pictures = pictures();
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut rx = receiver(&spec);
    let now = Instant::now();
    let mut sender = VvcPacketizer::try_new(VvcDonMode::InOrder).unwrap();
    let mut packet = |ssrc, seq, picture: &VvcAccessUnit| {
        let header = RtpHeaderBuilder::new(spec.map.payload_type.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3_000)
            .build();
        let [packet]: [RtpTrivialPacket; 1] = sender
            .packetize(&header, 1400, &picture.clone().into_nals())
            .unwrap()
            .try_into()
            .unwrap();
        packet
    };
    let first = rx.push_rtp(now, packet(7, 1, &pictures[0])).unwrap();
    assert_eq!(first.frames.len(), 2);
    let second = rx.push_rtp(now, packet(7, 2, &pictures[1])).unwrap();
    assert_eq!(second.frames.len(), 1);
    let previous_pts = second.frames[0].frame.get_presentation_timestamp_ns();
    let missing_sets = rx.push_rtp(now, packet(8, 1, &pictures[1])).unwrap();
    assert_eq!(missing_sets.accepted_ssrc(), Some(8));
    assert!(missing_sets.frames.is_empty() && !missing_sets.rejected_packets.is_empty());
    assert!(rx.last_dimensions().is_none());
    let late = rx.push_rtp(now, packet(7, 3, &pictures[2])).unwrap();
    assert!(late.accepted_ssrc().is_none() && late.frames.is_empty());
    let recovered = rx.push_rtp(now, packet(8, 2, &pictures[0])).unwrap();
    assert!(recovered.inband_config_updated);
    assert_eq!(recovered.frames.len(), 2);
    assert_eq!(
        recovered.frames[0].frame.get_presentation_timestamp_ns(),
        previous_pts
    );
    assert_eq!(
        recovered.frames[1].frame.get_presentation_timestamp_ns(),
        previous_pts
    );
}

#[test]
fn sdp_parameter_sets_can_bootstrap_an_idr_with_in_band_aps() {
    let key = &pictures()[0];
    let cfg = key.config();
    let media = RtpMediaParameters::from_video_config(&cfg.clone().into()).unwrap();
    assert_eq!(media.rtpmap.encoding_name, "H266");
    assert_eq!(media.rtpmap.payload_type, 108);
    assert_eq!(media.rtpmap.clock_rate, 90_000);
    let fmtp = media.fmtp.unwrap();
    let supplied = fmtp
        .params
        .parse::<RtpVvcFmtp>()
        .unwrap()
        .to_video_config()
        .unwrap()
        .unwrap();
    assert_eq!(supplied.vps(), cfg.vps());
    assert_eq!(supplied.sps(), cfg.sps());
    assert_eq!(supplied.pps(), cfg.pps());
    assert!(supplied.aps().is_empty());
    assert_eq!(cfg.aps().len(), 2);
    let nals = key
        .units()
        .iter()
        .filter(|(nal, _)| nal != cfg.sps() && nal != cfg.pps())
        .map(|(nal, _)| nal.clone())
        .collect::<Vec<_>>();
    let header = RtpHeaderBuilder::new(media.rtpmap.payload_type.try_into().unwrap())
        .ssrc(7)
        .sequence_number(1)
        .timestamp(3_000)
        .build();
    let aggregate = |units: &[VvcNalUnit]| {
        let mut packets = VvcPacketizer::try_new(VvcDonMode::InOrder)
            .unwrap()
            .packetize(&header, 1400, units)
            .unwrap();
        assert_eq!(packets.len(), 1);
        let packet = packets.pop().unwrap();
        assert!(matches!(payload(&packet), VvcRtpPayload::Aggregation(_)));
        packet
    };
    let full = key
        .units()
        .iter()
        .map(|(n, _)| n.clone())
        .collect::<Vec<_>>();
    let now = Instant::now();
    for (signalled, abandon, first) in [
        (false, false, &nals),
        (true, false, &nals),
        (true, true, &nals),
        (true, false, &full),
        (true, true, &full),
    ] {
        let mut rx = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Video,
            &media.rtpmap,
            signalled.then_some(&fmtp),
            64,
            GAP,
        )
        .unwrap();
        let out = rx.push_rtp(now, aggregate(first)).unwrap();
        if !signalled {
            assert!(out.frames.is_empty() && !out.rejected_packets.is_empty());
            continue;
        }
        assert!(out.rejected_packets.is_empty());
        let frames = out.into_media_frames();
        let [
            MediaFrame::VideoConfig { config, .. },
            MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            },
        ] = frames.as_slice()
        else {
            panic!()
        };
        assert!(matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == cfg));
        assert_eq!(unit.config(), cfg);
        assert_eq!(unit.units().len(), first.len());

        // After loss the original SDP still supplies SPS/PPS. This IDR carries
        // both APS itself and does not need any in-band state from sequence 1.
        let mut next = aggregate(&nals);
        next.header.sequence_number = 3;
        next.header.timestamp = 9_000;
        assert!(rx.push_rtp(now, next).unwrap().frames.is_empty());
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
        let out = if abandon {
            rx.mark_abandoned(now, &[2]).unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(out.rejected_packets.is_empty() && out.inband_config_updated);
        assert!(rx.poll_timeout().is_none());
        let recovered = out.into_media_frames();
        let [
            MediaFrame::VideoConfig { config, .. },
            MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit: refreshed },
                ..
            },
        ] = recovered.as_slice()
        else {
            panic!()
        };
        assert!(matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == cfg));
        assert_eq!(refreshed.config(), unit.config());
        assert!(refreshed.units().iter().map(|(nal, _)| nal).eq(&nals));
        assert!(!refreshed.follows(&unit.position()));
        assert_eq!(recovered[0].get_presentation_timestamp_ns(), 66_666_666);
        assert_eq!(recovered[1].get_presentation_timestamp_ns(), 66_666_666);
    }
}
#[test]
fn reordered_vvc_uses_access_unit_order_and_keeps_the_wrapped_rtp_sampling_clock() {
    let source = assemble(VVENC_B);
    let spec = declared_track(&RtpVvcFmtp::default());
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    rx.enable_packet_lineage();
    let now = Instant::now();
    let base = u32::MAX - 12_000;
    let origin = 5_000_000_000;
    rx.set_timestamp_offset_ns(origin);
    let depth = source[0]
        .config()
        .sequence()
        .dpb_for_tid(5)
        .unwrap()
        .dpb_max_num_reorder_pics as usize;
    assert_eq!(depth, 5);
    let mut got = Vec::new();
    let mut expected = Vec::new();
    for (i, unit) in source.iter().cycle().take(24).enumerate() {
        let poc = u32::from(unit.picture_header().ph_pic_order_cnt_lsb);
        // Independent variable-rate presentation instants in 90 kHz ticks.
        let rank = (i / source.len()) as u32 * 13 + poc;
        let ticks = rank * 3_000 + rank * rank;
        let ts = base.wrapping_add(ticks);
        expected.push((poc, ts, ticks));
        for mut packet in packetize(&mut tx, unit, 0) {
            packet.header.timestamp = ts;
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.rejected_packets.is_empty());
            got.extend(
                out.frames
                    .into_iter()
                    .filter(|x| matches!(x.frame, MediaFrame::Video { .. })),
            );
        }
        assert_eq!(got.len(), if i < depth { 0 } else { i + 1 });
        assert!(!rx.has_pending_batch());
        if i < depth {
            let mut pending = Vec::new();
            rx.visit_pending_packet_timestamps(|t| pending.push(t));
            assert!(expected.iter().all(|(_, t, _)| pending.contains(t)));
        }
    }
    assert!(rx.finish().frames.is_empty());
    let mut last_dts = None;
    let delay = expected[..=depth].iter().map(|(_, _, t)| *t).max().unwrap();
    for (i, (f, (poc, ts, t))) in got.iter().zip(expected).enumerate() {
        let MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit },
            ..
        } = &f.frame
        else {
            panic!()
        };
        assert_eq!(u32::from(unit.picture_header().ph_pic_order_cnt_lsb), poc);
        assert_eq!((f.rtp_timestamp, f.packet_timestamp), (Some(ts), Some(ts)));
        let pts = f.frame.get_presentation_timestamp_ns();
        let dts = f.frame.get_decode_timestamp_ns();
        assert_eq!(pts, origin + u64::from(t + delay) * 1_000_000_000 / 90_000);
        assert!(last_dts.is_none_or(|d| d < dts) && dts <= pts, "AU {i}");
        if i == 0 {
            assert_eq!(dts, origin);
        }
        last_dts = Some(dts);
    }
}

#[test]
fn a_short_reordered_vvc_prefix_drains_once_on_bye_or_eof() {
    let source = assemble(VVENC_B);
    let spec = declared_track(&RtpVvcFmtp::default());
    for send_bye in [true, false] {
        let mut tx = spec.packetizer(7, MTU).unwrap();
        let mut rx = receiver(&spec);
        let mut header = false;
        for (i, unit) in source[..3].iter().enumerate() {
            for mut packet in packetize(&mut tx, unit, 0) {
                packet.header.timestamp = [21_000, 9_000, 3_000][i];
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                assert!(out.rejected_packets.is_empty());
                for f in out.frames {
                    assert!(f.frame.is_sequence_header());
                    header = true;
                }
            }
            assert!(header);
        }
        assert!(rx.on_rtcp_bye(Instant::now(), &bye(8)).is_none());
        let out = if send_bye {
            rx.on_rtcp_bye(Instant::now(), &bye(7)).unwrap()
        } else {
            rx.finish()
        };
        assert!(!out.more);
        assert_eq!(
            out.frames
                .iter()
                .map(|x| (
                    x.rtp_timestamp.unwrap(),
                    x.frame.get_decode_timestamp_ns(),
                    x.frame.get_presentation_timestamp_ns()
                ))
                .collect::<Vec<_>>(),
            [
                (21_000, 0, 400_000_000),
                (9_000, 66_666_666, 266_666_666),
                (3_000, 200_000_000, 200_000_000)
            ]
        );
        assert!(rx.finish().frames.is_empty());
    }
}
#[test]
fn vvc_bad_clock_preserves_only_the_decodable_prefix_and_waits_for_refresh() {
    let source = assemble(VVENC_B);
    let spec = declared_track(&RtpVvcFmtp::default());
    for (origin, bad) in [
        (0, 21_000_u32),
        (0, 21_000 + (1 << 31)),
        (u64::MAX - 1000, 22_000),
    ] {
        let mut tx = spec.packetizer(7, MTU).unwrap();
        let mut rx = receiver(&spec);
        rx.set_timestamp_offset_ns(origin);
        let mut pictures = Vec::new();
        let mut invalid = Vec::new();
        for (i, ts) in [(0, 21_000), (1, bad), (2, 31_000), (0, 100_000)] {
            for mut packet in packetize(&mut tx, &source[i], 0) {
                packet.header.timestamp = ts;
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                invalid.extend(out.rejected_packets.into_iter().map(|(_, error)| error));
                pictures.extend(
                    out.frames
                        .into_iter()
                        .filter(|x| !x.frame.is_sequence_header()),
                );
            }
        }
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].rtp_timestamp, Some(21_000));
        assert_eq!(pictures[0].frame.get_presentation_timestamp_ns(), origin);
        assert_eq!(invalid.len(), if origin == 0 { 2 } else { 3 });
        assert!(matches!(invalid[0], RtpError::VvcPresentationTime));
        assert!(matches!(invalid[1], RtpError::VvcClockNeedsRefresh));
        if origin != 0 {
            assert!(matches!(invalid[2], RtpError::VvcPresentationTime));
        }
        let tail = rx.finish().frames;
        if origin == 0 {
            assert_eq!(tail.len(), 1);
            assert_eq!(tail[0].rtp_timestamp, Some(100_000));
            assert!(tail[0].frame.get_decode_timestamp_ns() > origin);
            assert!(tail[0].frame.is_video_key_frame());
        } else {
            assert!(tail.is_empty());
        }
        assert!(rx.finish().frames.is_empty());
    }
}

#[test]
fn vvc_sampling_instant_cannot_overtake_more_than_the_active_sps_bound() {
    let source = assemble(VVENC_B);
    let spec = declared_track(&RtpVvcFmtp::default());
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    let mut pictures = 0;
    let mut invalid = 0;
    for (unit, ts) in source
        .iter()
        .zip([21_000, 9_000, 3_000, 0, 6_000, 15_000, u32::MAX - 2999])
    {
        for mut packet in packetize(&mut tx, unit, 0) {
            packet.header.timestamp = ts;
            let out = rx.push_rtp(Instant::now(), packet).unwrap();
            invalid += out.rejected_packets.len();
            pictures += out
                .frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .count();
        }
    }
    assert_eq!((pictures, invalid), (6, 1));
    assert!(rx.finish().frames.is_empty());
}
#[test]
fn vvc_reorder_clock_runs_after_don_and_keeps_each_fu_source() {
    let source = assemble(VVENC_B);
    let mode = VvcSendMode::slice_first(1 << 16).unwrap();
    let params = RtpVvcFmtp::from_config(source[0].config(), mode).unwrap();
    let spec = declared_track(&params);
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    rx.enable_packet_lineage();
    let mut received = Vec::new();
    let mut sequences = std::collections::BTreeMap::new();
    for unit in &source {
        let ts = u32::from(unit.picture_header().ph_pic_order_cnt_lsb) * 3000;
        for mut packet in packetize(&mut tx, unit, 0) {
            packet.header.timestamp = ts;
            sequences.insert(packet.header.sequence_number, ts);
            let out = rx.push_rtp(Instant::now(), packet).unwrap();
            assert!(out.rejected_packets.is_empty());
            received.extend(out.frames);
        }
    }
    loop {
        let out = rx.finish();
        assert!(out.rejected_packets.is_empty());
        received.extend(out.frames);
        if !out.more {
            break;
        }
    }
    let mut previous = None;
    let mut pocs = Vec::new();
    for frame in received {
        if let MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit },
            ..
        } = &frame.frame
        {
            let poc = unit.picture_header().ph_pic_order_cnt_lsb;
            let ts = u32::from(poc) * 3000;
            assert_eq!(frame.rtp_timestamp, Some(ts));
            assert_eq!(frame.packet_timestamp, Some(ts));
            let lineage = frame.packet_sequences.as_deref().unwrap();
            assert!(!lineage.is_empty() && lineage.iter().all(|s| sequences[s] == ts));
            let dts = frame.frame.get_decode_timestamp_ns();
            let pts = frame.frame.get_presentation_timestamp_ns();
            assert!(previous.is_none_or(|v| v < dts) && dts <= pts);
            assert_eq!(pts, u64::from(ts + 21_000) * 1_000_000_000 / 90_000);
            previous = Some(dts);
            pocs.push(poc);
        }
    }
    assert_eq!(pocs, [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10]);
}
#[test]
fn vvc_source_switch_drains_complete_preroll_before_the_new_transport() {
    let source = assemble(VVENC_B);
    let spec = declared_track(&RtpVvcFmtp::default());
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut next = spec.packetizer(8, MTU).unwrap();
    let mut rx = receiver(&spec);
    rx.enable_packet_lineage();
    let now = Instant::now();
    for (idx, ts) in [(0, 21000), (1, 9000)] {
        for mut packet in packetize(&mut tx, &source[idx], 0) {
            packet.header.timestamp = ts;
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.frames.iter().all(|f| f.frame.is_sequence_header()));
        }
    }
    let mut newer = packetize(&mut next, &source[0], 0).into_iter();
    let out = rx.push_rtp(now, newer.next().unwrap()).unwrap();
    assert_eq!(out.accepted_ssrc(), Some(8));
    assert_eq!(out.draining_ssrc, Some(7));
    assert_eq!(
        out.frames
            .iter()
            .map(|f| f.packet_timestamp)
            .collect::<Vec<_>>(),
        [Some(21000), Some(9000)]
    );
    assert!(out.more);
    let previous = out
        .frames
        .iter()
        .map(|f| f.frame.get_presentation_timestamp_ns())
        .max()
        .unwrap();
    let mut got = rx.poll_watchdog(now).unwrap().frames;
    for packet in newer {
        let out = rx.push_rtp(now, packet).unwrap();
        assert_eq!(out.draining_ssrc, None);
        got.extend(out.frames);
    }
    got.extend(rx.finish().frames);
    let videos: Vec<_> = got
        .iter()
        .filter(|f| !f.frame.is_sequence_header())
        .collect();
    assert_eq!(videos.len(), 1);
    assert!(videos[0].frame.is_video_key_frame());
    assert!(videos[0].frame.get_decode_timestamp_ns() > previous);
}

#[path = "vvc/clock.rs"]
mod clock;

fn in_order_vtm(seq: u16, au: &VvcAccessUnit) -> RtpTrivialPacket {
    interleaved_packet(
        seq,
        u32::from(seq) * 3_000,
        true,
        None,
        VvcRtpPayload::Aggregation(au.clone().into_nals()),
    )
}

fn in_order_tail(seq: u16, au: &VvcAccessUnit, partial_fu: bool) -> RtpTrivialPacket {
    let mut packet = in_order_vtm(seq, au);
    packet.header.marker = false;
    if partial_fu {
        let nal = &au
            .units()
            .iter()
            .find(|(n, _)| n.header().nal_unit_type.is_vcl())
            .unwrap()
            .0;
        packet = interleaved_packet(
            seq,
            packet.header.timestamp,
            false,
            None,
            VvcRtpPayload::Fragment(VvcFragment {
                start: true,
                end: false,
                picture_end: false,
                fu_type: nal.header().nal_unit_type,
                layer_id: nal.header().nuh_layer_id,
                tid: nal.header().nuh_temporal_id_plus1,
                data: nal.payload().slice(..5),
            }),
        );
    }
    packet
}

#[test]
fn rejected_in_order_picture_blocks_its_dependent_until_the_next_idr() {
    let source = pictures();
    let mut order = codec_vvc::output::VvcOutputOrder::default();
    for (i, au) in source.iter().enumerate() {
        let batch = order.observe(au, i).unwrap();
        if i == 2 {
            assert!(
                batch.references[0].lists[0]
                    .iter()
                    .any(|r| r.active && r.source.id() == Some(1))
            );
        }
    }
    let spec = declared_track(&RtpVvcFmtp::try_from(source[0].config()).unwrap());
    let mut bad = in_order_vtm(1, &source[1]);
    bad.payload = Bytes::from_static(&[0xff, 0xff]);
    let aud = source[1].units()[0].0.clone();
    assert_eq!(aud.header().nal_unit_type, VvcNaluType::AudNut);
    for middle in [
        bad,
        interleaved_packet(1, 3_000, true, None, VvcRtpPayload::Single(aud)),
        in_order_tail(1, &source[1], false),
        in_order_tail(1, &source[1], true),
    ] {
        for immediate_refresh in [false, true] {
            let mut rx = receiver(&spec);
            let now = Instant::now();
            let mut delivered = Vec::new();
            let mut rejected = Vec::new();
            let mut packets = vec![in_order_vtm(0, &source[0]), middle.clone()];
            if !immediate_refresh {
                packets.push(in_order_vtm(2, &source[2]));
            }
            let last = packets.len() as u16;
            packets.push(in_order_vtm(last, &source[0]));
            for packet in packets {
                let out = rx.push_rtp(now, packet).unwrap();
                delivered.extend(
                    out.frames
                        .iter()
                        .filter(|f| !f.frame.is_sequence_header())
                        .map(|f| f.rtp_timestamp.unwrap()),
                );
                rejected.extend(
                    out.rejected_packets
                        .into_iter()
                        .map(|(sequence, _)| sequence),
                );
            }
            assert_eq!(delivered, [0, u32::from(last) * 3_000]);
            assert_eq!(rejected, (1..last).collect::<Vec<_>>());
            assert!(rx.finish().rejected_packets.is_empty());
        }
    }
}

#[test]
fn in_order_tail_lost_on_wrap_reports_the_gap_before_any_dependent_picture() {
    let source = pictures();
    let spec = declared_track(&RtpVvcFmtp::try_from(source[0].config()).unwrap());
    let now = Instant::now();
    let gap = ReassemblyError::SequenceGap {
        expected: 0,
        received: 1,
    };
    for fragment in [false, true] {
        for dependent in [false, true] {
            let mut rx = receiver(&spec);
            let mut prefix = in_order_tail(u16::MAX, &source[1], fragment);
            prefix.header.timestamp = 0;
            rx.push_rtp(now, prefix).unwrap();
            let next = in_order_vtm(1, if dependent { &source[2] } else { &source[0] });
            let held = rx.push_rtp(now, next).unwrap();
            assert!(held.frames.is_empty() && held.rejected_packets.is_empty());
            let out = rx.mark_abandoned(now, &[0]).unwrap();
            let mut expected = vec![u16::MAX];
            if dependent {
                expected.push(1);
            }
            assert_eq!(out.rejected_packets.len(), expected.len());
            for ((seq, error), original) in out.rejected_packets.into_iter().zip(expected) {
                assert_eq!(seq, original);
                assert!(
                    matches!(error, RtpError::IncompleteAccessUnit(reason) if reason == gap),
                    "{error:?}"
                );
            }
            assert_eq!(
                out.frames.iter().any(|f| f.frame.is_video_key_frame()),
                !dependent
            );
            assert!(rx.finish().rejected_packets.is_empty());
        }
    }
}

#[test]
fn in_order_eof_or_bye_reports_the_actual_unmarked_tail_once() {
    let source = pictures();
    let spec = declared_track(&RtpVvcFmtp::try_from(source[0].config()).unwrap());
    let now = Instant::now();
    for partial_fu in [false, true] {
        for via_bye in [false, true] {
            let mut rx = receiver(&spec);
            let key = rx.push_rtp(now, in_order_vtm(40, &source[0])).unwrap();
            assert!(key.frames.iter().any(|f| !f.frame.is_sequence_header()));
            let p = rx
                .push_rtp(now, in_order_tail(41, &source[1], partial_fu))
                .unwrap();
            assert!(p.frames.is_empty() && p.rejected_packets.is_empty());
            let out = if via_bye {
                rx.on_rtcp_bye(now, &bye(7)).unwrap()
            } else {
                rx.finish()
            };
            assert!(out.frames.is_empty() && !out.more);
            let [(41, RtpError::IncompleteAccessUnit(reason))] = out.rejected_packets.as_slice()
            else {
                panic!(
                    "expected exactly one unfinished AU: {:?}",
                    out.rejected_packets
                )
            };
            assert!(matches!(
                (partial_fu, reason),
                (
                    true,
                    ReassemblyError::UnfinishedFragment { sequence: 41, .. }
                ) | (false, ReassemblyError::MissingMarker { sequence: 41, .. })
            ));
            let end = rx.finish();
            assert!(end.frames.is_empty() && end.rejected_packets.is_empty() && !end.more);
        }
    }
}

#[test]
fn an_out_of_band_pps_cannot_exceed_the_declared_temporal_ceiling() {
    let source = assemble(VVENC_B);
    let cfg = source[0].config();
    for tid in [1, 0] {
        let mode = VvcSendMode::IN_ORDER.with_sublayer_id(tid).unwrap();
        let mut params = RtpVvcFmtp::from_config(cfg, mode).unwrap();
        let mut h = cfg.pps().header();
        h.nuh_temporal_id_plus1 = 2_u8.try_into().unwrap();
        params.sprop_pps[0] = VvcNalUnit::try_new(h, cfg.pps().payload().clone()).unwrap();
        let sdp = Sdp::reader()
            .read_from(&format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
             m=video 0 RTP/AVP 117\r\na=rtpmap:117 H266/90000\r\na=fmtp:117 {params}\r\n"
            ))
            .unwrap();
        let selected = RtpTrackSpec::select(&sdp.media_description[0]);
        let allowed = tid == 1;
        assert_eq!(matches!(selected, Ok(Some(_))), allowed);
        assert_eq!(params.negotiated_binding().is_ok(), allowed);
        assert_eq!(params.declarative_binding().is_ok(), allowed);
    }
}

#[test]
fn a_partial_vvc_handoff_requires_a_fresh_marker_boundary_at_another_rtp_timestamp() {
    let source = pictures();
    for mode in [
        VvcSendMode::IN_ORDER,
        VvcSendMode::slice_first(65_536).unwrap(),
    ] {
        let spec = declared_track(&RtpVvcFmtp::from_config(source[0].config(), mode).unwrap());
        let mut probe = spec.packetizer(7, MTU).unwrap();
        let count = packetize(&mut probe, &source[0], 0).len();
        assert!(count > 2);
        for cut in 1..count {
            let mut tx = spec.packetizer(7, MTU).unwrap();
            let mut rx = receiver(&spec);
            tx.begin_frame(picture(&source[0], 0)).unwrap();
            let first = take_packets(&mut tx, cut, usize::MAX, Some(0));
            let last = &first.last().unwrap().header;
            assert!(!last.marker);
            let expected = last.sequence_number.wrapping_add(1);
            let start = last.timestamp;
            // Both the exact PTS and a distinct nanosecond round to the
            // unfinished AU's sampling instant. A P picture cannot restart.
            tx.cancel_pending();
            for (index, pts) in [(0, 0), (0, 1), (1, 33_333_333)] {
                let err = tx.begin_frame(picture(&source[index], pts)).unwrap_err();
                assert!(
                    matches!(
                        find_source::<RtpError>(&err),
                        Some(RtpError::VvcConfiguration(_))
                    ),
                    "{err:?}"
                );
                assert!(!tx.has_pending());
            }
            let retry = packetize(&mut tx, &source[0], 33_333_333);
            assert_eq!(retry[0].header.sequence_number, expected);
            assert_eq!(retry[0].header.timestamp, start.wrapping_add(3000));
            let mut delivered = 0;
            let mut rejected = Vec::new();
            for packet in first.into_iter().chain(retry) {
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                delivered += out
                    .frames
                    .iter()
                    .filter(|f| !f.frame.is_sequence_header())
                    .count();
                rejected.extend(out.rejected_packets);
            }
            let out = rx.finish();
            delivered += out
                .frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .count();
            rejected.extend(out.rejected_packets);
            assert_eq!(delivered, 1, "{mode:?} {cut} {rejected:?}");
            assert_eq!(rejected.len(), 1, "{mode:?} {cut} {rejected:?}");
            // A complete marker disambiguates another AU at the same PTS.
            let duplicate = packetize(&mut tx, &source[0], 33_333_333);
            assert_eq!(duplicate[0].header.timestamp, start.wrapping_add(3000));
        }
    }
}
