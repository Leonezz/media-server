//! Packet and signaling routing. The dispatcher is the only writer of these
//! tables. No operation here waits for a session or the stream center.
use std::{collections::HashMap, net::SocketAddr};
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

#[derive(Default)]
pub(super) struct SessionRoutes {
    pub(super) events: observability::EventSink,
    packet_drops: FailureCount,
    unknown_ufrag: FailureCount,
    missing_ufrag: FailureCount,
    unbound: FailureCount,
    ufrag_routes: HashMap<String, SessionEntry>,
    addr_routes: HashMap<SocketAddr, SessionEntry>,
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
        self.addr_routes.retain(|_, v| v.session_id != session_id);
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

        if matches!(pkt.transport_id, TransportId::UdpV4 | TransportId::UdpV6)
            && let Some(entry) = self.addr_routes.get(&pkt.src_addr)
        {
            entry.packet(pkt, &mut self.packet_drops);
            return;
        }

        let kind = demux_packet(&pkt.data);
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
                self.addr_routes.retain(|_, v| v.session_id != session_id);
                if let Some(entry) = self.sessions.get(&session_id).cloned() {
                    self.addr_routes.insert(peer_addr, entry);
                }
            }
            SessionNotify::UfragRotated {
                session_id,
                new_ufrag,
            } => {
                if let Some(entry) = self.sessions.get(&session_id).cloned() {
                    self.ufrag_routes.insert(new_ufrag, entry);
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
    use super::*;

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
        assert_eq!(routes.addr_routes[&peer_addr].session_id, "new");
        assert_eq!(routes.tcp_routes[&1].session_id, "new");
        assert!(!receivers[1].is_closed());
    }
}
