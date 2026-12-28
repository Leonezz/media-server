//! Full ICE check pacing, nomination and periodic consent requests.

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use stun_formats::{
    attributes::{
        rfc8445::{IceControlled, IceControlling, Priority, UseCandidate},
        rfc8489::Username,
    },
    builder::Signing,
    errors::StunMessageResult,
    header::TransactionId,
    message::Message as StunMessage,
    methods::StunMethod,
};
use stun_proto::tx_pool::encode_tagged_transaction_id;
use utils::random::random_fill;
use webrtc_formats::sdp_extension::rfc8445::{TYPE_PREF_PRFLX, compute_candidate_priority};

use super::{FullIceEngine, IceAgent, IceEvent, IcePoll, IceRole, IceState, SelectedPair};
use crate::{ice::checklist::PairState, transport::TransportId};

const TA_PACING_INTERVAL: Duration = Duration::from_millis(50);
pub(super) const OUTBOUND_CONSENT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub(super) enum FullTxTag {
    GatherSrflx {
        base_transport: TransportId,
        base_addr: SocketAddr,
    },
    ConnectivityCheck {
        pair_id: u64,
        transport_id: TransportId,
        nominate: bool,
        sent_role: IceRole,
    },
    ConsentProbe {
        transport_id: TransportId,
    },
}

impl FullTxTag {
    pub(super) fn transport_id(&self) -> TransportId {
        match *self {
            Self::GatherSrflx { base_transport, .. } => base_transport,
            Self::ConnectivityCheck { transport_id, .. } | Self::ConsentProbe { transport_id } => {
                transport_id
            }
        }
    }
}

impl FullIceEngine {
    pub(super) fn reset_checklist(&mut self) {
        self.remote_candidates.clear();
        self.checklist.clear();
        self.tx_pool
            .cancel_by(|tag| matches!(tag, FullTxTag::ConnectivityCheck { .. }));
        self.next_ta_at = None;
    }
}

impl IceAgent {
    pub(super) fn update_selected_pair(
        &mut self,
        now: Instant,
        next: SelectedPair,
        poll: &mut IcePoll,
    ) {
        let is_nominated = next.nominated;
        let prev = self.selected_pair.replace(next.clone());
        if prev.as_ref() != Some(&next) {
            poll.events.push(IceEvent::SelectedPairUpdated {
                prev,
                current: next,
            });
        }

        let target_state = if is_nominated {
            IceState::Completed
        } else {
            IceState::Connected
        };
        if self.state != target_state && self.state != IceState::Completed {
            self.state = target_state;
            poll.events.push(IceEvent::StateChanged(target_state));
        }

        if let Some(ref mut full) = self.full
            && full.next_consent_probe_at.is_none()
        {
            full.next_consent_probe_at = now.checked_add(OUTBOUND_CONSENT_INTERVAL);
        }
    }

    pub(super) fn drive_ta_step(&mut self, now: Instant, poll: &mut IcePoll) {
        if self.remote_creds.is_none() {
            return;
        }
        let pair_id = {
            let Some(ref mut full) = self.full else {
                return;
            };
            let Some(next_ta) = full.next_ta_at else {
                return;
            };
            if now < next_ta {
                return;
            }
            let pid = full.checklist.pop_next_check().map(|p| p.id);
            full.next_ta_at = if pid.is_some() && full.checklist.has_pending_checks() {
                now.checked_add(TA_PACING_INTERVAL)
            } else {
                None
            };
            pid
        };

        if let Some(pid) = pair_id {
            let nominate = self.role == IceRole::Controlling;
            self.send_check_for_pair(now, pid, nominate, poll);
        }
    }

    pub(super) fn check_succeeded(
        &mut self,
        now: Instant,
        pair_id: u64,
        nominate: bool,
        poll: &mut IcePoll,
    ) {
        self.last_consent_at = Some(now);
        let Some(full) = &mut self.full else { return };
        let Some(pair) = full.checklist.pair_mut(pair_id) else {
            return;
        };
        pair.state = PairState::Succeeded;
        pair.nominated |= nominate;
        pair.nomination_in_flight = None;
        // reset_checklist retires all checks from earlier generations.
        self.generation_nominated |= nominate;

        let selected = SelectedPair {
            transport_id: pair.local_transport,
            peer_addr: pair.remote_addr,
            local_type: pair.local_type.clone(),
            remote_type: pair.remote_type.clone(),
            nominated: pair.nominated,
        };
        let needs_nomination = self.role == IceRole::Controlling && !selected.nominated;
        if needs_nomination {
            full.checklist.push_triggered(pair_id);
        }
        // Establishment may use the first successful check. During restart
        // the previous completed UDP route still carries media; a controlled
        // check is connectivity evidence only, not permission to replace it.
        let keep_established_udp = self.restart_count != 0
            && matches!(
                selected.transport_id,
                TransportId::UdpV4 | TransportId::UdpV6
            )
            && self.state == IceState::Completed
            && !self.generation_nominated
            && self.selected_pair.as_ref().is_some_and(|current| {
                matches!(
                    current.transport_id,
                    TransportId::UdpV4 | TransportId::UdpV6
                )
            });
        if selected.nominated
            || (!keep_established_udp
                && self
                    .selected_pair
                    .as_ref()
                    .is_none_or(|current| !current.nominated))
        {
            self.update_selected_pair(now, selected, poll);
        }
        if needs_nomination {
            self.send_check_for_pair(now, pair_id, true, poll);
        }
    }

    pub(super) fn check_rejected(
        &mut self,
        now: Instant,
        pair_id: u64,
        sent_role: IceRole,
        role_conflict: bool,
        poll: &mut IcePoll,
    ) {
        if !role_conflict {
            if let Some(pair) = self
                .full
                .as_mut()
                .and_then(|full| full.checklist.pair_mut(pair_id))
            {
                pair.state = PairState::Failed;
            }
            return;
        }
        // Another response may have already resolved the same role conflict.
        if self.role == sent_role {
            let next_role = match sent_role {
                IceRole::Controlling => IceRole::Controlled,
                IceRole::Controlled => IceRole::Controlling,
            };
            self.set_role(next_role);
            poll.events.push(IceEvent::RoleConflictFlipped(next_role));
        }
        if let Some(full) = &mut self.full
            && let Some(pair) = full.checklist.pair_mut(pair_id)
        {
            pair.state = PairState::Waiting;
            pair.nomination_in_flight = None;
            full.checklist.push_triggered(pair_id);
            full.next_ta_at.get_or_insert(now);
        }
        self.drive_ta_step(now, poll);
    }

    fn send_check_for_pair(
        &mut self,
        now: Instant,
        pair_id: u64,
        nominate: bool,
        poll: &mut IcePoll,
    ) {
        if self.remote_creds.is_none() {
            return;
        }
        let Some(pair) = self
            .full
            .as_mut()
            .and_then(|full| full.checklist.pair_mut(pair_id))
        else {
            return;
        };
        let tx_id = new_tagged_tx_id(self.session_tag);
        pair.state = PairState::InProgress;
        if nominate {
            pair.nomination_in_flight = Some(tx_id);
        }
        let remote_addr = pair.remote_addr;
        let priority = pair.local_priority;
        let tag = FullTxTag::ConnectivityCheck {
            pair_id,
            transport_id: pair.local_transport,
            nominate,
            sent_role: self.role,
        };
        self.send_binding_check(now, tx_id, remote_addr, priority, tag, poll);
    }

    pub(super) fn send_consent_probe(&mut self, now: Instant, poll: &mut IcePoll) {
        let Some(sel) = &self.selected_pair else {
            return;
        };
        self.send_binding_check(
            now,
            new_tagged_tx_id(self.session_tag),
            sel.peer_addr,
            compute_candidate_priority(TYPE_PREF_PRFLX, 65535, 1),
            FullTxTag::ConsentProbe {
                transport_id: sel.transport_id,
            },
            poll,
        );
    }

    fn send_binding_check(
        &mut self,
        now: Instant,
        tx_id: TransactionId,
        remote_addr: SocketAddr,
        priority: u32,
        tag: FullTxTag,
        poll: &mut IcePoll,
    ) {
        let (Some(remote), Some(full)) = (&self.remote_creds, &mut self.full) else {
            return;
        };
        let nominate = matches!(
            tag,
            FullTxTag::ConnectivityCheck {
                nominate: true,
                sent_role: IceRole::Controlling,
                ..
            }
        );
        let username = format!("{}:{}", remote.ufrag, self.local_creds.ufrag);
        let Ok(raw_req) = encode_binding_check(
            tx_id,
            username,
            &remote.pwd,
            priority,
            self.role,
            self.tie_breaker,
            nominate,
        ) else {
            if let FullTxTag::ConnectivityCheck { pair_id, .. } = tag
                && let Some(pair) = full.checklist.pair_mut(pair_id)
            {
                pair.state = PairState::Failed;
                pair.nomination_in_flight = None;
            }
            return;
        };

        let transport = tag.transport_id();
        let transmit = full.tx_pool.start_request(
            now,
            tx_id,
            remote_addr,
            raw_req,
            matches!(transport, TransportId::Tcp(_)),
            tag,
        );
        self.emit_stun(now, transport, remote_addr, transmit.bytes, poll);
    }
}

fn encode_binding_check(
    tx_id: TransactionId,
    username: String,
    password: &str,
    priority: u32,
    role: IceRole,
    tie_breaker: u64,
    nominate: bool,
) -> StunMessageResult<Vec<u8>> {
    let builder = StunMessage::request(StunMethod::BINDING, tx_id)
        .attr(&Username(username))?
        .attr(&Priority(priority))?;
    let mut builder = match role {
        IceRole::Controlling => builder.attr(&IceControlling(tie_breaker))?,
        IceRole::Controlled => builder.attr(&IceControlled(tie_breaker))?,
    };
    if nominate {
        builder = builder.attr(&UseCandidate)?;
    }
    builder
        .finish(Signing::fingerprint().with_short_term_integrity(password))?
        .encode()
}

pub(super) fn new_tagged_tx_id(session_tag: u32) -> TransactionId {
    let mut tail = [0u8; 8];
    random_fill(&mut tail);
    encode_tagged_transaction_id(session_tag, tail)
}
