//! Local sockets, remote candidates, STUN mapping and TURN allocation.

use std::{
    net::{IpAddr, SocketAddr},
    time::Instant,
};

use stun_formats::{builder::Signing, message::Message as StunMessage, methods::StunMethod};
use stun_proto::tx_pool::StunTxConfig;
use tokio_util::bytes::Bytes;
use turn_client::{
    engine::{TurnClientConfig, TurnClientEngine, TurnClientEvent, TurnClientState},
    errors::TurnClientError,
};
use webrtc_formats::sdp_extension::rfc8445::{Candidate, CandidateTcpType};
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame};

use crate::{
    demux::{DemuxKind, demux_packet},
    ice::checklist::LocalIceCandidate,
    transport::TransportId,
    types::IceMode,
};

use super::{
    FullIceEngine, IceAgent, IceEvent, IceFailure, IcePacketOutput, IcePoll, IceRole, IceState,
    IceTransmit, ResolvedIceServer,
    checks::{FullTxTag, new_tagged_tx_id},
};

type TurnBatch = (TransportId, SocketAddr, Vec<Bytes>);

#[derive(Debug)]
pub(super) struct TurnClientSlot {
    base_transport: TransportId,
    base_addr: SocketAddr,
    engine: TurnClientEngine,
}

impl IcePoll {
    fn turn_result(&mut self, relay: usize, event: TurnClientEvent) {
        let error = match event {
            TurnClientEvent::Failed { error }
            | TurnClientEvent::ConnectFailed { error, .. }
            | TurnClientEvent::PermissionFailed { error, .. } => error,
            TurnClientEvent::Closed => TurnClientError::Closed,
            _ => return,
        };
        let frame = frame!("ice.turn", relay).with_reason(error.diagnostic());
        self.failures
            .push(ContextError::with_frame(error, frame).into_variant(IceFailure::Transaction));
    }
}

impl FullIceEngine {
    pub(super) fn next_turn_timeout(&self) -> Option<Instant> {
        self.turn_clients
            .iter()
            .filter_map(|slot| slot.engine.next_timeout())
            .min()
    }

    pub(super) fn poll_turn_timers(&mut self, now: Instant, poll: &mut IcePoll) {
        for (relay, slot) in self.turn_clients.iter_mut().enumerate() {
            let tp = slot.engine.handle_timeout(now);
            for event in tp.events {
                poll.turn_result(relay, event);
            }
            for bytes in tp.transmits {
                poll.transmits.push(IceTransmit {
                    transport_id: slot.base_transport,
                    dst: slot.engine.server_addr(),
                    bytes,
                });
            }
        }
    }
}

impl IceAgent {
    pub fn remote_tcp_passive_addrs(&self) -> Vec<SocketAddr> {
        self.full
            .as_ref()
            .map(|f| {
                f.remote_candidates
                    .iter()
                    .filter(|rc| rc.is_tcp() && rc.tcp_type() == Some(CandidateTcpType::Passive))
                    .filter_map(Candidate::socket_addr)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn turn_server_addresses(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.ice_servers
            .iter()
            .filter(|s| self.mode == IceMode::Full && s.config.is_turn())
            .map(|s| s.addr)
    }

    pub fn has_turn_servers(&self) -> bool {
        self.turn_server_addresses().next().is_some()
    }

    pub(super) fn turn_index(&self, addr: SocketAddr) -> Option<usize> {
        self.full
            .as_ref()?
            .turn_clients
            .iter()
            .position(|slot| slot.engine.server_addr() == addr)
    }

    pub fn is_turn_server(&self, addr: SocketAddr) -> bool {
        self.turn_index(addr).is_some()
    }

    pub fn turn_relay_endpoint(&self, relay_index: usize) -> Option<(TransportId, SocketAddr)> {
        self.full
            .as_ref()?
            .turn_clients
            .get(relay_index)
            .map(|s| (s.base_transport, s.engine.server_addr()))
    }

    /// Install the complete resolved set before starting candidate gathering.
    pub fn set_ice_servers(&mut self, servers: Vec<ResolvedIceServer>) {
        self.ice_servers = servers;
    }

    /// Register local host candidates (`UDP` v4/v6 and optional `ICE-TCP` `tcptype passive`).
    /// Relay-only sessions retain just the socket bases for TURN allocation.
    pub fn add_local_host_candidates(
        &mut self,
        candidate_ips: &[IpAddr],
        udp_port: u16,
        tcp_port: Option<crate::transport::TcpPorts>,
    ) {
        for (idx, &ip) in candidate_ips.iter().enumerate() {
            let tid = if ip.is_ipv4() {
                TransportId::UdpV4
            } else {
                TransportId::UdpV6
            };
            let addr = SocketAddr::new(ip, udp_port);
            self.add_udp_gather_base(tid, addr);
            if self.relay_only {
                continue;
            }
            let cand = Candidate::udp_host_indexed(idx, ip, udp_port);
            self.local_candidates.push(LocalIceCandidate {
                candidate: cand,
                transport_id: tid,
                base_addr: addr,
                pinned_remote_addr: None,
            });
            if let Some(tp) = tcp_port.and_then(|ports| ports.for_ip(ip)) {
                let tcp_cand = Candidate::tcp_passive_host(idx, ip, tp);
                self.local_candidates.push(LocalIceCandidate {
                    candidate: tcp_cand,
                    transport_id: TransportId::Tcp(0),
                    base_addr: SocketAddr::new(ip, tp),
                    pinned_remote_addr: None,
                });
            }
        }
    }

    /// Register an active outbound RFC 6544 / RFC 4571 TCP connection (`TransportId::Tcp(conn_id)`)
    /// connected to `remote_passive_addr`, pair it against matching remote passive TCP candidates,
    /// and schedule a STUN connectivity check if remote credentials are set.
    pub fn register_tcp_active_connection(
        &mut self,
        now: Instant,
        conn_id: u64,
        local_addr: SocketAddr,
        remote_passive_addr: SocketAddr,
    ) -> IcePoll {
        let mut poll = IcePoll::default();
        if self.relay_only {
            return poll;
        }
        let idx = self.local_candidates.len();
        let cand = Candidate::tcp_active_host(idx, local_addr.ip(), local_addr.port());
        let lc = LocalIceCandidate {
            candidate: cand.clone(),
            transport_id: TransportId::Tcp(conn_id),
            base_addr: local_addr,
            pinned_remote_addr: Some(remote_passive_addr),
        };
        self.local_candidates.push(lc.clone());
        poll.events.push(IceEvent::LocalCandidateGathered(cand));

        let mut added_any = false;
        if let Some(full) = &mut self.full {
            for rc in &full.remote_candidates {
                added_any |= full
                    .checklist
                    .upsert_pair(idx, &lc, rc, self.role == IceRole::Controlling)
                    .is_some();
            }
        }
        if added_any {
            self.start_checks(now, &mut poll);
        }
        poll
    }

    /// Replace the UDP socket before an ICE restart. Mapped addresses and
    /// TURN allocations belong to the old socket and must be gathered again.
    pub fn replace_local_udp_host_candidates(&mut self, ips: &[IpAddr], port: u16) {
        self.local_candidates
            .retain(|local| !local.candidate.is_udp());
        if let Some(full) = &mut self.full {
            full.turn_clients.clear();
            full.tx_pool.cancel_by(|tag| {
                matches!(
                    tag,
                    FullTxTag::GatherSrflx { .. } | FullTxTag::ConsentProbe { .. }
                )
            });
        }
        if self
            .selected_pair
            .as_ref()
            .is_some_and(|pair| matches!(pair.transport_id, TransportId::TurnRelay(_)))
        {
            // The same slot index may be assigned to a different allocation.
            self.selected_pair = None;
            self.state = IceState::New;
            self.last_consent_at = None;
            if let Some(full) = &mut self.full {
                full.next_consent_probe_at = None;
            }
        }
        self.udp_gather_bases.clear();
        self.add_local_host_candidates(ips, port, None);
    }

    /// Register a local UDP socket base for STUN/TURN gathering without advertising a `host`
    /// candidate. Use [`Self::new_relay_only`] to forbid direct traffic as well.
    pub fn add_udp_gather_base(&mut self, transport_id: TransportId, base_addr: SocketAddr) {
        if !self.udp_gather_bases.contains(&(transport_id, base_addr)) {
            self.udp_gather_bases.push((transport_id, base_addr));
        }
    }

    pub fn add_tunnel_gather_base(
        &mut self,
        server_addr: SocketAddr,
        transport_id: TransportId,
        base_addr: SocketAddr,
        reliable: bool,
    ) {
        self.tunnel_gather_bases
            .retain(|(addr, _, _, _)| *addr != server_addr);
        self.tunnel_gather_bases
            .push((server_addr, transport_id, base_addr, reliable));
    }

    /// Start STUN (`srflx`) and TURN (`relay`) candidate gathering when in `IceMode::Full`.
    pub fn start_gathering(&mut self, now: Instant) -> IcePoll {
        if self.state == IceState::New && self.selected_pair.is_none() {
            self.establish_deadline = now.checked_add(self.establish_timeout);
        }
        let mut poll = IcePoll::default();
        let Some(ref mut full) = self.full else {
            return poll;
        };

        for (endpoint_index, endpoint) in self.ice_servers.iter().enumerate() {
            let server_addr = endpoint.addr;
            let server = &endpoint.config;
            let wire = server.wire_transport();
            let (base_tid, base_addr, reliable) = if let Some(&(_, tid, addr, rel)) = self
                .tunnel_gather_bases
                .iter()
                .find(|(addr, _, _, _)| *addr == server_addr)
            {
                (tid, addr, rel)
            } else if matches!(wire, Ok(ice_formats::IceWireTransport::Udp))
                && let Some(&(tid, addr)) = self
                    .udp_gather_bases
                    .iter()
                    .find(|(_, b)| b.is_ipv4() == server_addr.is_ipv4())
            {
                (tid, addr, false)
            } else {
                continue;
            };

            if server.is_turn() {
                if full
                    .turn_clients
                    .iter()
                    .any(|s| s.engine.server_addr() == server_addr)
                {
                    continue;
                }
                let mut cfg = TurnClientConfig::new(
                    server_addr,
                    server.username.clone().unwrap_or_default(),
                    server.credential.clone().unwrap_or_default(),
                );
                cfg.requested_lifetime_secs = 600;
                cfg.reliable_transport = reliable;
                cfg.session_tag = Some(self.session_tag);
                cfg.tx_config = StunTxConfig::default();
                let mut turn_cli = TurnClientEngine::new(cfg);
                let alloc_bytes = match turn_cli.start_allocate(now).ctx(IceFailure::Gather, |e| {
                    frame!("ice.turn.allocate", endpoint_index).with_reason(e.diagnostic())
                }) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        poll.failures.push(error);
                        continue;
                    }
                };
                full.turn_clients.push(TurnClientSlot {
                    base_transport: base_tid,
                    base_addr,
                    engine: turn_cli,
                });
                poll.transmits.push(IceTransmit {
                    transport_id: base_tid,
                    dst: server_addr,
                    bytes: alloc_bytes,
                });
            } else if !self.relay_only && server.is_stun() {
                let tx_id = new_tagged_tx_id(self.session_tag);
                let req = match StunMessage::request(StunMethod::BINDING, tx_id)
                    .finish(Signing::fingerprint())
                    .and_then(|msg| msg.encode())
                    .ctx(IceFailure::Gather, |e| {
                        frame!("ice.stun.binding", endpoint_index).with_reason(e.diagnostic())
                    }) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        poll.failures.push(error);
                        continue;
                    }
                };
                let transmit = full.tx_pool.start_request(
                    now,
                    tx_id,
                    server_addr,
                    req,
                    reliable,
                    FullTxTag::GatherSrflx {
                        base_transport: base_tid,
                        base_addr,
                    },
                );
                poll.transmits.push(IceTransmit {
                    transport_id: base_tid,
                    dst: server_addr,
                    bytes: transmit.bytes,
                });
            }
        }

        poll
    }

    /// Add remote candidates from initial SDP Offer/Answer or Trickle ICE `PATCH`.
    pub fn add_remote_candidates(&mut self, now: Instant, candidates: &[Candidate]) -> IcePoll {
        let mut poll = IcePoll::default();
        let Some(ref mut full) = self.full else {
            return poll;
        };
        let is_controlling = self.role == IceRole::Controlling;
        let mut added_any = false;

        for rc in candidates {
            let is_supported =
                rc.is_udp() || (rc.is_tcp() && rc.tcp_type() == Some(CandidateTcpType::Passive));
            if !is_supported || rc.socket_addr().is_none() {
                continue;
            }
            if !full.remote_candidates.contains(rc) {
                full.remote_candidates.push(rc.clone());
            }
            for (idx, lc) in self.local_candidates.iter().enumerate() {
                if full
                    .checklist
                    .upsert_pair(idx, lc, rc, is_controlling)
                    .is_some()
                {
                    added_any = true;
                }
            }
        }

        if added_any {
            self.start_checks(now, &mut poll);
        }
        poll
    }

    pub(super) fn start_checks(&mut self, now: Instant, poll: &mut IcePoll) {
        if self.remote_creds.is_none() {
            return;
        }
        let Some(full) = self.full.as_mut() else {
            return;
        };
        if self.state == IceState::New {
            self.state = IceState::Checking;
            poll.events.push(IceEvent::StateChanged(IceState::Checking));
        }
        full.next_ta_at.get_or_insert(now);
        self.drive_ta_step(now, poll);
    }

    /// Wrap an outbound packet (DTLS / SRTP / SRTCP) through TURN relay `relay_index`.
    /// Missing or retired slots are stale routes. A live slot that cannot
    /// encode its payload returns the typed cause to its driver.
    pub(crate) fn wrap_turn_payload(
        &mut self,
        now: Instant,
        relay_index: usize,
        peer_addr: SocketAddr,
        payload: &[u8],
    ) -> Result<Option<TurnBatch>, IceFailure> {
        let Some(slot) = self
            .full
            .as_mut()
            .and_then(|full| full.turn_clients.get_mut(relay_index))
        else {
            return Ok(None);
        };
        if !matches!(
            slot.engine.state(),
            TurnClientState::Active | TurnClientState::Refreshing
        ) {
            return Ok(None);
        }
        let packets =
            slot.engine
                .send_to_peer(now, peer_addr, payload)
                .ctx(IceFailure::Relay, |e| {
                    frame!("ice.turn.wrap", relay = relay_index, bytes = payload.len())
                        .with_reason(e.diagnostic())
                })?;
        Ok(Some((
            slot.base_transport,
            slot.engine.server_addr(),
            packets,
        )))
    }

    pub(super) fn handle_turn_server_packet(
        &mut self,
        now: Instant,
        turn_idx: usize,
        src_addr: SocketAddr,
        raw: &[u8],
        out: &mut IcePacketOutput,
    ) {
        let (base_transport, base_addr, turn_poll) = {
            let full = self.full.as_mut().expect("full engine");
            let slot = &mut full.turn_clients[turn_idx];
            let p = slot.engine.handle_packet(now, src_addr, raw);
            (slot.base_transport, slot.base_addr, p)
        };

        for bytes in turn_poll.transmits {
            out.poll.transmits.push(IceTransmit {
                transport_id: base_transport,
                dst: src_addr,
                bytes,
            });
        }

        let mut peer_packets = Vec::new();
        for ev in turn_poll.events {
            match ev {
                TurnClientEvent::Allocated {
                    relayed_addr, rtt, ..
                } => {
                    if let Some(d) = rtt {
                        out.poll.events.push(IceEvent::StunRttSample(d));
                    }
                    let mut relay =
                        Candidate::udp_relay(self.local_candidates.len(), relayed_addr, base_addr);
                    if self.relay_only {
                        // A relay-only session must not advertise its socket through raddr/rport.
                        relay.rel_addr = None;
                        relay.rel_port = None;
                    }
                    self.record_gathered_candidate(
                        now,
                        relay,
                        TransportId::TurnRelay(turn_idx),
                        relayed_addr,
                        &mut out.poll,
                    );
                }
                TurnClientEvent::PeerData { peer_addr, data } => {
                    peer_packets.push((peer_addr, data));
                }
                other => out.poll.turn_result(turn_idx, other),
            }
        }

        for (peer_addr, data) in peer_packets {
            if demux_packet(&data) == DemuxKind::Stun {
                self.handle_stun_packet_inner(
                    now,
                    TransportId::TurnRelay(turn_idx),
                    peer_addr,
                    &data,
                    &mut out.poll,
                );
            } else {
                out.unwrapped_turn_packets.push((turn_idx, peer_addr, data));
            }
        }
    }

    pub(super) fn record_server_reflexive(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        base_addr: SocketAddr,
        mapped: SocketAddr,
        poll: &mut IcePoll,
    ) {
        if mapped == base_addr
            || self
                .local_candidates
                .iter()
                .any(|c| c.candidate.socket_addr() == Some(mapped))
        {
            return;
        }
        self.record_gathered_candidate(
            now,
            Candidate::udp_srflx(self.local_candidates.len(), mapped, base_addr),
            transport_id,
            base_addr,
            poll,
        );
    }

    /// Late server-reflexive and relay candidates pair with all remote candidates
    /// already received via SDP or trickle.
    fn record_gathered_candidate(
        &mut self,
        now: Instant,
        candidate: Candidate,
        transport_id: TransportId,
        base_addr: SocketAddr,
        poll: &mut IcePoll,
    ) {
        let idx = self.local_candidates.len();
        self.local_candidates.push(LocalIceCandidate {
            candidate: candidate.clone(),
            transport_id,
            base_addr,
            pinned_remote_addr: None,
        });
        poll.events
            .push(IceEvent::LocalCandidateGathered(candidate));
        if let Some(full) = &mut self.full {
            let local = &self.local_candidates[idx];
            for remote in &full.remote_candidates {
                full.checklist
                    .upsert_pair(idx, local, remote, self.role == IceRole::Controlling);
            }
            if self.remote_creds.is_some() && full.checklist.has_pending_checks() {
                full.next_ta_at.get_or_insert(now);
            }
        }
        self.drive_ta_step(now, poll);
    }
}
