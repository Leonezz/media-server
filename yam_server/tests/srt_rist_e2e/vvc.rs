//! The publisher and the listener intentionally use different PID layouts.
//! Check both sides of each remux as well as the single logical video track.

use super::*;
use client_utils::tap::{TapDir, TapEvent, TapFrameSource, TapQosEvent, TapTransportKind};
use codec_common::video::VideoConfig;
use codec_vvc::{VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcNaluType};
use mpegts_adapter::{MpegTsMuxPlan, MpegTsStreamInfo};
use mpegts_formats::{
    PesHeader, Pid, PmtSection, TIMESTAMP_33_MAX, TsPacket, VvcTemporalPlan, VvcTemporalRange,
    stream_type, strip_psi_pointer,
};
use rist_formats::GrePacket;
use rtp_formats::packet::RtpTrivialPacket;
use srt_formats::SrtPacket;
use stream_center::{events::StreamDescription, stream_center::StreamCenterHandle};
use wire_codec::WireDecode;

pub(super) struct Fixture {
    pictures: Vec<VvcAccessUnit>,
    poc: &'static [u64],
    pub(super) publisher: MpegTsMuxPlan,
    pub(super) playback: MpegTsMuxPlan,
}

fn layout(ranges: &[(u16, u8, u8)], base_timestamp_ticks: u64) -> MpegTsMuxPlan {
    let video_pid = Pid::new(ranges[0].0).unwrap();
    let plan = VvcTemporalPlan::try_new(
        video_pid,
        ranges.iter().map(|&(pid, low, high)| {
            (
                Pid::new(pid).unwrap(),
                VvcTemporalRange::try_new(low, high).unwrap(),
            )
        }),
    )
    .unwrap();
    MpegTsMuxPlan::try_new(
        MpegTsMuxConfig {
            video_pid,
            base_timestamp_ticks,
            ..Default::default()
        },
        Some(plan),
    )
    .unwrap()
}

fn pictures(raw: &'static [u8]) -> Vec<VvcAccessUnit> {
    let source = VvcAnnexB::decode_exact(Bytes::from_static(raw)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for record in source.units() {
        pictures.extend(assembler.push(record.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    pictures
}

impl Fixture {
    pub(super) fn vtm() -> Self {
        let pictures = pictures(include_bytes!("../../../analyzer/inputs/tests/vtm.vvc"));
        assert_eq!(pictures.len(), 3);
        let cfg = pictures[0].config();
        assert_eq!((cfg.width(), cfg.height()), (128, 96));
        Self {
            pictures,
            poc: &[0, 1, 2],
            publisher: Default::default(),
            playback: Default::default(),
        }
    }

    pub(super) fn vvenc() -> Self {
        let pictures = pictures(include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc"));
        assert_eq!(
            pictures
                .iter()
                .map(VvcAccessUnit::temporal_id)
                .collect::<Vec<_>>(),
            [0, 3, 4, 5, 5, 4, 5, 5, 3, 4, 5, 5]
        );
        Self {
            pictures,
            poc: &[7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10],
            // The first DTS precedes the 33-bit wrap and the first PTS follows it.
            publisher: layout(&[(0x110, 0, 3), (0x140, 4, 5)], TIMESTAMP_33_MAX - 1_999),
            playback: layout(&[(0x180, 0, 3), (0x2ab, 4, 4), (0x123, 5, 5)], 0),
        }
    }

    pub(super) fn frames(&self) -> impl Iterator<Item = MediaFrame> {
        let header = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(self.pictures[0].config().clone())),
            layer_id: None,
        };
        // Two additional GOPs delimit the pending ingress and playback PES and AU
        // without EOF. Also vary the composition offset per GOP: rebasing
        // DTS after a lost initial GOP must not disguise a later IDR as it.
        let n = self.pictures.len();
        let video = self
            .pictures
            .iter()
            .cycle()
            .take(3 * n)
            .enumerate()
            .map(move |(i, unit)| {
                let ns = |index: u64| {
                    mpegts_adapter::ticks_to_ns_u64(i128::from(index) * 3_000).unwrap()
                };
                MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VVC,
                        if unit.can_start_stream() {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::new(
                            ns((i / n * (n + 1)) as u64 + self.poc[i % n]),
                            ns(i as u64),
                        ),
                    ),
                    payload: VideoFrameUnit::Vvc {
                        unit: Box::new(unit.clone()),
                    },
                }
            });
        std::iter::once(header).chain(video)
    }

    fn check_config(&self, config: &VideoConfig) {
        let VideoConfig::Vvc(cfg) = config else {
            panic!("expected a VVC video track");
        };
        assert_eq!(cfg.as_ref(), self.pictures[0].config());
    }

    pub(super) async fn expect_gop(&self, rx: &mut mpsc::Receiver<MediaFrame>) {
        let Some(MediaFrame::VideoConfig {
            config,
            layer_id: None,
            ..
        }) = rx.recv().await
        else {
            panic!("expected a VVC configuration before the first picture");
        };
        self.check_config(&config);
        for (i, picture) in self.pictures.iter().enumerate() {
            let Some(MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Vvc { unit },
            }) = rx.recv().await
            else {
                panic!("missing VVC picture {i}");
            };
            assert_eq!(frame_info.codec_id, VideoCodecCommon::VVC);
            assert_eq!(
                frame_info.frame_type,
                if i == 0 {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                }
            );
            assert_eq!(
                frame_info.timestamp,
                MediaFrameTimestamp::new(
                    self.poc[i] * 1_000_000_000 / 30,
                    i as u64 * 1_000_000_000 / 30,
                ),
                "VVC picture {i}"
            );
            if picture.units()[0].0.header().nal_unit_type == VvcNaluType::AudNut {
                assert_eq!(unit.as_ref(), picture, "VVC picture {i}");
            } else {
                // VVenC has no AUD. The TS adapter must add exactly one.
                assert_eq!(
                    unit.units()[0].0.header().nal_unit_type,
                    VvcNaluType::AudNut
                );
                assert_eq!(&unit.units()[1..], picture.units(), "VVC picture {i}");
                assert_eq!(unit.config(), picture.config());
            }
        }
    }

    pub(super) async fn check_publication(
        &self,
        handle: &StreamCenterHandle,
        before: &StreamDescription,
        protocol: PublishProtocol,
    ) {
        let after = handle.describe(&before.stream_id).await.unwrap();
        assert_eq!(after.key(), before.key());
        assert_eq!(after.publish_protocol, protocol);
        assert_eq!(after.subscriber_count, 1);
        assert!(after.has_video);
        // Live ingest leaves tracks that have never appeared open for later discovery.
        assert_eq!(after.snapshot.audio.codec(), None);
        assert!(after.audio_config.is_none());
        assert_eq!(after.snapshot.video.codec(), Some(VideoCodecCommon::VVC));
        assert_eq!(
            after.snapshot.video.revision(),
            Some(stream_types::TrackRevision(1))
        );
        assert!(after.snapshot.layers.is_empty());
        self.check_config(after.video_config.as_ref().unwrap());
    }

    pub(super) fn check_transport(
        &self,
        info: MpegTsStreamInfo,
        push: &MemoryTap,
        pull: &MemoryTap,
    ) {
        let cfg = self.playback.config();
        assert_eq!(
            info,
            MpegTsStreamInfo {
                program_number: cfg.program_number,
                video_pid: Some(cfg.video_pid),
                pcr_pid: Some(cfg.video_pid),
                video_codec: Some(VideoCodecCommon::VVC),
                ..Default::default()
            }
        );
        self.check_wire(push, TapDir::Tx, &self.publisher);
        self.check_wire(pull, TapDir::Rx, &self.playback);
        let events = pull.snapshot();
        let mut frames = events.iter().filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(source),
                missing_fragments,
                units,
                is_keyframe,
                ..
            }) => {
                assert_eq!(*missing_fragments, 0);
                Some((source, units, *is_keyframe))
            }
            _ => None,
        });
        let Some((
            TapFrameSource::MpegTsVvcConfig {
                pid,
                config_generation,
                ..
            },
            _,
            _,
        )) = frames.next()
        else {
            panic!("missing VVC configuration lineage")
        };
        assert_eq!(*pid, cfg.video_pid.get());
        for (i, picture) in self.pictures.iter().enumerate() {
            let Some((TapFrameSource::MpegTsVvc(source), units, key)) = frames.next() else {
                panic!("missing VVC picture {i} lineage")
            };
            assert_eq!(key, i == 0);
            assert_eq!(source.config_generation, *config_generation);
            assert_eq!(source.pid, *pid);
            assert_eq!(source.physical_pid, route(&self.playback, picture).get());
            assert_eq!(source.pts_ticks_rel, self.poc[i] * 3_000);
            assert_eq!(source.dts_ticks_rel, i as u64 * 3_000);
            assert!(!source.after_discontinuity);
            assert!(!units.is_empty());
            assert_eq!(source.packet_seqs.len(), units.len());
        }
    }

    fn check_wire(&self, tap: &MemoryTap, direction: TapDir, plan: &MpegTsMuxPlan) {
        let mut pmt = None;
        let mut starts = 0;
        let ticks =
            |index: u64| (plan.config().base_timestamp_ticks + index * 3_000) & TIMESTAMP_33_MAX;
        for (_, event) in tap.snapshot() {
            let TapEvent::TransportUnit {
                direction: dir,
                kind,
                payload,
                ..
            } = event
            else {
                continue;
            };
            if dir != direction {
                continue;
            }
            let Some(data) = ts_payload(direction, kind, payload) else {
                continue;
            };
            let (packets, trailing) = data.as_chunks::<TS_PACKET_LEN>();
            assert!(trailing.is_empty());
            for bytes in packets {
                let packet = TsPacket::decode_exact(bytes.as_slice()).unwrap();
                if packet.pid == plan.config().pmt_pid {
                    let (_, section) = strip_psi_pointer(&packet.payload).unwrap();
                    pmt = Some(PmtSection::decode_exact(section).unwrap());
                } else if packet.pid != Pid::PAT
                    && packet.payload_unit_start_indicator
                    && starts < self.pictures.len()
                {
                    let (pes, _) = PesHeader::decode_prefix(packet.payload.as_ref()).unwrap();
                    let pts = pes.pts.unwrap().get();
                    let dts = pes.dts.map_or(pts, |ts| ts.get());
                    assert_eq!(
                        packet.pid,
                        route(plan, &self.pictures[starts]),
                        "{direction:?} picture {starts}"
                    );
                    assert_eq!(
                        (pts, dts),
                        (ticks(self.poc[starts]), ticks(starts as u64)),
                        "{direction:?} picture {starts}"
                    );
                    assert_eq!(
                        packet
                            .adaptation_field
                            .is_some_and(|af| af.random_access_indicator),
                        starts == 0
                    );
                    starts += 1;
                }
            }
        }
        let pmt = pmt.expect("missing PMT");
        assert_eq!(pmt.pcr_pid, plan.config().video_pid);
        let streams: Vec<_> = pmt
            .streams
            .iter()
            .map(|s| (s.stream_type, s.elementary_pid))
            .collect();
        let mut expected = vec![(stream_type::VVC, plan.config().video_pid)];
        if let Some(temporal) = plan.vvc_temporal_plan() {
            expected.extend(
                temporal.ranges()[1..]
                    .iter()
                    .map(|&(pid, _)| (stream_type::VVC_TEMPORAL_SUBSET, pid)),
            );
        }
        assert_eq!(streams, expected);
        assert_eq!(starts, self.pictures.len(), "incomplete {direction:?} GOP");
    }
}

fn route(plan: &MpegTsMuxPlan, picture: &VvcAccessUnit) -> Pid {
    plan.vvc_temporal_plan()
        .map_or(plan.config().video_pid, |temporal| {
            temporal.pid_for_temporal_id(picture.temporal_id()).unwrap()
        })
}

fn ts_payload(direction: TapDir, kind: TapTransportKind, payload: Bytes) -> Option<Bytes> {
    let rtp = match (direction, kind) {
        (TapDir::Rx, TapTransportKind::MpegTsPacket { .. }) => return Some(payload),
        (
            TapDir::Tx,
            TapTransportKind::SrtPacket {
                is_control: false, ..
            },
        ) => {
            let SrtPacket::Data(data) = SrtPacket::decode_exact(payload).unwrap() else {
                unreachable!()
            };
            return (!data.header.retransmitted).then_some(data.payload);
        }
        (TapDir::Tx, TapTransportKind::Rtp { is_rtx: false, .. }) => payload,
        (
            TapDir::Tx,
            TapTransportKind::RistGre {
                dst_port: Some(rist_proto::DEFAULT_RIST_VIRT_DST_PORT),
                ..
            },
        ) => {
            GrePacket::decode_exact(payload)
                .unwrap()
                .split_reduced_overhead()?
                .2
        }
        _ => return None,
    };
    let rtp = RtpTrivialPacket::decode_exact(rtp).unwrap();
    assert_eq!(rtp.header.payload_type(), rist_proto::MP2T_PAYLOAD_TYPE);
    Some(rtp.payload)
}

// A live RIST reader has no EOF. Count PES starts, including the last
// picture which can still be waiting for a delimiter at the receiver.
fn received_dts(tap: &MemoryTap) -> Vec<u64> {
    tap.snapshot()
        .into_iter()
        .filter_map(|(_, event)| {
            let TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::MpegTsPacket {
                        pid: mpegts_adapter::DEFAULT_VIDEO_PID,
                        payload_unit_start: true,
                        ..
                    },
                payload,
                ..
            } = event
            else {
                return None;
            };
            let packet = TsPacket::decode_exact(payload).unwrap();
            let (pes, _) = PesHeader::decode_prefix(packet.payload.as_ref()).unwrap();
            Some(pes.dts.or(pes.pts).unwrap().get())
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum SecondGop {
    ResetRid,
    UnsendableIdr,
    LateAudio,
}

#[tokio::test]
async fn vvc_egress_rejects_unschedulable_pictures_but_skips_expired_audio() {
    use SecondGop::*;
    let hub = ObservabilityHub::with_defaults();
    let _runtime = observability::TelemetryRuntime::start(&hub);
    for explicit in [false, true] {
        futures::future::join_all(TRANSPORTS.into_iter().flat_map(|protocol| {
            [ResetRid, UnsendableIdr, LateAudio].map(|case| check_egress(protocol, explicit, case))
        }))
        .await;
    }
    let metrics = hub.render_prometheus().unwrap().unwrap();
    // Other tests in this process can also contribute closed sessions.
    for (protocol, profiles) in [("srt", 1), ("rist", 2)] {
        for (outcome, minimum) in [("closed", 4 * profiles), ("skipped", 2 * profiles)] {
            let value = metrics
                .lines()
                .find(|line| {
                    line.starts_with("yams_mpegts_mux_failures_total{")
                        && line.contains(&format!("protocol=\"{protocol}\""))
                        && line.contains(&format!("outcome=\"{outcome}\""))
                })
                .unwrap_or_else(|| panic!("no {protocol} mux failures for {outcome}"));
            assert!(
                value
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    >= minimum,
                "{value}"
            );
        }
    }
}

async fn check_egress(protocol: Transport, explicit: bool, case: SecondGop) {
    use observability::NodeLifecycle;
    use stream_center::events::PublishRequest;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let hub = ObservabilityHub::with_defaults();
    let plan = explicit.then(|| layout(&[(mpegts_adapter::DEFAULT_VIDEO_PID, 0, 0)], 0));
    let (url, serve, proxy) = bind_egress(
        protocol,
        "vtm",
        plan,
        handle.clone(),
        hub.clone(),
        stop.clone(),
    )
    .await;
    let exercise = async {
        let id = StreamIdentifier::new("live".into(), "vtm".into()).unwrap();
        let source = handle
            .publish(PublishRequest::new(PublishProtocol::SRT, id.clone()))
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let (end, mut control) = mpsc::channel(1);
        let tap = MemoryTap::new();
        let play = async {
            let mut sink = TokioMpscMediaSink::new(tx);
            match protocol {
                Transport::Srt => {
                    SrtClient::default()
                        .with_tap(tap.clone())
                        .pull(&url, &mut sink, Some(&mut control))
                        .await
                        .unwrap()
                        .cc_discontinuities
                }
                Transport::Rist(_) => {
                    RistClient::default()
                        .with_tap(tap.clone())
                        .pull(&url, &mut sink, Some(&mut control))
                        .await
                        .unwrap()
                        .cc_discontinuities
                }
            }
        };
        let publish = async {
            wait_for_players(&handle, "vtm", 1).await;
            let fixture = Fixture::vtm();
            let switching = !matches!(case, SecondGop::UnsendableIdr);
            for frame in fixture.frames().take(4) {
                source
                    .send(frame.with_video_layer(switching.then(|| "first".into())))
                    .await
                    .unwrap();
            }
            while received_dts(&tap).len() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(received_dts(&tap), [0, 3000, 6000]);
            if switching {
                // Let the first RID stall so automatic selection moves to the second.
                tokio::time::sleep(Duration::from_millis(1600)).await;
            }
            if matches!(case, SecondGop::LateAudio) {
                // The first GOP has already committed the program clock past PTS 0.
                for frame in sample_frames(1).into_iter().filter(MediaFrame::is_audio) {
                    source.send(frame).await.unwrap();
                }
            }
            let ticks = match case {
                SecondGop::ResetRid => [0, 0, 3000, 6000],
                // The IDR cannot fit in one tick. Its P pictures could fit,
                // but sending them without the IDR would corrupt the GOP.
                SecondGop::UnsendableIdr => [6001, 6001, 12000, 15000],
                SecondGop::LateAudio => [180000, 180000, 183000, 186000],
            };
            for (frame, tick) in fixture.frames().zip(ticks) {
                let mut frame = frame.with_video_layer(switching.then(|| "second".into()));
                let ns = mpegts_adapter::ticks_to_ns_u64(tick).unwrap();
                frame.set_decode_timestamp_ns(ns);
                frame.set_presentation_timestamp_ns(ns);
                source.send(frame).await.unwrap();
            }
            if matches!(case, SecondGop::LateAudio) {
                while received_dts(&tap).len() < 6 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(received_dts(&tap), [0, 3000, 6000, 180000, 183000, 186000]);
                assert_eq!(handle.describe(&id).await.unwrap().subscriber_count, 1);
            } else {
                while handle.describe(&id).await.unwrap().subscriber_count != 0
                    || !hub.list_nodes(None, false).is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if matches!(protocol, Transport::Rist(_)) {
                    // RR/SDES from this reader must not start a new session.
                    tokio::time::sleep(Duration::from_millis(750)).await;
                }
                let sessions = hub.list_nodes(None, true);
                assert_eq!(sessions.len(), 1);
                assert!(
                    matches!(&sessions[0].lifecycle, NodeLifecycle::Closed { reason, .. } if reason == "mux_failed")
                );
                assert_eq!(received_dts(&tap), [0, 3000, 6000]);
            }
            let _ = end.send(ClientControl::Stop).await;
        };
        let (cc, ()) = tokio::join!(Box::pin(play), publish);
        assert_eq!(cc, 0);
        source.close().await.unwrap();
        if proxy.is_some() && matches!(case, SecondGop::ResetRid) {
            verify_same_peer_recovery(&handle, &hub, id, &url).await;
        }
        stop.cancel();
    };
    let (c, (), ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(
            center.run_until(stop.cancelled()),
            serve,
            Box::pin(exercise)
        )
    })
    .await
    .unwrap_or_else(|_| panic!("{protocol:?} explicit={explicit} {case:?}"));
    c.unwrap();
}

#[test]
fn rist_vvc_egress_layout_cannot_be_applied_to_ingest() {
    let cfg = RistServerConfig {
        mode: RistServerMode::Ingest,
        egress_mux: Some(layout(&[(0x110, 0, 3), (0x140, 4, 5)], 0)),
        ..Default::default()
    };
    assert!(cfg.validate().is_err());
}

#[tokio::test]
async fn vvc_temporal_playback_releases_unannounced_tracks_that_turn_out_to_be_avc() {
    use stream_center::events::PublishRequest;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let plan = layout(&[(0x110, 0, 3), (0x140, 4, 5)], 0);
    let srt = PreparedSrtServer::bind(
        SrtServerConfig {
            port: 0,
            egress_mux: plan.clone(),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let rist = PreparedRistServer::bind(
        RistServerConfig {
            port: 0,
            mode: RistServerMode::Egress,
            stream: "late".into(),
            egress_mux: Some(plan),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let srt_url = format!(
        "srt://{}?mode=caller&streamid=#!::r=live/late,m=request",
        srt.local_addr()
    );
    let rist_url = format!("rist://{}?profile=main", rist.local_addr());
    let clients = async {
        let stream = StreamIdentifier::new("live".into(), "late".into()).unwrap();
        let publication = handle
            .publish(PublishRequest::new(PublishProtocol::SRT, stream.clone()))
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let mut srt_sink = TokioMpscMediaSink::new(tx.clone());
        let mut rist_sink = TokioMpscMediaSink::new(tx);
        let (stop_tx, mut stop_rx) = mpsc::channel(1);
        let drive = async {
            let before = wait_for_players(&handle, "late", 2).await;
            assert_eq!(before.key(), *publication.key());
            assert_eq!(before.snapshot.video.codec(), None);
            for frame in sample_frames(1).into_iter().filter(MediaFrame::is_video) {
                publication.send(frame).await.unwrap();
            }
            // RIST has no SRT-style rejection response. Both servers must retire
            // their subscriptions before the client stops or idle timers fire.
            timeout(Duration::from_secs(2), async {
                loop {
                    let desc = handle.describe(&stream).await.unwrap();
                    assert_eq!(desc.key(), before.key());
                    if desc.subscriber_count == 0 {
                        assert_eq!(desc.snapshot.video.codec(), Some(VideoCodecCommon::AVC));
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("temporal subscribers retained after AVC arrived");
            stop_tx.send(ClientControl::Stop).await.unwrap();
        };
        let srt_client = SrtClient::default();
        let rist_client = RistClient::default();
        let (srt_result, rist_result, ()) = tokio::join!(
            srt_client.pull(&srt_url, &mut srt_sink, None),
            rist_client.pull(&rist_url, &mut rist_sink, Some(&mut stop_rx)),
            drive,
        );
        assert_eq!(srt_result.unwrap().frames_emitted, 0);
        assert_eq!(rist_result.unwrap().frames_emitted, 0);
        assert!(rx.try_recv().is_err());

        // With the track now known, fail the SRT request before Conclusion.
        assert!(matches!(
            SrtClient::default()
                .pull(&srt_url, &mut srt_sink, None)
                .await,
            Err(SrtClientError::Rejected {
                reason: SrtRejectReason::Resource
            })
        ));
        assert_eq!(handle.describe(&stream).await.unwrap().subscriber_count, 0);
        publication.close().await.unwrap();
        stop.cancel();
    };
    let (c, s, r, ()) = timeout(Duration::from_secs(15), async {
        tokio::join!(
            center.run_until(stop.cancelled()),
            srt.run_until(stop.clone()),
            rist.run_until(stop.clone()),
            clients
        )
    })
    .await
    .expect("temporal track rejection timed out");
    c.unwrap();
    s.unwrap();
    r.unwrap();
}

// A full RTSP RECORD -> publication -> PLAY hop on either side of a TS
// recorder. In each GOP seven RADLs precede the IDR in presentation order.
#[tokio::test]
async fn rtsp_reordered_vvc_records_two_complete_gops_in_decode_order() {
    use rtsp_client::engine::RtspTransportPreference;
    for transport in [
        RtspTransportPreference::TcpInterleaved,
        RtspTransportPreference::UdpUnicast,
    ] {
        rtsp_record_reordered(transport, false).await;
    }
}

#[tokio::test]
async fn rtsp_reordered_vvc_and_aac_reach_ts_in_decode_order() {
    use rtsp_client::engine::RtspTransportPreference;
    for transport in [
        RtspTransportPreference::TcpInterleaved,
        RtspTransportPreference::UdpUnicast,
    ] {
        rtsp_record_reordered(transport, true).await;
    }
}

async fn rtsp_record_reordered(
    transport: rtsp_client::engine::RtspTransportPreference,
    audio: bool,
) {
    use rtsp_client::client::{RtspClient, RtspClientConfig};
    use rtsp_client::engine::RtspClientEngineConfig;
    use rtsp_server::server::RtspServer;

    let fixture = Fixture::vvenc();
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = RtspServer::new(
        listener,
        handle.clone(),
        AdmissionService::local_development(),
    );
    let clients = async {
        let url = format!("rtsp://{addr}/live/vvc-ts");
        let (tx, mut upload) = mpsc::channel(32);
        let (sink, mut rx) = mpsc::channel(64);
        let (ctl, mut ctrl) = mpsc::channel(1);
        let client = || {
            RtspClient::new(RtspClientConfig {
                engine: RtspClientEngineConfig {
                    transport,
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        let push = async { client().push(&url, &mut upload, None).await.unwrap() };
        let pull = async {
            let id = StreamIdentifier::new("live".into(), "vvc-ts".into()).unwrap();
            // DESCRIBE waits for both declarations before PLAY requests GOP replay.
            while !handle
                .describe(&id)
                .await
                .is_ok_and(|d| d.video_config.is_some() && (!audio || d.audio_config.is_some()))
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let mut sink = TokioMpscMediaSink::new(sink);
            client()
                .pull(&url, &mut sink, Some(&mut ctrl))
                .await
                .unwrap()
        };
        let record = async {
            let n = 2 * fixture.pictures.len();
            const AAC_PACKETS: u64 = 44;
            let mut frames: Vec<_> = fixture.frames().take(1 + n).collect();
            if audio {
                let mut aac = sample_frames(1).into_iter().filter(MediaFrame::is_audio);
                frames.push(aac.next().unwrap());
                let sample = aac.next().unwrap();
                // 48 kHz AAC-LC, 1024 samples per AU. Keep the clock
                // moving beyond the final VVC presentation timestamp.
                for i in 0..AAC_PACKETS {
                    let mut packet = sample.clone();
                    packet.set_presentation_timestamp_ns(i * 1024 * 1_000_000_000 / 48_000);
                    frames.push(packet);
                }
                frames.sort_by_key(|f| (!f.is_sequence_header(), f.get_decode_timestamp_ns()));
            }
            // RECORD can see AAC before VVC on separate UDP sockets. Feed
            // the reorder window before waiting for PLAY, or the receiver
            // may need to expire A/V synchronization just to publish audio.
            let prefix = if audio {
                frames
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| matches!(f, MediaFrame::Video { .. }))
                    .nth(fixture.pictures.len())
                    .unwrap()
                    .0
            } else {
                2
            };
            let rest = frames.split_off(prefix);
            for f in frames {
                tx.send(f).await.unwrap();
            }
            wait_for_players(&handle, "vvc-ts", 1).await;
            for f in rest {
                tx.send(f).await.unwrap();
            }
            let config = mpegts_adapter::MpegTsMuxConfig::default();
            let mut mux = MpegTsMuxer::new(config).unwrap();
            let mut bytes = BytesMut::new();
            let mut timestamps = Vec::new();
            let mut last = None;
            let mut anchor = None;
            let mut audio_origin = None;
            let mut count = 0;
            let mut audio_count = 0;
            let mut audio_config = false;
            let mut program_dts = 0;
            while count < n || (audio && audio_count < AAC_PACKETS) {
                let frame = rx.recv().await.unwrap();
                if !frame.is_sequence_header() {
                    let dts = frame.get_decode_timestamp_ns();
                    assert!(dts >= program_dts, "DTS {dts} after {program_dts}");
                    program_dts = dts;
                    let ticks =
                        |ns| mpegts_adapter::ns_to_ticks_mod33(ns, config.base_timestamp_ticks);
                    timestamps.push((
                        if frame.is_video() {
                            config.video_pid
                        } else {
                            config.audio_pid
                        },
                        ticks(frame.get_presentation_timestamp_ns()),
                        ticks(dts),
                    ));
                }
                mux.push_frame(&frame, &mut bytes).unwrap();
                if let MediaFrame::AudioConfig { config, .. } = &frame {
                    assert!(audio && matches!(config.as_ref(), AudioConfig::AAC(_)));
                    audio_config = true;
                    continue;
                }
                if let MediaFrame::Audio { .. } = &frame {
                    assert!(audio_config && count > 0);
                    let dts = frame.get_decode_timestamp_ns();
                    let expected = *audio_origin.get_or_insert(dts)
                        + audio_count * 1024 * 1_000_000_000 / 48_000;
                    assert!(
                        dts.abs_diff(expected) <= 1,
                        "{transport:?} AAC packet {audio_count} after {count} video packets, expected {expected} ns, got {dts} ns"
                    );
                    audio_count += 1;
                    continue;
                }
                if let MediaFrame::VideoConfig { config, .. } = &frame {
                    fixture.check_config(config);
                    continue;
                }
                let MediaFrame::Video {
                    payload: VideoFrameUnit::Vvc { unit },
                    ..
                } = &frame
                else {
                    panic!()
                };
                let expected = &fixture.pictures[count % fixture.pictures.len()];
                let vcl = |(n, _): &&(codec_vvc::VvcNalUnit, ())| n.header().nal_unit_type.is_vcl();
                assert!(
                    unit.units()
                        .iter()
                        .filter(vcl)
                        .eq(expected.units().iter().filter(vcl)),
                    "AU {count}"
                );
                let dts = frame.get_decode_timestamp_ns();
                let pts = frame.get_presentation_timestamp_ns();
                assert!(last.is_none_or(|prev| prev < dts) && dts <= pts);
                last = Some(dts);
                let rank = (count / fixture.poc.len() * (fixture.poc.len() + 1)) as u64
                    + fixture.poc[count % fixture.poc.len()];
                let offset = i128::from(pts) - i128::from(rank) * 1_000_000_000 / 30;
                assert!(
                    offset.abs_diff(*anchor.get_or_insert(offset)) <= 1,
                    "AU {count}: {pts}"
                );
                count += 1;
            }
            if audio {
                // Audio starts at the presentation of POC 0. The first decoded
                // picture is POC 7, so a zero DTS is not a shared PTS origin.
                // RECORD and PLAY each project one SR per clock, with half a
                // tick of rounding and three ns for fixed-point conversions.
                let per_hop =
                    500_000_000_u64.div_ceil(90_000) + 500_000_000_u64.div_ceil(48_000) + 3;
                let video = anchor.unwrap();
                let first_audio = audio_origin.unwrap();
                assert!(
                    video.abs_diff(i128::from(first_audio)) <= u128::from(2 * per_hop),
                    "{transport:?} POC 0 at {video} ns, first AAC at {first_audio} ns"
                );
            }
            let (packets, remainder) = bytes.as_chunks::<{ mpegts_formats::TS_PACKET_LEN }>();
            assert!(remainder.is_empty());
            let pts_dts: Vec<_> = packets
                .iter()
                .map(|packet| TsPacket::decode_exact(packet.as_slice()).unwrap())
                .filter(|p| {
                    p.payload_unit_start_indicator
                        && (p.pid == config.video_pid || p.pid == config.audio_pid)
                })
                .map(|p| {
                    let (pes, _) = PesHeader::decode_prefix(p.payload.as_ref()).unwrap();
                    let pts = pes.pts.unwrap();
                    (p.pid, pts, pes.dts.unwrap_or(pts))
                })
                .collect();
            assert_eq!(pts_dts, timestamps);
            ctl.send(ClientControl::Stop).await.unwrap();
            drop(tx);
        };
        tokio::join!(Box::pin(push), Box::pin(pull), record);
        stop.cancel();
    };
    timeout(Duration::from_secs(20), async {
        let (center, server, ()) = tokio::join!(
            center.run_until(stop.cancelled()),
            srv.run_until(stop.clone()),
            Box::pin(clients)
        );
        center.unwrap();
        server.unwrap();
    })
    .await
    .unwrap();
}
