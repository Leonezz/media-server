use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Weak},
    time::Instant,
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        RtpWireTransport, TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId,
        WireTap,
    },
};
use media_core::MediaFrame;
use rtp_adapter::engine::{
    RtpEgressTrackEngine, RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine,
};
use rtp_formats::{
    codec::vvc::RtpVvcApsSource,
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    mux::RtpFeedbackEvent,
    srtp::{SrtpContextPair, SrtpProfile},
    track_engine::RtpTrackEngine,
};
use rtsp_formats::{
    RtspMessage, header::transport::TransportHeader, interleaved::RtspInterleavedPacket,
    response::RtspResponse,
};
use sdp_formats::session::SDPMediaType;
use smallvec::SmallVec;
use tokio_util::{bytes::Bytes, codec::Encoder};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use super::{
    DialogRole, RtspClientEngine, RtspClientEvent, RtspClientPhase, RtspNegotiatedTransport,
    RtspSrtpPolicy, RtspUdpOutbound,
};
use crate::{
    errors::{RtspClientError, RtspClientResult},
    sdp::RtspTrackDescriptor,
};

const LINEAGE_TIMESTAMP_RING_CAP: usize = 32;

enum ClientTrackPipeline {
    Ingest(Box<RtpIngestTrackEngine>),
    Egress(RtpEgressTrackEngine),
}

type LineagePackets = SmallVec<[(u16, TapUnitId); 4]>;
pub(super) type ResolvedPackets = (SmallVec<[TapUnitId; 4]>, u16);

/// Keep recent packet groups for frame assembly, plus the sources of units
/// still held by the transport or codec. Only consulted with WireTap enabled.
#[derive(Debug, Default)]
struct TrackLineageRing {
    highest_rx_seq: Option<u16>,
    entries: BTreeMap<u32, LineagePackets>,
    recent: VecDeque<u32>,
    prune_at: usize,
    // A sequence restart may reuse both parts of a key while its first
    // picture is still queued. Move its IDs aside until that AU is emitted.
    held: Vec<(Weak<[u16]>, LineagePackets)>,
    // Freeze IDs while the supplying AU is still available. An APS can
    // outlive the timestamp ring and even a complete sequence-number wrap.
    suffixes: Vec<(RtpVvcApsSource, ResolvedPackets)>,
}

impl TrackLineageRing {
    /// Report the first missing sequence only when advancing the high water mark.
    fn observe_sequence(&mut self, seq: u16) -> Option<u16> {
        let highest = self.highest_rx_seq.get_or_insert(seq);
        let delta = seq.wrapping_sub(*highest);
        if delta >= 0x8000 {
            return None;
        }
        let expected = highest.wrapping_add(1);
        *highest = seq;
        (delta > 1).then_some(expected)
    }

    /// Snapshot before a packet can release a whole batch of pending AUs.
    /// Geometric pruning amortizes scans of large codec reorder windows.
    fn prune(&mut self, ingest: &RtpIngestTrackEngine) {
        if self.entries.len() > self.prune_at.max(LINEAGE_TIMESTAMP_RING_CAP) {
            let mut keep: HashSet<_> = self.recent.iter().copied().collect();
            ingest.visit_pending_packet_timestamps(|ts| {
                keep.insert(ts);
            });
            self.entries.retain(|ts, _| keep.contains(ts));
            self.prune_at = self.entries.len() * 2;
        }
    }

    fn protect_pending(&mut self, ingest: &RtpIngestTrackEngine, ts: u32, seq: u16) {
        let Some(raw) = self.entries.get_mut(&ts) else {
            return;
        };
        let Some(group) = ingest.pending_packet_group(ts, seq) else {
            return;
        };
        let key = Arc::downgrade(group);
        self.held.retain(|(old, _)| old.strong_count() != 0);
        if self.held.iter().any(|(old, _)| old.ptr_eq(&key)) {
            return;
        }
        let members = if raw.iter().map(|(s, _)| s).eq(group.iter()) {
            std::mem::take(raw)
        } else {
            let wanted: HashSet<_> = group.iter().copied().collect();
            let mut selected = LineagePackets::new();
            raw.retain(|pair| {
                if wanted.contains(&pair.0) {
                    selected.push(*pair);
                    return false;
                }
                true
            });
            selected
        };
        self.held.push((key, members));
    }

    fn record(&mut self, rtp_ts: u32, seq: u16, unit_id: TapUnitId) {
        if let Some(list) = self.entries.get_mut(&rtp_ts) {
            // Only transport-admitted packets reach this point. Reuse
            // after a sequence wrap is a new observation, not a duplicate.
            if let Some((_, id)) = list.iter_mut().find(|(s, _)| *s == seq) {
                *id = unit_id;
            } else {
                list.push((seq, unit_id));
            }
            return;
        }
        if self.recent.len() == LINEAGE_TIMESTAMP_RING_CAP {
            self.recent.pop_front();
        }
        self.recent.push_back(rtp_ts);
        self.entries
            .insert(rtp_ts, smallvec::smallvec![(seq, unit_id)]);
    }

    fn resolve_frame(&mut self, item: &RtpIngestFrame) -> ResolvedPackets {
        let Some(ts) = item.packet_timestamp else {
            return (SmallVec::new(), 0);
        };
        let Some(sequences) = item.packet_sequences.as_ref() else {
            return Self::resolve(self.entries.get(&ts), None);
        };
        let held = self
            .held
            .iter()
            .position(|(key, _)| std::ptr::eq(key.as_ptr(), Arc::as_ptr(sequences)));
        let raw = held
            .map(|i| &self.held[i].1)
            .or_else(|| self.entries.get(&ts));
        let (mut units, mut missing) = Self::resolve(raw, Some(sequences));
        let suffixes = item.vvc_aps_sources.as_deref().unwrap_or_default();
        if item.frame.is_sequence_header() {
            if !suffixes.is_empty() {
                let mut previous = SmallVec::<[TapUnitId; 4]>::new();
                let mut seen = HashSet::new();
                for source in suffixes {
                    if let Some((_, (ids, lost))) =
                        self.suffixes.iter().find(|(old, _)| old == source)
                    {
                        previous.extend(ids.iter().copied().filter(|id| seen.insert(*id)));
                        missing = missing.saturating_add(*lost);
                    } else {
                        missing = missing.saturating_add(source.sequences().count() as u16);
                    }
                }
                previous.append(&mut units);
                units = previous;
            }
        } else {
            for source in suffixes {
                let seqs: SmallVec<[_; 4]> = source.sequences().collect();
                let resolved = Self::resolve(raw, Some(&seqs));
                self.suffixes.retain(|(old, _)| !old.same_slot(source));
                self.suffixes.push((*source, resolved));
            }
            // A configuration precedes its AU. Once the AU is delivered
            // retire exactly its members, including when two groups share TS.
            if let Some(i) = held {
                self.held.swap_remove(i);
            } else if let Some(raw) = self.entries.get_mut(&ts) {
                if raw.len() == units.len() {
                    self.entries.remove(&ts);
                } else {
                    let done: HashSet<_> = sequences.iter().copied().collect();
                    raw.retain(|(seq, _)| !done.contains(seq));
                }
            }
        }
        (units, missing)
    }

    fn resolve(raw: Option<&LineagePackets>, sequences: Option<&[u16]>) -> ResolvedPackets {
        let Some(raw_list) = raw else {
            return (
                SmallVec::new(),
                sequences.map_or(0, |seqs| seqs.len() as u16),
            );
        };
        if let Some(sequences) = sequences {
            // Other pictures may legitimately occupy the sequence numbers
            // between this AU's packets. Use the actual ordered contributors.
            if raw_list.iter().map(|(s, _)| s).eq(sequences) {
                return (raw_list.iter().map(|(_, id)| *id).collect(), 0);
            }
            let by_seq: BTreeMap<_, _> = raw_list.iter().copied().collect();
            let units: SmallVec<[_; 4]> = sequences
                .iter()
                .filter_map(|seq| by_seq.get(seq).copied())
                .collect();
            let missing = sequences.len() - units.len();
            return (units, missing as u16);
        }
        if raw_list.len() <= 1 {
            let units = raw_list.iter().map(|(_, id)| *id).collect();
            return (units, 0);
        }
        let mut sorted = raw_list.clone();
        let anchor_seq = sorted[0].0;
        sorted.sort_by_key(|(seq, _)| seq.wrapping_sub(anchor_seq) as i16);

        let mut missing_fragments = 0u16;
        for pair in sorted.windows(2) {
            let gap = pair[1].0.wrapping_sub(pair[0].0).saturating_sub(1);
            if gap < 0x8000 {
                missing_fragments = missing_fragments.saturating_add(gap);
            }
        }
        let units = sorted.into_iter().map(|(_, id)| id).collect();
        (units, missing_fragments)
    }
}

/// The packetizer owns the remaining payload. Keep just the frame metadata
/// here so a multi-batch sample produces a single lineage event.
pub(super) struct PendingSample {
    track: usize,
    is_keyframe: bool,
    units: SmallVec<[TapUnitId; 4]>,
}

pub(super) struct ClientTrackState {
    descriptor: RtspTrackDescriptor,
    transport: RtspNegotiatedTransport,
    pub(super) rtp_engine: RtpTrackEngine,
    srtp: Option<SrtpContextPair>,
    pub(super) srtp_profile: Option<SrtpProfile>,
    drops: rtp_session::errors::PacketDrops,
    pipeline: ClientTrackPipeline,
    remote_ssrc: Option<u32>,
    lineage: TrackLineageRing,
    draining_lineage: Option<Box<TrackLineageRing>>,
}

impl ClientTrackState {
    fn malformed(
        &mut self,
        track_index: usize,
        rtcp: bool,
        bytes: usize,
        error: &rtp_session::errors::RtpSessionError,
    ) {
        if let Some(count) = self.drops.record(rtcp) {
            yams_diagnostics::log_failure!(
                DEBUG,
                "rtp.decode",
                error,
                yams_diagnostics::Diagnostic::diagnostic_or(error, "rtp.malformed"),
                "Discarding malformed RTSP client track packet",
                track_index = track_index,
                rtcp = rtcp,
                bytes = bytes,
                count = count
            );
        }
    }

    pub(super) fn deadline(&self, sink_ready: bool) -> Instant {
        let rtcp = self.rtp_engine.poll_timeout();
        match &self.pipeline {
            ClientTrackPipeline::Ingest(ingest) if sink_ready || !ingest.has_pending_batch() => {
                ingest
                    .poll_timeout()
                    .map_or(rtcp, |watchdog| rtcp.min(watchdog))
            }
            _ => rtcp,
        }
    }

    fn wire_transport(&self, is_rtcp: bool) -> RtpWireTransport {
        match self.transport {
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            } => RtpWireTransport::TcpInterleaved {
                channel: if is_rtcp { rtcp_channel } else { rtp_channel },
            },
            RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp,
                remote_rtp,
                remote_rtcp,
            } => {
                if is_rtcp {
                    RtpWireTransport::Udp {
                        local: local_rtcp,
                        remote: remote_rtcp,
                    }
                } else {
                    RtpWireTransport::Udp {
                        local: local_rtp,
                        remote: remote_rtp,
                    }
                }
            }
            RtspNegotiatedTransport::UdpMulticast {
                group_ip,
                rtp_port,
                rtcp_port,
                ..
            } => {
                let port = if is_rtcp { rtcp_port } else { rtp_port };
                let addr = SocketAddr::new(group_ip, port);
                RtpWireTransport::Udp {
                    local: addr,
                    remote: addr,
                }
            }
        }
    }
}

impl RtspClientEngine {
    pub(super) fn poll_tracks<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        for idx in 0..self.tracks.len() {
            if let Some(compound) = self.tracks[idx]
                .rtp_engine
                .poll_rtcp(now, rtcp_jitter_factor)?
            {
                let raw = compound.encode_to_bytes()?;
                self.enqueue_track_packet(now, idx, true, None, raw, tap)?;
            }

            let flushed = match self.tracks[idx].pipeline {
                ClientTrackPipeline::Ingest(ref mut ingest)
                    if self.read_idle_since.is_some() || !ingest.has_pending_batch() =>
                {
                    Some(ingest.poll_watchdog(now)?)
                }
                _ => None,
            };
            if let Some(out) = flushed {
                self.handle_ingest_output(now, idx, out, tap);
            }
        }

        if self.read_idle_since.is_some() {
            self.interleave.expire(
                now,
                Self::emit_ingress(
                    now,
                    tap,
                    &mut self.tap_seq,
                    &mut self.frames_received,
                    &mut self.events,
                ),
            );
        }
        Ok(())
    }

    /// Drain one batch after the last datagram at a clean EOF. Return true
    /// once all tracks have finished so delivery can close after their events.
    pub(crate) fn finish_ingest<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> bool {
        let mut finished = true;
        for idx in 0..self.tracks.len() {
            if let ClientTrackPipeline::Ingest(ingest) = &mut self.tracks[idx].pipeline {
                let out = ingest.finish();
                finished &= !out.more;
                self.handle_ingest_output(now, idx, out, tap);
            }
        }
        if finished {
            self.interleave.finish(Self::emit_ingress(
                now,
                tap,
                &mut self.tap_seq,
                &mut self.frames_received,
                &mut self.events,
            ));
        }
        finished
    }

    pub(super) fn send_bye<T: WireTap>(&mut self, now: Instant, tap: &mut T) {
        for idx in 0..self.tracks.len() {
            if let Err(error) = self.enqueue_bye(now, idx, tap) {
                log_failure!(
                    WARN,
                    "rtsp.bye",
                    &error,
                    reason!("rtsp.bye_failed"),
                    "Could not queue RTCP BYE during teardown",
                    track_index = idx
                );
            }
        }
    }

    fn enqueue_bye<T: WireTap>(
        &mut self,
        now: Instant,
        idx: usize,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let bye = self.tracks[idx]
            .rtp_engine
            .build_bye(now, Some("client teardown".to_owned()))
            .ctx(RtspClientError::Bye, |e| {
                frame!("rtcp.build_bye").with_reason(e.diagnostic())
            })?;
        let raw = bye.encode_to_bytes().ctx(RtspClientError::Bye, |e| {
            frame!("rtcp.encode_bye").with_reason(e.diagnostic())
        })?;
        self.enqueue_track_packet(now, idx, true, None, raw, tap)
            .at(RtspClientError::Bye)?;
        Ok(())
    }

    /// Process an inbound UDP RTP or RTCP datagram received on `track_index`.
    pub fn handle_udp_datagram<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.resume_read_idle(now);
        self.total_rx_bytes = self.total_rx_bytes.saturating_add(data.len() as u64);
        let payload = Bytes::copy_from_slice(data);
        self.process_inbound_track_packet(now, track_index, is_rtcp, payload, tap)
    }

    /// Send an immediate RTCP `PLI` compound packet on all active inbound `Play` video tracks.
    pub fn request_keyframe<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        for idx in 0..self.tracks.len() {
            if !matches!(self.tracks[idx].pipeline, ClientTrackPipeline::Ingest(_))
                || !matches!(self.tracks[idx].descriptor.media_type, SDPMediaType::Video)
            {
                continue;
            }
            let Some(remote_ssrc) = self.tracks[idx].remote_ssrc else {
                continue;
            };
            let pli = self.tracks[idx].rtp_engine.build_pli(remote_ssrc);
            if T::ENABLED {
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::Feedback {
                        kind: "PLI",
                        direction: TapDir::Tx,
                        detail: format!("media_ssrc={remote_ssrc:#010x}"),
                    }),
                );
            }
            let compound = self.tracks[idx].rtp_engine.build_rtcp_report(
                now,
                rtcp_jitter_factor,
                vec![RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli))],
            )?;
            let raw = compound.encode_to_bytes()?;
            self.enqueue_track_packet(now, idx, true, None, raw, tap)?;
        }
        Ok(())
    }

    /// Accept one frame and hand off at most one RTP batch. While
    /// [`Self::has_pending_sample`] is true, drain the transport and call
    /// [`Self::resume_egress`] before submitting the next frame.
    pub fn push_media_frame<T: WireTap>(
        &mut self,
        now: Instant,
        frame: MediaFrame,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.phase != RtspClientPhase::Recording {
            return Err(RtspClientError::Protocol(format!(
                "cannot push media frame while in phase {:?}",
                self.phase
            )));
        }

        if self.has_pending_sample() {
            return Err(rtp_adapter::errors::RtpAdapterError::PendingSample.into());
        }
        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        if !is_video && !is_audio {
            return Ok(());
        }

        let Some(track_idx) = self.tracks.iter().position(|t| {
            matches!(t.pipeline, ClientTrackPipeline::Egress(_))
                && ((is_video && matches!(t.descriptor.media_type, SDPMediaType::Video))
                    || (is_audio && matches!(t.descriptor.media_type, SDPMediaType::Audio)))
        }) else {
            return Err(RtspClientError::UnannouncedTrack {
                codec: frame.get_codec_name(),
                configuration: frame.is_sequence_header(),
            });
        };

        let is_keyframe = frame.is_video_key_frame();
        let ClientTrackPipeline::Egress(egress) = &mut self.tracks[track_idx].pipeline else {
            unreachable!("only egress tracks match a publication");
        };
        egress.begin_frame(frame)?;
        if egress.has_pending() {
            self.pending_sample = Some(PendingSample {
                track: track_idx,
                is_keyframe,
                units: SmallVec::new(),
            });
            self.resume_egress(now, tap)?;
        }
        Ok(())
    }

    /// A configuration-only frame leaves no RTP packet or continuation.
    pub fn has_pending_sample(&self) -> bool {
        self.pending_sample.is_some()
    }

    /// Do not append another burst behind a partial TCP write or an unsent
    /// datagram. RTSP control messages and RTCP can still be queued.
    pub fn can_resume_egress(&self) -> bool {
        self.is_recording()
            && self.has_pending_sample()
            && !self.has_pending_outbound()
            && !self.has_pending_udp()
    }

    pub(super) fn cancel_pending_sample(&mut self) {
        if let Some(sample) = self.pending_sample.take()
            && let ClientTrackPipeline::Egress(egress) = &mut self.tracks[sample.track].pipeline
        {
            egress.cancel_pending();
        }
    }

    /// Continue a partially submitted access unit without re-packetizing it.
    pub fn resume_egress<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        if !self.can_resume_egress() {
            return Ok(());
        }
        let mut sample = self.pending_sample.take().expect("pending publication");
        let track_idx = sample.track;
        let ClientTrackPipeline::Egress(egress) = &mut self.tracks[track_idx].pipeline else {
            unreachable!("only egress tracks own a pending sample");
        };
        let packets = egress.take_transport_batch()?;
        let more = egress.has_pending();
        for pkt in packets {
            let raw = pkt.encode_to_bytes()?;
            let unit_id =
                self.enqueue_track_packet(now, track_idx, false, Some(&pkt.header), raw, tap)?;
            self.tracks[track_idx].rtp_engine.on_outbound_rtp(now, &pkt);
            if T::ENABLED
                && let Some(id) = unit_id
            {
                sample.units.push(id);
            }
            self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
        }
        if more {
            self.pending_sample = Some(sample);
            return Ok(());
        }
        self.frames_published = self.frames_published.saturating_add(1);
        if T::ENABLED && !sample.units.is_empty() {
            let frame_seq = self.tap_seq.next_frame_seq();
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: None,
                    frame_seq,
                    units: sample.units,
                    missing_fragments: 0,
                    is_keyframe: sample.is_keyframe,
                }),
            );
        }
        Ok(())
    }

    pub(super) fn commit_track_setup(
        &mut self,
        now: Instant,
        track_index: usize,
        response: &RtspResponse,
    ) -> RtspClientResult<()> {
        let presentation = self
            .presentation
            .as_ref()
            .ok_or(RtspClientError::NoSupportedMediaTracks)?;
        let descriptor = presentation
            .tracks
            .get(track_index)
            .cloned()
            .ok_or_else(|| {
                RtspClientError::Protocol(format!("missing track descriptor {track_index}"))
            })?;

        let server_th = response.headers().transport().ok_or_else(|| {
            RtspClientError::Protocol("SETUP 200 OK missing valid Transport header".to_owned())
        })?;

        let negotiated_tcp = match server_th.profile {
            Some(p) => p.is_tcp(),
            None => !self.use_udp,
        };

        let negotiated_transport = if negotiated_tcp {
            let default_rtp = (track_index as u8).saturating_mul(2);
            let (rtp_ch, rtcp_ch) = server_th
                .interleaved
                .unwrap_or((default_rtp, default_rtp.saturating_add(1)));
            self.interleaved_channels
                .insert(rtp_ch, (self.tracks.len(), false));
            if rtcp_ch != rtp_ch {
                self.interleaved_channels
                    .insert(rtcp_ch, (self.tracks.len(), true));
            }
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel: rtp_ch,
                rtcp_channel: rtcp_ch,
            }
        } else if matches!(
            server_th.cast,
            Some(rtsp_formats::header::transport::TransportCast::Multicast)
        ) {
            let group_ip = server_th.multicast_destination_ip()?.ok_or_else(|| {
                RtspClientError::Protocol(
                    "multicast SETUP 200 OK missing destination address".to_owned(),
                )
            })?;
            let (rtp_port, rtcp_port) = server_th.validate_multicast_ports()?;
            RtspNegotiatedTransport::UdpMulticast {
                group_ip,
                rtp_port,
                rtcp_port,
                ttl: server_th.ttl,
            }
        } else {
            let (local_rtp, local_rtcp) = self
                .staged_udp_ports
                .get(&track_index)
                .copied()
                .unwrap_or_else(|| {
                    (
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                    )
                });
            let (srv_rtp_port, srv_rtcp_port) = server_th.server_port.ok_or_else(|| {
                RtspClientError::Protocol(
                    "UDP SETUP 200 OK missing server_port parameter in Transport header".to_owned(),
                )
            })?;
            let remote_ip = resolve_server_media_ip(&server_th, self.peer_ip);
            RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp,
                remote_rtp: SocketAddr::new(remote_ip, srv_rtp_port),
                remote_rtcp: SocketAddr::new(remote_ip, srv_rtcp_port),
            }
        };

        let remote_ssrc = server_th.ssrc_list.first().copied();
        let mut local_ssrc = self.config.base_local_ssrc.wrapping_add(track_index as u32);
        // Avoid colliding with SSRCs advertised by the remote SDP (`a=ssrc:`),
        // the `SETUP` `Transport` header, or another local track in this session.
        while descriptor.remote_ssrcs.contains(&local_ssrc)
            || server_th.ssrc_list.contains(&local_ssrc)
            || self
                .tracks
                .iter()
                .any(|t| t.rtp_engine.local_ssrc() == local_ssrc)
        {
            local_ssrc = local_ssrc.wrapping_add(1);
        }

        let requested_srtp = self
            .staged_srtp_requests
            .remove(&track_index)
            .unwrap_or(false);
        let negotiated_savp = server_th.profile.is_some_and(|p| p.is_savp());
        let (srtp, srtp_profile) = if requested_srtp && negotiated_savp {
            let crypto = descriptor.crypto.as_ref().ok_or_else(|| {
                RtspClientError::UnsupportedTransport {
                    method: "SETUP",
                    detail: "missing SDES key material for negotiated SAVP track".to_owned(),
                }
            })?;
            let profile = SrtpProfile::from_sdes_suite(&crypto.suite).ok_or_else(|| {
                RtspClientError::UnsupportedTransport {
                    method: "SETUP",
                    detail: "unsupported SDES SRTP suite".to_owned(),
                }
            })?;
            let pair = SrtpContextPair::from_sdes_master_with_local_ssrc(
                profile,
                &crypto.key_salt,
                local_ssrc,
            )?;
            (Some(pair), Some(profile))
        } else if requested_srtp && self.config.srtp == RtspSrtpPolicy::Required {
            return Err(RtspClientError::UnsupportedTransport {
                method: "SETUP",
                detail: "server downgraded required SRTP track to plaintext transport".to_owned(),
            });
        } else {
            (None, None)
        };

        let mtu = self.config.media_mtu(srtp_profile);
        let pipeline = match self.role {
            DialogRole::Play => {
                let mut ingest = RtpIngestTrackEngine::from_sdp(
                    descriptor.media_type.clone(),
                    &descriptor.rtpmap,
                    descriptor.fmtp.as_ref(),
                    self.config.reorder_capacity,
                    self.config.max_gap_wait,
                )?
                .with_layer_id(presentation.video_layer_id(track_index));
                if matches!(descriptor.media_type, SDPMediaType::Audio)
                    && let Some((te_pt, te_rate)) = descriptor.telephone_event
                {
                    ingest = ingest.with_telephone_event_pt(te_pt, te_rate);
                }
                ClientTrackPipeline::Ingest(Box::new(ingest))
            }
            DialogRole::Publish => ClientTrackPipeline::Egress(RtpEgressTrackEngine::from_sdp(
                local_ssrc,
                &descriptor.rtpmap,
                descriptor.fmtp.as_ref(),
                mtu,
            )?),
        };

        let clock_rate = match &pipeline {
            ClientTrackPipeline::Ingest(i) => i.clock_rate(),
            ClientTrackPipeline::Egress(e) => e.clock_rate(),
        };
        let session_bw_bytes_per_sec = descriptor
            .bandwidth_kbps
            .map(|kbps| kbps.saturating_mul(125).max(1_000))
            .unwrap_or(10_000);
        let history_cap = match self.role {
            DialogRole::Play => 0,
            DialogRole::Publish => 512,
        };
        let rtp_engine = RtpTrackEngine::new_with_jitter(
            local_ssrc,
            clock_rate,
            session_bw_bytes_per_sec,
            Some(self.config.user_agent.clone()),
            history_cap,
            self.anchor.reanchor_at(now),
            1.0,
        )
        .with_codec(
            descriptor.rtpmap.payload_type,
            descriptor.rtpmap.encoding_name.clone(),
        );

        let committed_idx = self.tracks.len();
        self.events.push_back(RtspClientEvent::TrackSetupCompleted {
            track_index: committed_idx,
            media_type: descriptor.media_type.clone(),
            encoding_name: descriptor.rtpmap.encoding_name.clone(),
            transport: negotiated_transport.clone(),
        });

        if let ClientTrackPipeline::Ingest(ingest) = &pipeline {
            self.interleave.add_track(ingest);
        }
        self.tracks.push(ClientTrackState {
            descriptor,
            transport: negotiated_transport,
            rtp_engine,
            srtp,
            srtp_profile,
            drops: Default::default(),
            pipeline,
            remote_ssrc,
            lineage: TrackLineageRing::default(),
            draining_lineage: None,
        });
        Ok(())
    }

    pub(super) fn process_inbound_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(());
        };
        let wire_transport = track.wire_transport(is_rtcp);
        let payload = if let Some(ref mut srtp) = track.srtp {
            let res = if is_rtcp {
                srtp.inbound.unprotect_rtcp(&payload)
            } else {
                srtp.inbound.unprotect_rtp(&payload)
            };
            match res {
                Ok(plain) => Bytes::from(plain),
                Err(error) => {
                    let error = rtp_session::errors::RtpSessionError::from(error);
                    track.malformed(track_index, is_rtcp, payload.len(), &error);
                    return Ok(());
                }
            }
        } else {
            payload
        };

        if is_rtcp {
            if T::ENABLED {
                let unit_id = self.tap_seq.next_unit_id();
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: unit_id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::Rtcp {
                            transport: wire_transport,
                        },
                        payload: payload.clone(),
                    },
                );
            }

            let (compound, feedback_events) =
                match track.rtp_engine.on_inbound_rtcp_bytes(now, &payload) {
                    Ok(packet) => packet,
                    Err(error) => {
                        track.malformed(track_index, is_rtcp, payload.len(), &error);
                        return Ok(());
                    }
                };
            if let ClientTrackPipeline::Ingest(ingest) = &mut track.pipeline
                && let Some(out) = self.interleave.on_rtcp_bye(ingest, now, &compound)
            {
                self.handle_ingest_output(now, track_index, out, tap);
            }
            let mut retransmit: Vec<RtpTrivialPacket> = Vec::new();
            let mut keyframe_requested = false;
            for fb in feedback_events {
                match fb {
                    RtpFeedbackEvent::Nack {
                        lost_seqs,
                        retransmit_packets,
                        ..
                    } => {
                        if T::ENABLED {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::Feedback {
                                    kind: "NACK",
                                    direction: TapDir::Rx,
                                    detail: format!(
                                        "lost={lost_seqs:?}, retransmitted={}",
                                        retransmit_packets.len()
                                    ),
                                }),
                            );
                        }
                        retransmit.extend(retransmit_packets);
                    }
                    RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                        if T::ENABLED {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::Feedback {
                                    kind: "PLI",
                                    direction: TapDir::Rx,
                                    detail: format!("media_ssrc={media_ssrc:#010x}"),
                                }),
                            );
                        }
                        keyframe_requested = true;
                    }
                    RtpFeedbackEvent::Fir {
                        media_ssrc, seq_nr, ..
                    } => {
                        if T::ENABLED {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::Feedback {
                                    kind: "FIR",
                                    direction: TapDir::Rx,
                                    detail: format!("media_ssrc={media_ssrc:#010x}, seq={seq_nr}"),
                                }),
                            );
                        }
                        keyframe_requested = true;
                    }
                }
            }
            for pkt in retransmit {
                let raw = pkt.encode_to_bytes()?;
                self.enqueue_track_packet(now, track_index, false, Some(&pkt.header), raw, tap)?;
                self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
            }
            if keyframe_requested {
                self.events.push_back(RtspClientEvent::KeyFrameRequested);
            }
            return Ok(());
        }

        // Dedicated RTP channel
        let pkt = match track.rtp_engine.on_inbound_rtp_bytes(now, &payload) {
            Ok(packet) => packet,
            Err(error) => {
                track.malformed(track_index, is_rtcp, payload.len(), &error);
                return Ok(());
            }
        };
        self.rtp_packets_received = self.rtp_packets_received.saturating_add(1);
        let seq = pkt.header.sequence_number;
        let timestamp = pkt.header.timestamp;
        // Report every received unit, including packets the transport
        // discards. Only accepted packets can contribute to a frame.
        let unit_id = T::ENABLED.then(|| {
            let unit_id = self.tap_seq.next_unit_id();
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::Rtp {
                        transport: wire_transport,
                        ssrc: pkt.header.ssrc,
                        payload_type: pkt.header.payload_type(),
                        seq,
                        timestamp: pkt.header.timestamp,
                        marker: pkt.header.marker,
                        is_rtx: false,
                    },
                    payload,
                },
            );
            unit_id
        });

        let ClientTrackPipeline::Ingest(ingest) = &mut track.pipeline else {
            return Ok(());
        };
        if T::ENABLED {
            ingest.enable_packet_lineage();
            track.lineage.prune(ingest);
            if track.remote_ssrc == Some(pkt.header.ssrc) {
                track.lineage.protect_pending(ingest, timestamp, seq);
            }
        }
        let out = ingest.push_rtp(now, pkt)?;
        if let Some(ssrc) = out.accepted_ssrc {
            if track.remote_ssrc != Some(ssrc) {
                let previous = std::mem::take(&mut track.lineage);
                track.draining_lineage =
                    (T::ENABLED && out.draining_ssrc.is_some()).then(|| Box::new(previous));
                track.remote_ssrc = Some(ssrc);
            }
            if let Some(unit_id) = unit_id {
                if let Some(expected) = track.lineage.observe_sequence(seq) {
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::SequenceGap {
                            track_key: track_index as u64,
                            expected_seq: u64::from(expected),
                            actual_seq: u64::from(seq),
                        }),
                    );
                }
                track.lineage.record(timestamp, seq, unit_id);
            }
        }
        self.handle_ingest_output(now, track_index, out, tap);
        Ok(())
    }

    // A rejected packet can produce a diagnostic without any media or DTMF.
    fn handle_ingest_output<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        out: RtpIngestOutput,
        tap: &mut T,
    ) {
        yams_diagnostics::log_samples!(out.diagnostics);
        let track = &mut self.tracks[track_index];
        if out.draining_ssrc.is_none() && !out.frames.is_empty() {
            track.draining_lineage = None;
        }
        let ClientTrackPipeline::Ingest(ingest) = &track.pipeline else {
            unreachable!("media output belongs to an ingest track")
        };
        self.interleave.push(
            now,
            ingest,
            out,
            |item| {
                if !T::ENABLED {
                    return (None, 0);
                }
                let (units, missing_fragments) = track
                    .draining_lineage
                    .as_deref_mut()
                    .unwrap_or(&mut track.lineage)
                    .resolve_frame(item);
                let heap = if units.spilled() {
                    units.capacity().saturating_mul(size_of::<TapUnitId>())
                } else {
                    0
                };
                (Some((units, missing_fragments)), heap)
            },
            Self::emit_ingress(
                now,
                tap,
                &mut self.tap_seq,
                &mut self.frames_received,
                &mut self.events,
            ),
        );
    }

    // Assign IDs in delivery order. Packet evidence was resolved against
    // the original track before it could advance or switch SSRC.
    fn emit_ingress<'a, T: WireTap>(
        now: Instant,
        tap: &'a mut T,
        tap_seq: &'a mut TapSequencer,
        frames_received: &'a mut u64,
        events: &'a mut VecDeque<RtspClientEvent>,
    ) -> impl FnMut(Instant, MediaFrame, Option<ResolvedPackets>) + 'a {
        move |received_at, frame, lineage| {
            let frame_seq = tap_seq.next_frame_seq();
            if let Some((units, missing_fragments)) = lineage {
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        source: None,
                        frame_seq,
                        units,
                        missing_fragments,
                        is_keyframe: frame.is_video_key_frame(),
                    }),
                );
            }
            *frames_received = frames_received.saturating_add(1);
            events.push_back(RtspClientEvent::MediaFrame(SequencedMediaFrame {
                frame_seq,
                received_at,
                frame,
            }));
        }
    }

    fn enqueue_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        rtp_hdr: Option<&rtp_formats::header::RtpHeader>,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<Option<TapUnitId>> {
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(None);
        };
        let wire_transport = track.wire_transport(is_rtcp);
        let unit_id = if T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let kind = match (is_rtcp, rtp_hdr) {
                (false, Some(hdr)) => TapTransportKind::Rtp {
                    transport: wire_transport,
                    ssrc: hdr.ssrc,
                    payload_type: hdr.payload_type(),
                    seq: hdr.sequence_number,
                    timestamp: hdr.timestamp,
                    marker: hdr.marker,
                    is_rtx: false,
                },
                _ => TapTransportKind::Rtcp {
                    transport: wire_transport,
                },
            };
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind,
                    payload: payload.clone(),
                },
            );
            Some(id)
        } else {
            None
        };
        let payload = if let Some(ref mut srtp) = track.srtp {
            let protected = if is_rtcp {
                srtp.outbound.protect_rtcp(&payload)?
            } else {
                srtp.outbound.protect_rtp(&payload)?
            };
            Bytes::from(protected)
        } else {
            payload
        };

        match track.transport {
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            } => {
                let channel_id = if is_rtcp { rtcp_channel } else { rtp_channel };
                let was_empty = self.out_buf.is_empty();
                self.codec.encode(
                    RtspMessage::Interleaved(RtspInterleavedPacket::try_new(channel_id, payload)?),
                    &mut self.out_buf,
                )?;
                if was_empty && !self.out_buf.is_empty() {
                    self.pending_write_since = Some(now);
                }
            }
            RtspNegotiatedTransport::UdpUnicast {
                remote_rtp,
                remote_rtcp,
                ..
            } => {
                self.udp_out.push_back(RtspUdpOutbound {
                    track_index,
                    is_rtcp,
                    remote_addr: if is_rtcp { remote_rtcp } else { remote_rtp },
                    payload,
                });
            }
            RtspNegotiatedTransport::UdpMulticast {
                group_ip,
                rtp_port,
                rtcp_port,
                ..
            } => {
                let port = if is_rtcp { rtcp_port } else { rtp_port };
                self.udp_out.push_back(RtspUdpOutbound {
                    track_index,
                    is_rtcp,
                    remote_addr: SocketAddr::new(group_ip, port),
                    payload,
                });
            }
        }
        Ok(unit_id)
    }
}

fn resolve_server_media_ip(th: &TransportHeader, fallback_peer_ip: IpAddr) -> IpAddr {
    for src in &th.src_addr {
        match src {
            rtsp_formats::header::transport::Addr::Host(h)
            | rtsp_formats::header::transport::Addr::HostPort((h, _)) => {
                if let Ok(ip) = h.parse::<IpAddr>()
                    && !ip.is_unspecified()
                {
                    return ip;
                }
            }
            rtsp_formats::header::transport::Addr::Port(_) => {}
        }
    }
    fallback_peer_ip
}
