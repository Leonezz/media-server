//! Packet and signaling routing. The dispatcher is the only writer of these
//! tables. No operation here waits for a session or the stream center.
use std::{collections::HashMap, net::SocketAddr, time::Instant};
use webrtc_signaling::WebRtcSignalingError;

use server_utils::auth::{AuthProtocol, AuthorizedRequest, ResourceAction, ResourceIntent};
use stun_proto::tx_pool::extract_transaction_tag;
use tokio::sync::mpsc;
#[cfg(test)]
use tokio::sync::oneshot;
use yams_diagnostics::FailureCount;

use crate::{
    demux::{DemuxKind, demux_packet},
    ice::extract_local_ufrag,
    obs::WebRtcServerObs,
    session::{IncomingPacket, SessionCommand, SessionNotify},
    transport::TransportId,
};

// The dispatcher is the sole producer. Leave capacity for signaling during
// a packet burst and one final slot for DELETE during a signaling burst.
const CONTROL_RESERVE: usize = 8;

type Reply<T> = webrtc_signaling::server::Responder<T>;

#[derive(Clone)]
struct SessionEntry {
    owner: server_utils::auth::Subject,
    session_id: String,
    cmd_tx: mpsc::Sender<SessionCommand>,
}

impl SessionEntry {
    fn packet(&self, pkt: IncomingPacket, drops: &mut FailureCount) {
        if self.cmd_tx.capacity() > CONTROL_RESERVE
            && self.cmd_tx.try_send(SessionCommand::Packet(pkt)).is_ok()
        {
            return;
        }
        if let Some(count) = drops.record() {
            let code = if self.cmd_tx.is_closed() {
                "queue.closed"
            } else {
                "queue.reserved"
            };
            tracing::debug!(operation = "webrtc.dispatch", session_id = %self.session_id,
                code, count, "Packet not enqueued for session");
        }
    }
}

struct UdpRoute {
    entry: SessionEntry,
    state: UdpState,
}

#[derive(Clone, Copy)]
enum UdpState {
    Selected,
    /// Still selected. Keep normal DTLS and media processing until a switch.
    Restarting(Instant),
    /// A single displaced direct path, for in-flight SRTP/SRTCP only.
    Draining(Instant),
}

#[derive(Default)]
pub(super) struct SessionRoutes {
    pub(super) events: observability::EventSink,
    packet_drops: FailureCount,
    unknown_ufrag: FailureCount,
    missing_ufrag: FailureCount,
    unbound: FailureCount,
    ufrag_routes: HashMap<String, SessionEntry>,
    addr_routes: HashMap<SocketAddr, UdpRoute>,
    tag_routes: HashMap<u32, SessionEntry>,
    tcp_routes: HashMap<u64, SessionEntry>,
    sessions: HashMap<String, SessionEntry>,
    closing: HashMap<String, server_utils::auth::Subject>,
}

impl SessionRoutes {
    pub fn has_tag(&self, tag: u32) -> bool {
        self.tag_routes.contains_key(&tag)
    }

    pub fn register(
        &mut self,
        tag: u32,
        session_id: String,
        local_ufrag: String,
        grant: server_utils::auth::Subject,
        cmd_tx: mpsc::Sender<SessionCommand>,
    ) {
        let entry = SessionEntry {
            owner: grant,
            session_id: session_id.clone(),
            cmd_tx,
        };
        self.tag_routes.insert(tag, entry.clone());
        self.ufrag_routes.insert(local_ufrag, entry.clone());
        self.sessions.insert(session_id, entry);
    }

    // Check the same session and action the policy approved. A fresh grant
    // for another subject must not confer ownership of an existing session.
    pub fn authorized_session(
        &self,
        authorization: &AuthorizedRequest<ResourceIntent>,
        expected: ResourceAction,
    ) -> Result<String, WebRtcSignalingError> {
        let (meta, intent, grant) = (
            authorization.meta(),
            authorization.payload(),
            authorization.grant(),
        );
        if meta.protocol != AuthProtocol::WebRtcResource
            || intent.action != expected
            || grant.is_expired()
            || self
                .sessions
                .get(&intent.session_id)
                .map(|entry| &entry.owner)
                .or_else(|| self.closing.get(&intent.session_id))
                .is_some_and(|owner| !owner.same_owner(&grant.subject))
        {
            return Err(WebRtcSignalingError::Forbidden);
        }
        Ok(intent.session_id.clone())
    }

    pub fn tcp_closed(&mut self, conn_id: u64) {
        self.tcp_routes.remove(&conn_id);
    }

    pub fn control<T>(
        &self,
        session_id: &str,
        responder: Reply<T>,
        command: impl FnOnce(Reply<T>) -> SessionCommand,
    ) {
        let error = match self.sessions.get(session_id) {
            Some(entry) => match entry.cmd_tx.try_reserve() {
                Ok(permit) if entry.cmd_tx.capacity() > 0 => {
                    permit.send(command(responder));
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    WebRtcSignalingError::NotFound("session closed".into())
                }
                _ => WebRtcSignalingError::Unavailable,
            },
            None => WebRtcSignalingError::NotFound("session not found".into()),
        };
        let _ = responder.send(Err(error));
    }

    pub fn delete(&mut self, session_id: &str) -> bool {
        let Some(entry) = self.remove(session_id) else {
            return false;
        };
        self.closing.insert(session_id.to_owned(), entry.owner);
        // Even if the receiver is already closed or saturated, dropping the
        // final sender guarantees shutdown once it drains its bounded backlog.
        let _ = entry.cmd_tx.try_send(SessionCommand::Close);
        true
    }

    pub fn ended(&mut self, id: &str) {
        self.closing.remove(id);
        self.remove(id);
    }

    fn remove(&mut self, session_id: &str) -> Option<SessionEntry> {
        let entry = self.sessions.remove(session_id)?;
        // A delayed task exit must never remove a replacement route.
        self.tag_routes.retain(|_, v| v.session_id != session_id);
        self.ufrag_routes.retain(|_, v| v.session_id != session_id);
        self.tcp_routes.retain(|_, v| v.session_id != session_id);
        self.addr_routes
            .retain(|_, route| route.entry.session_id != session_id);
        Some(entry)
    }

    pub fn dispatch_packet(
        &mut self,
        pkt: IncomingPacket,
        notify_rx: &mut mpsc::Receiver<SessionNotify>,
    ) {
        for _ in 0..32 {
            let Ok(notify) = notify_rx.try_recv() else {
                break;
            };
            self.handle_session_notify(notify);
        }

        if let TransportId::Tcp(conn_id) = pkt.transport_id
            && let Some(entry) = self.tcp_routes.get(&conn_id)
        {
            entry.packet(pkt, &mut self.packet_drops);
            return;
        }

        // A reused address must not hide the new session's ICE checks or
        // responses behind a route belonging to the former occupant.
        let kind = demux_packet(&pkt.data);
        if kind != DemuxKind::Stun
            && matches!(pkt.transport_id, TransportId::UdpV4 | TransportId::UdpV6)
            && let Some(route) = self.addr_routes.get(&pkt.src_addr)
        {
            match route.state {
                UdpState::Draining(until) if Instant::now() >= until => {
                    self.addr_routes.remove(&pkt.src_addr);
                }
                UdpState::Draining(_) if kind != DemuxKind::RtpOrRtcp => {}
                _ => {
                    route.entry.packet(pkt, &mut self.packet_drops);
                    return;
                }
            }
        }

        if kind == DemuxKind::Stun {
            if let Some(ufrag) = extract_local_ufrag(&pkt.data) {
                if let Some(entry) = self.ufrag_routes.get(&ufrag).cloned() {
                    if let TransportId::Tcp(conn_id) = pkt.transport_id {
                        self.tcp_routes.insert(conn_id, entry.clone());
                    }
                    entry.packet(pkt, &mut self.packet_drops);
                } else {
                    WebRtcServerObs::on_unknown_ufrag(&self.events, pkt.src_addr);
                    if let Some(count) = self.unknown_ufrag.record() {
                        tracing::debug!(
                            operation = "webrtc.route",
                            code = "ice.unknown_ufrag",
                            count,
                            "No session for STUN username"
                        );
                    }
                }
                return;
            }

            if let Some(tag) = extract_transaction_tag(&pkt.data)
                && let Some(entry) = self.tag_routes.get(&tag)
            {
                entry.packet(pkt, &mut self.packet_drops);
                return;
            }

            WebRtcServerObs::on_missing_ufrag(&self.events, pkt.src_addr);
            if let Some(count) = self.missing_ufrag.record() {
                tracing::debug!(
                    operation = "webrtc.route",
                    code = "ice.missing_ufrag",
                    len = pkt.data.len(),
                    count,
                    "No matching STUN route"
                );
            }
        } else {
            WebRtcServerObs::on_unbound_non_stun(&self.events, pkt.src_addr, kind);
            if let Some(count) = self.unbound.record() {
                tracing::debug!(operation = "webrtc.route", code = "ice.unbound",
                    kind = ?kind, len = pkt.data.len(), count, "Packet from unbound peer");
            }
        }
    }

    pub fn handle_session_notify(&mut self, notify: SessionNotify) {
        match notify {
            SessionNotify::PeerAddrBound {
                session_id,
                peer_addr,
            } => {
                let Some(entry) = self.sessions.get(&session_id) else {
                    return;
                };
                if let Some(route) = self.addr_routes.get_mut(&peer_addr)
                    && route.entry.session_id == session_id
                    && !matches!(route.state, UdpState::Draining(_))
                {
                    route.state = UdpState::Selected;
                    return;
                }
                self.addr_routes.retain(|_, route| {
                    if route.entry.session_id != session_id {
                        return true;
                    }
                    if let UdpState::Restarting(until) = route.state
                        && Instant::now() < until
                    {
                        route.state = UdpState::Draining(until);
                        return true;
                    }
                    false
                });
                self.addr_routes.insert(
                    peer_addr,
                    UdpRoute {
                        entry: entry.clone(),
                        state: UdpState::Selected,
                    },
                );
            }
            SessionNotify::PeerAddrUnbound { session_id } => {
                self.addr_routes
                    .retain(|_, route| route.entry.session_id != session_id);
            }
            SessionNotify::UfragRotated {
                session_id,
                new_ufrag,
                previous_udp,
            } => {
                if let Some(entry) = self.sessions.get(&session_id).cloned() {
                    self.ufrag_routes.insert(new_ufrag, entry);
                    // Never recreate a displaced address: a new owner may
                    // already have bound it. A further rotation evicts the
                    // previous drain and cannot extend an uncompleted one.
                    self.addr_routes.retain(|addr, route| {
                        if route.entry.session_id != session_id {
                            return true;
                        }
                        if matches!(route.state, UdpState::Draining(_)) {
                            return false;
                        }
                        if let Some((peer, until)) = previous_udp
                            && peer == *addr
                        {
                            route.state = UdpState::Restarting(match route.state {
                                UdpState::Restarting(original) => original.min(until),
                                _ => until,
                            });
                        }
                        true
                    });
                }
            }
            SessionNotify::UfragRetired {
                session_id,
                old_ufrag,
            } => {
                if self
                    .ufrag_routes
                    .get(&old_ufrag)
                    .is_some_and(|e| e.session_id == session_id)
                {
                    self.ufrag_routes.remove(&old_ufrag);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn bind(routes: &mut SessionRoutes, id: &str, peer_addr: SocketAddr) {
        routes.handle_session_notify(SessionNotify::PeerAddrBound {
            session_id: id.into(),
            peer_addr,
        });
    }

    fn register_udp(
        routes: &mut SessionRoutes,
        id: &str,
        tag: u32,
        peer_addr: SocketAddr,
    ) -> mpsc::Receiver<SessionCommand> {
        let (tx, rx) = mpsc::channel(CONTROL_RESERVE + 16);
        routes.register(
            tag,
            id.into(),
            id.into(),
            server_utils::auth::Subject::Anonymous,
            tx,
        );
        bind(routes, id, peer_addr);
        rx
    }

    fn rotate(routes: &mut SessionRoutes, next: &str, previous_udp: Option<(SocketAddr, Instant)>) {
        routes.handle_session_notify(SessionNotify::UfragRotated {
            session_id: "active".into(),
            new_ufrag: next.into(),
            previous_udp,
        });
    }

    fn dispatch(routes: &mut SessionRoutes, src_addr: SocketAddr, data: &[u8]) {
        let (_, mut notifications) = mpsc::channel(1);
        routes.dispatch_packet(
            IncomingPacket {
                transport_id: if src_addr.is_ipv4() {
                    TransportId::UdpV4
                } else {
                    TransportId::UdpV6
                },
                src_addr,
                tcp_tx: None,
                data: data.to_vec(),
            },
            &mut notifications,
        );
    }

    #[test]
    fn ice_restart_udp_delivers_only_media_from_the_previous_address_after_rebinding() {
        let mut routes = SessionRoutes::default();
        let old = "127.0.0.1:9000".parse().unwrap();
        let new = "127.0.0.1:9001".parse().unwrap();
        let mut rx = register_udp(&mut routes, "active", 42, old);
        let until = Instant::now() + Duration::from_secs(10);
        rotate(&mut routes, "next", Some((old, until)));
        // A successful check can retire the old username before nomination.
        routes.handle_session_notify(SessionNotify::UfragRetired {
            session_id: "active".into(),
            old_ufrag: "active".into(),
        });
        bind(&mut routes, "active", new);
        bind(&mut routes, "active", new);
        // The dispatcher classifies packets. Only the session authenticates them.
        dispatch(&mut routes, old, &[22, 0xfe, 0xfd]);
        dispatch(&mut routes, old, &[0x40, 0x01]);
        dispatch(&mut routes, old, &[0x80, 96]);
        dispatch(&mut routes, old, &[0x80, 200]);
        dispatch(&mut routes, new, &[22, 0xfe, 0xfd]);
        assert_eq!(rx.len(), 3);
        for (address, kind) in [(old, 96), (old, 200), (new, 0xfe)] {
            let SessionCommand::Packet(pkt) = rx.try_recv().unwrap() else {
                panic!("expected routed packet");
            };
            assert_eq!((pkt.src_addr, pkt.data[1]), (address, kind));
        }
        assert!(matches!(routes.addr_routes[&old].state, UdpState::Draining(d) if d == until));
        // Advance only the deadline, without a wall-clock sleep.
        routes.addr_routes.get_mut(&old).unwrap().state = UdpState::Draining(Instant::now());
        dispatch(&mut routes, old, &[0x80, 96]);
        assert!(rx.is_empty());
        assert!(!routes.addr_routes.contains_key(&old));
    }

    #[test]
    fn ice_restart_udp_keeps_one_generation_and_never_renews_a_pending_handoff() {
        let mut routes = SessionRoutes::default();
        let a = "[::1]:9000".parse().unwrap();
        let b = "[::1]:9001".parse().unwrap();
        let c = "[::1]:9002".parse().unwrap();
        let mut rx = register_udp(&mut routes, "active", 42, a);
        let until = Instant::now() + Duration::from_secs(10);
        let later = until + Duration::from_secs(1);
        rotate(&mut routes, "first", Some((a, until)));
        rotate(&mut routes, "second", Some((a, later)));
        bind(&mut routes, "active", b);
        assert!(matches!(routes.addr_routes[&a].state, UdpState::Draining(d) if d == until));
        rotate(&mut routes, "third", Some((b, later)));
        dispatch(&mut routes, a, &[0x80, 96]);
        assert!(rx.is_empty());
        bind(&mut routes, "active", c);
        for addr in [a, b, c] {
            dispatch(&mut routes, addr, &[0x80, 96]);
        }
        for expected in [b, c] {
            assert!(
                matches!(rx.try_recv(), Ok(SessionCommand::Packet(pkt)) if pkt.src_addr == expected)
            );
        }
        assert!(rx.is_empty());
        routes.handle_session_notify(SessionNotify::PeerAddrUnbound {
            session_id: "active".into(),
        });
        assert!(routes.addr_routes.is_empty());
    }

    #[test]
    fn ice_restart_udp_same_address_and_unestablished_paths_do_not_create_aliases() {
        let mut routes = SessionRoutes::default();
        let a = "127.0.0.1:9000".parse().unwrap();
        let b = "127.0.0.1:9001".parse().unwrap();
        let rx = register_udp(&mut routes, "active", 42, a);
        let until = Instant::now() + Duration::from_secs(10);
        rotate(&mut routes, "same", Some((a, until)));
        bind(&mut routes, "active", a);
        assert!(matches!(routes.addr_routes[&a].state, UdpState::Selected));
        bind(&mut routes, "active", b);
        dispatch(&mut routes, a, &[0x80, 96]);
        rotate(&mut routes, "unestablished", None);
        bind(&mut routes, "active", a);
        dispatch(&mut routes, b, &[0x80, 96]);
        rotate(&mut routes, "expired", Some((a, Instant::now())));
        bind(&mut routes, "active", b);
        dispatch(&mut routes, a, &[0x80, 96]);
        assert!(rx.is_empty());
        assert_eq!(routes.addr_routes.len(), 1);
    }

    #[test]
    fn ice_restart_udp_stun_and_reused_address_belong_to_the_new_session() {
        use stun_formats::{
            attributes::rfc8489::Username, builder::Signing, message::Message, methods::StunMethod,
        };
        use stun_proto::tx_pool::encode_tagged_transaction_id;

        let mut routes = SessionRoutes::default();
        let old = "127.0.0.1:9000".parse().unwrap();
        let new = "127.0.0.1:9001".parse().unwrap();
        let active = register_udp(&mut routes, "active", 42, old);
        let (tx, mut replacement) = mpsc::channel(CONTROL_RESERVE + 4);
        routes.register(
            43,
            "other".into(),
            "other".into(),
            server_utils::auth::Subject::Anonymous,
            tx,
        );
        let request = Message::request(
            StunMethod::BINDING,
            encode_tagged_transaction_id(43, [7; 8]),
        )
        .attr(&Username("other:peer".into()))
        .unwrap()
        .finish(Signing::fingerprint())
        .unwrap();
        let reply = Message::success_response(&request)
            .finish(Signing::fingerprint())
            .unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        rotate(&mut routes, "next", Some((old, until)));
        dispatch(&mut routes, old, &request.encode().unwrap());
        bind(&mut routes, "active", new);
        dispatch(&mut routes, old, &reply.encode().unwrap());
        assert_eq!(replacement.len(), 2);
        assert!(active.is_empty());
        bind(&mut routes, "other", old);
        assert!(routes.delete("active"));
        assert!(active.is_closed());
        // Queued notifications and a late task exit must not resurrect
        // the deleted session or remove the new owner's binding.
        bind(&mut routes, "active", old);
        rotate(&mut routes, "other", Some((old, until)));
        routes.ended("active");
        dispatch(&mut routes, old, &[0x80, 200]);
        dispatch(&mut routes, new, &[0x80, 96]);
        assert_eq!(replacement.len(), 3);
        assert_eq!(routes.ufrag_routes["other"].session_id, "other");
        assert_eq!(routes.addr_routes.len(), 1);
        assert!(
            matches!(replacement.try_recv(), Ok(SessionCommand::Packet(pkt)) if pkt.data == request.encode().unwrap())
        );
    }

    #[test]
    fn packet_bursts_leave_room_for_control_and_delete() {
        let mut routes = SessionRoutes::default();
        let (tx, mut rx) = mpsc::channel(CONTROL_RESERVE + 1);
        routes.register(
            42,
            "active".into(),
            "user".into(),
            server_utils::auth::Subject::Anonymous,
            tx,
        );
        let peer_addr = "127.0.0.1:9000".parse().unwrap();
        routes.handle_session_notify(SessionNotify::PeerAddrBound {
            session_id: "active".into(),
            peer_addr,
        });
        let (_, mut notifications) = mpsc::channel(16);
        for _ in 0..100 {
            routes.dispatch_packet(
                IncomingPacket {
                    transport_id: TransportId::UdpV4,
                    src_addr: peer_addr,
                    tcp_tx: None,
                    data: vec![0x80, 96],
                },
                &mut notifications,
            );
        }
        assert_eq!(rx.len(), 1);
        assert_eq!(routes.packet_drops.total(), 99);
        for n in 0..CONTROL_RESERVE {
            let (tx, mut reply) = webrtc_signaling::server::test_reply();
            routes.control("active", tx, |responder| SessionCommand::SelectLayer {
                encoding_id: None,
                responder,
            });
            if n + 1 == CONTROL_RESERVE {
                assert!(matches!(
                    reply.try_recv(),
                    Ok(Err(WebRtcSignalingError::Unavailable))
                ));
            } else {
                assert!(matches!(
                    reply.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
            }
        }
        assert!(routes.delete("active"));
        assert!(!routes.delete("active"));
        assert!(rx.is_closed());
        assert!(matches!(rx.try_recv(), Ok(SessionCommand::Packet(_))));
        for _ in 1..CONTROL_RESERVE {
            assert!(matches!(
                rx.try_recv(),
                Ok(SessionCommand::SelectLayer { .. })
            ));
        }
        assert!(matches!(rx.try_recv(), Ok(SessionCommand::Close)));
        assert!(rx.is_empty());
    }

    #[test]
    fn late_close_after_delete_cannot_erase_reused_routes() {
        let mut routes = SessionRoutes::default();
        let peer_addr = "127.0.0.1:9001".parse().unwrap();
        let mut receivers = Vec::new();
        for id in ["old", "new"] {
            let (tx, rx) = mpsc::channel(1);
            if id == "old" {
                // DELETE must revoke every producer even when no slot remains.
                tx.try_send(SessionCommand::Close).unwrap();
            }
            routes.register(
                7,
                id.into(),
                "reused".into(),
                server_utils::auth::Subject::Anonymous,
                tx,
            );
            routes.handle_session_notify(SessionNotify::PeerAddrBound {
                session_id: id.into(),
                peer_addr,
            });
            routes.tcp_routes.insert(1, routes.sessions[id].clone());
            if id == "old" {
                assert!(routes.delete(id));
                assert!(rx.is_closed());
            }
            receivers.push(rx);
        }
        routes.ended("old");
        assert_eq!(routes.tag_routes[&7].session_id, "new");
        assert_eq!(routes.ufrag_routes["reused"].session_id, "new");
        assert_eq!(routes.addr_routes[&peer_addr].entry.session_id, "new");
        assert_eq!(routes.tcp_routes[&1].session_id, "new");
        assert!(!receivers[1].is_closed());
    }
}
