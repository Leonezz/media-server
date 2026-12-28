//! Shared Sans-I/O transport for a single ICE / DTLS-SRTP association.
//! The caller owns signaling, RTP sessions, media timers and socket I/O.

use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant, SystemTime},
};

use crate::negotiate::{NegotiatedExtMap, NegotiatedVideoFec};
use bytes::Bytes;
use dimpl::SrtpProfile;
use iana_formats::rtp_parameters::is_rfc5761_rtcp_packet_type;
use rtp_formats::{
    errors::{RtpError, RtpResult},
    header::{
        RtpHeaderExtension, RtpHeaderExtensionEntry, decode_transport_wide_cc,
        encode_abs_send_time, encode_transport_wide_cc,
    },
    packet::RtpTrivialPacket,
};
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use yams_diagnostics::FailureCount;

use crate::{
    demux::{DemuxKind, demux_packet},
    dtls::{DtlsPollResult, DtlsSession, DtlsVersion},
    errors::{WebRtcProtoError, WebRtcProtoResult},
    ice::{IceAgent, IceCredentials, IceEvent, IceFailure, IcePoll},
    srtp::SrtpContextPair,
    transport::TransportId,
};

const MAX_PENDING_APP_PACKETS: usize = 256;

#[cfg(test)]
mod tests;

/// Padding received on an SDP-bound source before its first media packet.
/// Keep the original header for RTCP accounting, without starting a reorder
/// window, extending a gap deadline or retaining unbounded RTP extensions.
pub struct EarlyPadding {
    max_age: Duration,
    pending: VecDeque<(Instant, RtpTrivialPacket)>,
}

impl EarlyPadding {
    const MAX_PROBES: usize = 32;
    const MAX_PACKET_BYTES: usize = 2048;
    const MAX_DISTANCE: u16 = 64;

    pub fn new(max_age: Duration) -> Self {
        Self {
            max_age,
            pending: VecDeque::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// PT and BUNDLE routing must have been checked by the receiver.
    pub fn defer(&mut self, now: Instant, announced: Option<u32>, packet: RtpTrivialPacket) {
        if announced != Some(packet.header.ssrc)
            || !packet.is_padding_only()
            || packet.encoded_len() > Self::MAX_PACKET_BYTES
        {
            return;
        }
        self.expire(now);
        if self.pending.iter().any(|(_, p)| {
            p.header.ssrc == packet.header.ssrc
                && p.header.sequence_number == packet.header.sequence_number
        }) {
            return;
        }
        if self.pending.len() == Self::MAX_PROBES {
            self.pending.pop_front();
        }
        self.pending.push_back((now, packet));
    }

    fn expire(&mut self, now: Instant) {
        while self
            .pending
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= self.max_age)
        {
            self.pending.pop_front();
        }
    }

    /// Only the live reorder window can attest to a hole. A close future
    /// probe can wait for another packet, but a jump or source change ends
    /// its eligibility. Report multiple probes in modular sequence order.
    pub fn take_missing(
        &mut self,
        now: Instant,
        ssrc: u32,
        received: u16,
        is_missing: impl Fn(u16) -> bool,
    ) -> Vec<(Instant, RtpTrivialPacket)> {
        let mut ready = Vec::new();
        self.expire(now);
        for _ in 0..self.pending.len() {
            let Some((at, packet)) = self.pending.pop_front() else {
                break;
            };
            if packet.header.ssrc != ssrc {
                continue;
            }
            let seq = packet.header.sequence_number;
            if (1..=Self::MAX_DISTANCE).contains(&seq.wrapping_sub(received)) {
                self.pending.push_back((at, packet));
            } else if (1..=Self::MAX_DISTANCE).contains(&received.wrapping_sub(seq))
                && is_missing(seq)
            {
                ready.push((at, packet));
            }
        }
        ready.sort_unstable_by_key(|(_, p)| {
            std::cmp::Reverse(received.wrapping_sub(p.header.sequence_number))
        });
        ready
    }
}

/// Routing identifiers from a single parse of RFC 8285 extensions.
/// Absence is allowed. An invalid or ambiguous identifier must never be
/// downgraded to an absent one and routed through a payload-type fallback.
#[derive(Debug, Default)]
pub struct InboundExtensions {
    pub mid: Option<Bytes>,
    pub rid: Option<Bytes>,
    pub repaired_rid: Option<Bytes>,
    pub twcc: Option<u16>,
}

impl NegotiatedExtMap {
    pub fn inbound_extensions(
        &self,
        extension: Option<&RtpHeaderExtension>,
    ) -> Option<InboundExtensions> {
        let mut result = InboundExtensions::default();
        let Some(ext) = extension.filter(|_| !self.is_empty()) else {
            return Some(result);
        };
        for entry in ext.parse_entries().ok()? {
            let id = Some(entry.id);
            let target = if id == self.mid {
                &mut result.mid
            } else if id == self.rtp_stream_id {
                &mut result.rid
            } else if id == self.repaired_rtp_stream_id {
                &mut result.repaired_rid
            } else {
                if id == self.transport_wide_cc {
                    result.twcc = decode_transport_wide_cc(&entry.payload);
                }
                continue;
            };
            if target.is_some()
                || entry.payload.is_empty()
                || !entry.payload.iter().all(u8::is_ascii_graphic)
            {
                return None;
            }
            *target = Some(entry.payload);
        }
        Some(result)
    }

    /// WebRTC computes ULPFEC before populating transport-wide sequence and
    /// send-time values. Never clear MID, RID or unknown extensions.
    pub fn fec_mutable_ids(&self) -> Vec<u8> {
        [self.abs_send_time, self.transport_wide_cc]
            .into_iter()
            .flatten()
            .collect()
    }

    pub fn video_fec_receiver(
        &self,
        negotiated: Option<NegotiatedVideoFec>,
        primary_ssrc: Option<u32>,
        primary_pt: u8,
    ) -> Option<rtp_session::fec::FecReceiver> {
        let mode = negotiated?;
        let rx = rtp_session::fec::FecReceiver::new(primary_ssrc).with_media_pt(primary_pt);
        Some(match mode {
            NegotiatedVideoFec::RedUlpFec { .. } => {
                rx.with_mutable_extensions(self.fec_mutable_ids())
            }
            NegotiatedVideoFec::FlexFec { .. } => rx,
        })
    }

    /// Reserve the larger of the media and RTX layouts, including RFC 4588 OSN.
    /// Until DTLS selects a profile the maximum supported authentication tag is required.
    pub fn packetizer_mtu(
        &self,
        mtu: usize,
        mid: &str,
        rid: Option<&str>,
        rtx: bool,
    ) -> RtpResult<usize> {
        let extension_size = |repair| -> RtpResult<usize> {
            Ok(self
                .outbound_extension(Some(mid), rid, repair, SystemTime::UNIX_EPOCH, 0)?
                .map_or(0, |ext| ext.encoded_len()))
        };
        let media = extension_size(false)?;
        let extra = if rtx {
            media.max(extension_size(true)? + 2usize.next_multiple_of(4))
        } else {
            media
        };
        let available = mtu
            .checked_sub(extra + crate::srtp::MAX_RTP_TAG_LEN)
            .ok_or(RtpError::MTUTooSmall(mtu))?;
        // Generated packets include up to three padding bytes, with a word-aligned header.
        let aligned = available & !3;
        if aligned < 16 {
            return Err(RtpError::MTUTooSmall(mtu));
        }
        Ok(aligned)
    }

    pub fn outbound_extension(
        &self,
        mid: Option<&str>,
        rid: Option<&str>,
        repair: bool,
        wall: SystemTime,
        seq: u16,
    ) -> RtpResult<Option<RtpHeaderExtension>> {
        if self.is_empty() {
            return Ok(None);
        }
        let mut entries = Vec::with_capacity(4);
        let mut add = |id: u8, payload: &[u8]| {
            entries.push(RtpHeaderExtensionEntry {
                id,
                payload: Bytes::copy_from_slice(payload),
            });
        };
        if let (Some(id), Some(value)) = (self.mid, mid.filter(|v| !v.is_empty())) {
            add(id, value.as_bytes());
        }
        if let Some(id) = self.abs_send_time {
            add(id, &encode_abs_send_time(wall));
        }
        if let Some(id) = self.transport_wide_cc {
            add(id, &encode_transport_wide_cc(seq));
        }
        let rid_id = if repair {
            self.repaired_rtp_stream_id
        } else {
            self.rtp_stream_id
        };
        if let (Some(id), Some(value)) = (rid_id, rid.filter(|v| !v.is_empty())) {
            add(id, value.as_bytes());
        }
        if entries.is_empty() {
            Ok(None)
        } else {
            RtpHeaderExtension::from_entries(&entries).map(Some)
        }
    }
}

/// A physical socket write. TURN encapsulation has already been applied.
#[derive(Debug, Clone)]
pub struct Transmit {
    pub transport_id: TransportId,
    /// A direct UDP write pinned to a particular local socket across rebinding.
    /// ICE checks and TURN control traffic use the current base by default.
    pub udp_source_port: Option<u16>,
    pub dst: SocketAddr,
    pub is_media: bool,
    /// Only the actual media datagram (never a TURN permission request)
    /// carries the packet to be committed to SR/RTX history on acceptance.
    pub history: Option<Box<rtp_formats::packet::RtpTrivialPacket>>,
    pub bytes: Bytes,
}

/// The original route is retained for tracing, including the logical relay ID.
pub struct ReceivedMedia {
    pub transport_id: TransportId,
    pub src_addr: SocketAddr,
    pub raw_len: usize,
    pub is_rtcp: bool,
    pub plaintext: WebRtcProtoResult<Vec<u8>>,
}

pub enum TransportInput<'a> {
    Start(&'a [Candidate]),
    Candidates(&'a [Candidate]),
    RemoteIce {
        ufrag: String,
        pwd: String,
        candidates: &'a [Candidate],
    },
    TcpConnected {
        conn_id: u64,
        local: SocketAddr,
        remote: SocketAddr,
    },
    Timeout,
    /// On a draining direct UDP socket only old checks may be answered.
    /// New checklist responses must arrive on the new socket.
    DrainingUdp {
        restart: u64,
        local: SocketAddr,
        src_addr: SocketAddr,
        data: &'a [u8],
    },
    Packet {
        transport_id: TransportId,
        src_addr: SocketAddr,
        data: &'a [u8],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    IceTimeout,
    ConsentExpired,
    CloseNotify,
    FingerprintMissing,
    FingerprintMismatch,
    FingerprintUnverified,
}

impl CloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IceTimeout => "ice_establish_timeout",
            Self::ConsentExpired => "ice_consent_expired",
            Self::CloseNotify => "dtls_close_notify",
            Self::FingerprintMissing => "dtls_fingerprint_missing",
            Self::FingerprintMismatch => "dtls_fingerprint_mismatch",
            Self::FingerprintUnverified => "dtls_fingerprint_unverified",
        }
    }
}

/// Synchronous observations. Key material is borrowed only while the caller
/// handles the handshake and is never stored in a pending event queue.
pub enum TransportEvent<'a> {
    IceReceived {
        ice: &'a IceAgent,
        src_addr: SocketAddr,
        data: &'a [u8],
        from_turn: bool,
    },
    IcePoll {
        ice: &'a IceAgent,
        poll: &'a IcePoll,
    },
    TurnData {
        peer_addr: SocketAddr,
        data: &'a [u8],
    },
    DtlsReceived,
    /// A sampled count. The driver decides how to report a full receive queue.
    AppDataDropped {
        dropped: u64,
        limit: usize,
    },
    Established {
        protocol_version: &'static str,
        profile: SrtpProfile,
        dtls_version: DtlsVersion,
        peer_fingerprint: &'a str,
        peer_cert_len: Option<usize>,
        keying_material: &'a [u8],
    },
    Closed(CloseReason),
}

type Route = (TransportId, SocketAddr);

// A driver may defer consuming diagnostics across several engine calls, so
// retain at most one pending example per phase, independently of packet rate.
#[derive(Default)]
struct IceFailures {
    stun_rejection: FailureSample,
    gather: FailureSample,
    transaction: FailureSample,
    relay: FailureSample,
}

#[derive(Default)]
struct FailureSample {
    count: FailureCount,
    pending: Option<(u64, IceFailure)>,
}

impl IceFailures {
    fn record(&mut self, now: Instant, error: IceFailure) {
        let slot = match error {
            IceFailure::StunRejection(_) => &mut self.stun_rejection,
            IceFailure::Gather(_) => &mut self.gather,
            IceFailure::Transaction(_) => &mut self.transaction,
            IceFailure::Relay(_) => &mut self.relay,
        };
        if let Some(count) = slot.count.record_at(now) {
            slot.pending = Some((count, error));
        }
    }
}

/// A replaced UDP socket can serve only the route selected before restart.
/// Losing it does not implicitly select the replacement.
#[derive(Clone, Copy, Default)]
enum UdpHandoff {
    #[default]
    Current,
    Draining {
        port: u16,
        until: Instant,
    },
    AwaitingNomination,
}

pub struct TransportEngine {
    udp_handoff: UdpHandoff,
    failures: IceFailures,
    ice: IceAgent,
    dtls: DtlsSession,
    expected_fingerprint: Option<String>,
    awaiting_answer: bool,
    srtp: Option<SrtpContextPair>,
    closed: bool,
    close_reason: Option<CloseReason>,
    regather: bool,
    transmits: VecDeque<Transmit>,
    received: VecDeque<ReceivedMedia>,
    received_app_data: VecDeque<Bytes>,
    app_data_drops: FailureCount,
}

impl TransportEngine {
    pub fn new(ice: IceAgent, dtls: DtlsSession, expected_fingerprint: Option<String>) -> Self {
        Self {
            udp_handoff: UdpHandoff::Current,
            failures: IceFailures::default(),
            ice,
            dtls,
            expected_fingerprint,
            awaiting_answer: false,
            srtp: None,
            closed: false,
            close_reason: None,
            regather: false,
            transmits: VecDeque::new(),
            received: VecDeque::new(),
            received_app_data: VecDeque::new(),
            app_data_drops: FailureCount::default(),
        }
    }

    pub fn dtls_version(&self) -> Option<DtlsVersion> {
        self.dtls.version()
    }

    pub fn ice(&self) -> &IceAgent {
        &self.ice
    }

    pub fn ice_mut(&mut self) -> &mut IceAgent {
        &mut self.ice
    }

    pub fn is_dtls_server(&self) -> bool {
        self.dtls.is_server()
    }

    pub fn is_srtp_ready(&self) -> bool {
        self.srtp.is_some() && !self.closed
    }

    /// A key may be available before ICE nomination or while a relay is being
    /// replaced. Do not advance outbound packetizers until there is a route.
    pub fn can_send_media(&self) -> bool {
        self.is_srtp_ready() && self.media_route().is_some()
    }

    /// Recheck an absolute socket deadline immediately before consuming a
    /// media batch. A driver may have observed readiness before its timer won.
    pub fn can_send_media_at(&mut self, now: Instant) -> bool {
        self.expire_udp_handoff(now);
        self.can_send_media()
    }

    fn media_route(&self) -> Option<Route> {
        let pair = self.ice.selected_pair()?;
        if matches!(self.udp_handoff, UdpHandoff::AwaitingNomination)
            && matches!(pair.transport_id, TransportId::UdpV4 | TransportId::UdpV6)
        {
            return None;
        }
        Some((pair.transport_id, pair.peer_addr))
    }

    /// Source port of the selected direct UDP media route, independent of
    /// candidates currently being checked. A relay has its own physical base.
    pub fn media_udp_port(&self) -> Option<u16> {
        let (id @ (TransportId::UdpV4 | TransportId::UdpV6), _) = self.media_route()? else {
            return None;
        };
        match self.udp_handoff {
            UdpHandoff::Draining { port, .. } => Some(port),
            UdpHandoff::Current => self.ice.local_addr_for(id).map(|addr| addr.port()),
            UdpHandoff::AwaitingNomination => None,
        }
    }

    fn expire_udp_handoff(&mut self, now: Instant) {
        if matches!(self.udp_handoff, UdpHandoff::Draining { until, .. } if now >= until) {
            self.udp_handoff = UdpHandoff::AwaitingNomination;
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn close_reason(&self) -> Option<CloseReason> {
        self.close_reason
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.srtp = None;
        self.received.clear();
        self.received_app_data.clear();
    }

    /// Queue a final authenticated alert on the nominated pair. The driver
    /// still owns flushing the physical writes. Repeated calls are inert.
    pub fn send_close_notify(&mut self, now: Instant) -> WebRtcProtoResult<bool> {
        if !self.can_send_media_at(now) {
            return Ok(false);
        }
        let packets = self.dtls.close_notify()?;
        let mut queued = !packets.is_empty();
        for packet in packets {
            queued &= self.queue(now, packet.into(), false, None);
        }
        self.close();
        Ok(queued)
    }

    /// A sampled candidate failure does not by itself terminate the connection.
    pub fn pop_ice_failure(&mut self) -> Option<(u64, IceFailure)> {
        self.failures
            .gather
            .pending
            .take()
            .or_else(|| self.failures.transaction.pending.take())
            .or_else(|| self.failures.relay.pending.take())
            .or_else(|| self.failures.stun_rejection.pending.take())
    }

    pub fn pop_transmit(&mut self) -> Option<Transmit> {
        self.transmits.pop_front()
    }

    pub fn pop_received(&mut self) -> Option<ReceivedMedia> {
        self.received.pop_front()
    }

    pub fn pop_received_app_data(&mut self) -> Option<Bytes> {
        self.received_app_data.pop_front()
    }

    /// Encrypt and queue one DTLS application-data datagram (e.g. SCTP packet).
    pub fn send_app_data(&mut self, now: Instant, data: &[u8]) -> WebRtcProtoResult<bool> {
        self.expire_udp_handoff(now);
        if !self.dtls.is_connected() || self.closed || self.media_route().is_none() {
            return Ok(false);
        }
        let poll = self.dtls.send_application_data(now, data)?;
        let mut queued = false;
        for packet in poll.outgoing_packets {
            queued |= self.queue(now, Bytes::from(packet), false, None);
        }
        Ok(queued)
    }

    /// A server offer has no authenticated DTLS peer until its answer commits.
    /// Ignore early datagrams and let the peer retransmit after negotiation.
    pub fn await_answer(&mut self) {
        self.awaiting_answer = true;
    }

    /// WHEP server-offer mode learns the expected certificate and DTLS role
    /// only when the answer arrives. An ICE restart never replaces these.
    pub fn set_answer(
        &mut self,
        expected_fingerprint: Option<String>,
        replacement: Option<DtlsSession>,
    ) -> WebRtcProtoResult<()> {
        if self.closed || self.srtp.is_some() || self.dtls.peer_fingerprint().is_some() {
            return Err(WebRtcProtoError::DtlsActive);
        }
        if let Some(dtls) = replacement {
            self.dtls = dtls;
        }
        self.expected_fingerprint = expected_fingerprint;
        self.awaiting_answer = false;
        Ok(())
    }

    pub fn begin_restart(
        &mut self,
        now: Instant,
        rebind: Option<(&[IpAddr], u16)>,
    ) -> IceCredentials {
        self.expire_udp_handoff(now);
        let Some((ips, port)) = rebind else {
            // Rotating credentials on the same socket must not extend a drain.
            return self.ice.begin_ice_restart(now);
        };
        let direct = self.ice.selected_pair().is_some_and(|pair| {
            matches!(pair.transport_id, TransportId::UdpV4 | TransportId::UdpV6)
        });
        let old_port = self.media_udp_port();
        self.ice.replace_local_udp_host_candidates(ips, port);
        self.regather = true;
        let credentials = self.ice.begin_ice_restart(now);
        self.udp_handoff = if !direct {
            UdpHandoff::Current
        } else if let (UdpHandoff::Current, Some(port), Some(until)) = (
            self.udp_handoff,
            old_port,
            self.ice.previous_credentials_deadline(),
        ) {
            UdpHandoff::Draining { port, until }
        } else {
            // Only one predecessor is retained. A second rebind evicts the
            // original socket even if the first restart was never nominated.
            UdpHandoff::AwaitingNomination
        };
        credentials
    }

    fn dtls_deadline(&self) -> Option<Instant> {
        if self.awaiting_answer {
            return None;
        }
        self.ice.selected_pair()?;
        self.dtls.next_timeout()
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        self.ice
            .next_timeout()
            .into_iter()
            .chain(self.dtls_deadline())
            .chain(match self.udp_handoff {
                UdpHandoff::Draining { until, .. } => Some(until),
                _ => None,
            })
            .min()
    }

    pub fn drive(
        &mut self,
        now: Instant,
        input: TransportInput<'_>,
        mut observe: impl FnMut(TransportEvent<'_>),
    ) -> WebRtcProtoResult<()> {
        if self.closed {
            return Ok(());
        }
        self.expire_udp_handoff(now);
        let poll = match input {
            TransportInput::Start(candidates) => {
                let gather = self.ice.start_gathering(now);
                self.apply_ice(now, gather, &mut observe)?;
                if self.closed || candidates.is_empty() {
                    return Ok(());
                }
                self.ice.add_remote_candidates(now, candidates)
            }
            TransportInput::Candidates(candidates) => {
                self.ice.add_remote_candidates(now, candidates)
            }
            TransportInput::RemoteIce {
                ufrag,
                pwd,
                candidates,
            } => {
                if std::mem::take(&mut self.regather) {
                    let gather = self.ice.start_gathering(now);
                    self.apply_ice(now, gather, &mut observe)?;
                }
                self.ice.complete_ice_restart(now, ufrag, pwd, candidates)
            }
            TransportInput::TcpConnected {
                conn_id,
                local,
                remote,
            } => self
                .ice
                .register_tcp_active_connection(now, conn_id, local, remote),
            TransportInput::Timeout => {
                if self
                    .ice
                    .next_timeout()
                    .is_some_and(|deadline| now >= deadline)
                {
                    self.ice.handle_timeout(now)
                } else {
                    return self.advance_dtls(now, false, &mut observe);
                }
            }
            TransportInput::DrainingUdp {
                restart,
                local,
                src_addr,
                data,
            } => {
                if data.is_empty() || self.ice.is_relay_only() || self.ice.is_turn_server(src_addr)
                {
                    return Ok(());
                }
                let id = if local.is_ipv4() {
                    TransportId::UdpV4
                } else {
                    TransportId::UdpV6
                };
                if demux_packet(data) != DemuxKind::Stun {
                    return self.receive(now, (id, src_addr), data, &mut observe);
                }
                observe(TransportEvent::IceReceived {
                    ice: &self.ice,
                    src_addr,
                    data,
                    from_turn: false,
                });
                if restart == self.ice.restart_count() {
                    let poll = self.ice.answer_previous_check(now, id, src_addr, data);
                    self.apply_ice_on(now, poll, Some(local.port()), &mut observe)?;
                }
                return Ok(());
            }
            TransportInput::Packet {
                transport_id,
                src_addr,
                data,
            } => {
                if data.is_empty() {
                    return Ok(());
                }
                let from_turn = self.ice.is_turn_server(src_addr);
                // A direct early DTLS packet must not open a reply path that
                // bypasses a relay-only association.
                if !from_turn && self.ice.is_relay_only() {
                    return Ok(());
                }
                if !from_turn && demux_packet(data) != DemuxKind::Stun {
                    return self.receive(now, (transport_id, src_addr), data, &mut observe);
                }
                let out = self.ice.handle_packet(now, transport_id, src_addr, data);
                observe(TransportEvent::IceReceived {
                    ice: &self.ice,
                    src_addr,
                    data,
                    from_turn,
                });
                self.apply_ice(now, out.poll, &mut observe)?;
                for (idx, peer_addr, inner) in out.unwrapped_turn_packets {
                    if self.closed {
                        break;
                    }
                    observe(TransportEvent::TurnData {
                        peer_addr,
                        data: &inner,
                    });
                    self.receive(
                        now,
                        (TransportId::TurnRelay(idx), peer_addr),
                        &inner,
                        &mut observe,
                    )?;
                }
                return Ok(());
            }
        };
        self.apply_ice(now, poll, &mut observe)
    }

    fn apply_ice(
        &mut self,
        now: Instant,
        poll: IcePoll,
        observe: &mut impl FnMut(TransportEvent<'_>),
    ) -> WebRtcProtoResult<()> {
        self.apply_ice_on(now, poll, None, observe)
    }

    fn apply_ice_on(
        &mut self,
        now: Instant,
        poll: IcePoll,
        udp_source_port: Option<u16>,
        observe: &mut impl FnMut(TransportEvent<'_>),
    ) -> WebRtcProtoResult<()> {
        if self.ice.generation_nominated() {
            self.udp_handoff = UdpHandoff::Current;
        }
        observe(TransportEvent::IcePoll {
            ice: &self.ice,
            poll: &poll,
        });
        for error in poll.failures {
            self.failures.record(now, error);
        }
        self.transmits
            .extend(poll.transmits.into_iter().map(|tx| Transmit {
                transport_id: tx.transport_id,
                udp_source_port,
                dst: tx.dst,
                bytes: tx.bytes,
                is_media: false,
                history: None,
            }));
        let mut first_pair = false;
        for event in poll.events {
            match event {
                IceEvent::SelectedPairUpdated { prev: None, .. } => first_pair = true,
                IceEvent::EstablishTimedOut => self.terminate(CloseReason::IceTimeout, observe),
                IceEvent::ConsentExpired => self.terminate(CloseReason::ConsentExpired, observe),
                _ => {}
            }
        }
        self.advance_dtls(now, first_pair, observe)
    }

    fn advance_dtls(
        &mut self,
        now: Instant,
        first_pair: bool,
        observe: &mut impl FnMut(TransportEvent<'_>),
    ) -> WebRtcProtoResult<()> {
        // Pair selection itself starts the active side. Its packet timestamp can
        // precede the engine's clock anchor when the driver has queued input.
        if self.awaiting_answer {
            return Ok(());
        }
        let initiate = first_pair && !self.dtls.is_server() && !self.dtls.is_connected();
        if !self.closed
            && (initiate || self.dtls_deadline().is_some_and(|deadline| now >= deadline))
        {
            let poll = self.dtls.handle_timeout(now)?;
            self.apply_dtls(now, poll, None, observe)?;
        }
        Ok(())
    }

    fn receive(
        &mut self,
        now: Instant,
        route: Route,
        data: &[u8],
        observe: &mut impl FnMut(TransportEvent<'_>),
    ) -> WebRtcProtoResult<()> {
        match demux_packet(data) {
            DemuxKind::Dtls if self.awaiting_answer => return Ok(()),
            DemuxKind::Dtls => {
                observe(TransportEvent::DtlsReceived);
                let poll = self.dtls.handle_packet(now, data)?;
                self.apply_dtls(now, poll, Some(route), observe)?;
            }
            DemuxKind::RtpOrRtcp => {
                let Some(srtp) = self.srtp.as_mut() else {
                    return Ok(());
                };
                let is_rtcp = data
                    .get(1)
                    .is_some_and(|&pt| is_rfc5761_rtcp_packet_type(pt));
                let plaintext = if is_rtcp {
                    srtp.inbound.unprotect_rtcp(data)
                } else {
                    srtp.inbound.unprotect_rtp(data)
                };
                self.received.push_back(ReceivedMedia {
                    transport_id: route.0,
                    src_addr: route.1,
                    raw_len: data.len(),
                    is_rtcp,
                    plaintext: match plaintext {
                        Ok(bytes) => Ok(bytes),
                        Err(error) => Err(error.into()),
                    },
                });
            }
            DemuxKind::Stun | DemuxKind::Unknown => {}
        }
        Ok(())
    }

    fn apply_dtls(
        &mut self,
        now: Instant,
        poll: DtlsPollResult,
        fallback: Option<Route>,
        observe: &mut impl FnMut(TransportEvent<'_>),
    ) -> WebRtcProtoResult<()> {
        if let Some(actual) = poll.peer_fingerprint.as_deref() {
            let Some(expected) = self.expected_fingerprint.as_deref() else {
                self.terminate(CloseReason::FingerprintMissing, observe);
                return Err(WebRtcProtoError::DtlsClosed(
                    CloseReason::FingerprintMissing,
                ));
            };
            if !expected.eq_ignore_ascii_case(actual) {
                self.terminate(CloseReason::FingerprintMismatch, observe);
                return Err(WebRtcProtoError::DtlsClosed(
                    CloseReason::FingerprintMismatch,
                ));
            }
        }
        for packet in poll.outgoing_packets {
            self.queue(now, Bytes::from(packet), false, fallback);
        }
        if poll.closed {
            self.terminate(CloseReason::CloseNotify, observe);
        } else if let Some((material, profile)) = poll.srtp_keys {
            // PeerCert may have arrived in a previous flight. Check the certificate
            // on this DTLS session again when the keys become available.
            let Some(peer_fingerprint) = self.dtls.peer_fingerprint().filter(|actual| {
                self.expected_fingerprint
                    .as_deref()
                    .is_some_and(|expected| expected.eq_ignore_ascii_case(actual))
            }) else {
                self.terminate(CloseReason::FingerprintUnverified, observe);
                return Err(WebRtcProtoError::DtlsClosed(
                    CloseReason::FingerprintUnverified,
                ));
            };
            self.srtp = Some(crate::srtp::from_dimpl_dtls_keying_material(
                &material,
                profile,
                self.dtls.is_server(),
            )?);
            let dtls_version = self.dtls.version().unwrap_or(DtlsVersion::Dtls12);
            observe(TransportEvent::Established {
                protocol_version: "DTLS 1.2",
                profile,
                dtls_version,
                peer_fingerprint,
                peer_cert_len: self.dtls.peer_cert_len(),
                keying_material: &material,
            });
        }
        if !self.closed && self.srtp.is_some() {
            for app in poll.app_data {
                if self.received_app_data.len() < MAX_PENDING_APP_PACKETS {
                    self.received_app_data.push_back(app);
                } else if let Some(count) = self.app_data_drops.record_at(now) {
                    observe(TransportEvent::AppDataDropped {
                        dropped: count,
                        limit: MAX_PENDING_APP_PACKETS,
                    });
                }
            }
        }
        Ok(())
    }

    fn terminate(&mut self, reason: CloseReason, observe: &mut impl FnMut(TransportEvent<'_>)) {
        if !self.closed {
            self.close_reason = Some(reason);
            self.close();
            observe(TransportEvent::Closed(reason));
        }
    }

    pub fn send_media_packet(
        &mut self,
        now: Instant,
        raw: &[u8],
        mtu: usize,
        history: Option<&rtp_formats::packet::RtpTrivialPacket>,
    ) -> WebRtcProtoResult<Option<usize>> {
        let Some(size) = self.send_rtp(now, raw, mtu)? else {
            return Ok(None);
        };
        if let Some(packet) = history
            && let Some(last) = self.transmits.back_mut()
        {
            last.history = Some(Box::new(packet.clone()));
        }
        Ok(Some(size))
    }

    pub fn send_rtp(
        &mut self,
        now: Instant,
        raw: &[u8],
        mtu: usize,
    ) -> WebRtcProtoResult<Option<usize>> {
        self.expire_udp_handoff(now);
        if self.media_route().is_none() {
            return Ok(None);
        }
        let Some(srtp) = &mut self.srtp else {
            return Ok(None);
        };
        if raw.len().saturating_add(srtp.outbound.rtp_tag_len()) > mtu {
            return Err(RtpError::MTUTooSmall(mtu).into());
        }
        let protected = srtp.outbound.protect_rtp(raw)?;
        let size = protected.len();
        if size > mtu {
            return Err(RtpError::MTUTooSmall(mtu).into());
        }
        Ok(self
            .queue(now, Bytes::from(protected), true, None)
            .then_some(size))
    }

    pub fn send_rtcp(&mut self, now: Instant, raw: &[u8]) -> WebRtcProtoResult<bool> {
        self.expire_udp_handoff(now);
        if self.media_route().is_some()
            && let Some(srtp) = &mut self.srtp
        {
            let protected = srtp.outbound.protect_rtcp(raw)?;
            return Ok(self.queue(now, Bytes::from(protected), false, None));
        }
        Ok(false)
    }

    fn queue(
        &mut self,
        now: Instant,
        bytes: Bytes,
        is_media: bool,
        fallback: Option<Route>,
    ) -> bool {
        let route = if self.ice.selected_pair().is_some() {
            self.media_route()
        } else {
            fallback
        };
        let Some((transport_id, dst)) = route else {
            return false;
        };
        let udp_source_port = self.media_udp_port();
        let (transport_id, dst, bytes) = if let TransportId::TurnRelay(index) = transport_id {
            let (base, server, mut packets) =
                match self.ice.wrap_turn_payload(now, index, dst, &bytes) {
                    Ok(Some(batch)) => batch,
                    Ok(None) => return false,
                    Err(error) => {
                        self.failures.record(now, error);
                        return false;
                    }
                };
            // send_to_peer prepends any required ChannelBind or permission
            // request. Only the last packet carries media and RTP history.
            let Some(payload) = packets.pop() else {
                return false;
            };
            self.transmits
                .extend(packets.into_iter().map(|bytes| Transmit {
                    transport_id: base,
                    udp_source_port: None,
                    dst: server,
                    is_media: false,
                    history: None,
                    bytes,
                }));
            (base, server, payload)
        } else {
            (transport_id, dst, bytes)
        };
        self.transmits.push_back(Transmit {
            transport_id,
            udp_source_port,
            dst,
            is_media,
            history: None,
            bytes,
        });
        true
    }
}

#[cfg(test)]
mod app_data_tests {
    use super::*;
    use crate::{cert::ServerCertificate, ice::IceAgentConfig};

    #[test]
    fn transport_engine_guards_app_data_before_verification_and_clears_on_close() {
        let now = Instant::now();
        let cert = ServerCertificate::generate().unwrap();
        let ice = IceAgent::new(now, IceAgentConfig::default());
        let dtls = DtlsSession::new_server(cert.dtls_cert.clone(), now).unwrap();
        let mut engine = TransportEngine::new(ice, dtls, Some(cert.sha256_fingerprint.clone()));

        // Before SRTP/fingerprint verification completes, app_data must NOT be queued.
        let mut saw_event = false;
        let poll = DtlsPollResult {
            outgoing_packets: vec![],
            app_data: vec![Bytes::from_static(b"early")],
            peer_fingerprint: None,
            srtp_keys: None,
            negotiated_version: None,
            next_timeout: None,
            connected: false,
            closed: false,
        };
        engine
            .apply_dtls(now, poll, None, &mut |_| saw_event = true)
            .unwrap();
        assert!(!saw_event);
        assert!(engine.pop_received_app_data().is_none());

        // `close()` must clear any previously buffered app_data.
        engine
            .received_app_data
            .push_back(Bytes::from_static(b"queued"));
        engine.close();
        assert!(engine.pop_received_app_data().is_none());
    }
}
