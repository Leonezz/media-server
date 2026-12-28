//! Inbound STUN dispatch, request authentication, role conflicts and response validation.

use std::{net::SocketAddr, time::Instant};

use bytes::Bytes;
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8445::{IceControlled, IceControlling, Priority, UseCandidate},
        rfc8489::{ErrorCode, Fingerprint, Username, XorMappedAddress},
    },
    error_codes::ERROR_CODE_ROLE_CONFLICT,
    header::MessageClass,
    message::Message as StunMessage,
    methods::StunMethod,
};
use stun_proto::validation::{
    StunErrorKind, StunIntegrityParams, StunValidationError, encode_binding_success,
    encode_stun_error, validate_stun_request,
};
use webrtc_formats::sdp_extension::rfc8445::{
    Candidate, CandidateType, TYPE_PREF_PRFLX, compute_candidate_priority, compute_local_preference,
};

use super::{
    IceAgent, IceCredentials, IceEvent, IcePoll, IceRole, IceTransmit, SelectedPair,
    checks::FullTxTag,
};
use crate::{transport::TransportId, types::IceMode};

const ICE_KNOWN_REQUIRED_ATTRS: &[u16] = &[Priority::ATTR_TYPE, UseCandidate::ATTR_TYPE];

/// Extract the `<local_ufrag>` prefix from an incoming STUN `USERNAME` attribute (`<local>:<remote>`).
pub fn extract_local_ufrag(raw_stun: &[u8]) -> Option<String> {
    let msg = StunMessage::decode(raw_stun).ok()?;
    if msg.message_class() != MessageClass::Request {
        return None;
    }
    let username = msg.get_attr::<Username>()?.ok()?;
    let local = username.0.split(':').next()?;
    if local.is_empty() {
        None
    } else {
        Some(local.to_string())
    }
}

impl IceAgent {
    pub(super) fn handle_stun_packet_inner(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
        poll: &mut IcePoll,
    ) {
        let Ok(peek_msg) = StunMessage::decode(raw) else {
            return;
        };

        match peek_msg.message_class() {
            MessageClass::Request => {
                self.handle_inbound_stun_request(now, transport_id, src_addr, raw, poll);
            }
            MessageClass::SuccessResponse | MessageClass::ErrorResponse => {
                self.handle_inbound_stun_response(now, src_addr, raw, peek_msg, poll);
            }
            MessageClass::Indication => {}
        }
    }

    fn authenticate_request(
        &mut self,
        now: Instant,
        raw: &[u8],
        poll: &mut IcePoll,
    ) -> Result<(StunMessage, String), StunValidationError> {
        let remote = self.remote_creds.as_ref().map(|c| c.ufrag.as_str());
        let primary = build_short_term_policy(&self.local_creds, remote);
        match validate_stun_request(raw, &primary, false, ICE_KNOWN_REQUIRED_ATTRS) {
            Ok(valid) => {
                if let Some((old, _)) = self.prev_local_creds.take() {
                    poll.events.push(IceEvent::PreviousUfragRetired(old.ufrag));
                }
                Ok((valid.message, self.local_creds.pwd.clone()))
            }
            Err(
                err @ StunValidationError::ErrorResponse {
                    kind: StunErrorKind::Unauthenticated401,
                    ..
                },
            ) => {
                // The former username has its own remote suffix during restart.
                // On failure preserve the rejection from the current credentials.
                self.previous_request(now, raw)
                    .map(|(message, previous)| (message, previous.pwd.clone()))
                    .ok_or(err)
            }
            Err(err) => Err(err),
        }
    }

    fn previous_request(&self, now: Instant, raw: &[u8]) -> Option<(StunMessage, &IceCredentials)> {
        let (previous, deadline) = self.prev_local_creds.as_ref()?;
        if deadline.is_some_and(|d| now >= d) {
            return None;
        }
        let valid = validate_stun_request(
            raw,
            &build_short_term_policy(previous, None),
            false,
            ICE_KNOWN_REQUIRED_ATTRS,
        )
        .ok()?;
        Some((valid.message, previous))
    }

    /// The old port no longer belongs to the current checklist. Reply to a
    /// delayed authenticated check from that port without refreshing consent,
    /// changing roles, reviving a candidate or completing a new transaction.
    pub(crate) fn answer_previous_check(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
    ) -> IcePoll {
        let mut poll = IcePoll::default();
        if let Some((msg, previous)) = self.previous_request(now, raw)
            && msg.message_class() == MessageClass::Request
            && msg.message_method() == StunMethod::BINDING
            && let Ok(bytes) = encode_binding_success(&msg, src_addr, Some(previous.pwd.as_bytes()))
        {
            self.emit_stun(now, transport_id, src_addr, bytes, &mut poll);
        }
        poll
    }

    fn handle_inbound_stun_request(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
        poll: &mut IcePoll,
    ) {
        let (msg, used_signing_pwd) = match self.authenticate_request(now, raw, poll) {
            Ok(validated) => validated,
            Err(StunValidationError::SilentDiscard(_)) => return,
            Err(StunValidationError::RejectionFailed(error)) => {
                poll.failures.push(error.into());
                return;
            }
            Err(StunValidationError::ErrorResponse {
                kind,
                response_bytes,
            }) => {
                poll.events.push(IceEvent::AuthFailed { src_addr, kind });
                self.emit_stun(now, transport_id, src_addr, response_bytes, poll);
                return;
            }
        };
        if msg.message_method() != StunMethod::BINDING {
            return;
        }

        // Role conflict resolution per RFC 8445 §7.3.1.1
        let role_conflict = |agent: &mut Self, poll: &mut IcePoll| match encode_stun_error(
            &msg,
            ERROR_CODE_ROLE_CONFLICT,
            Some(used_signing_pwd.as_bytes()),
            None,
            None,
        ) {
            Ok(bytes) => agent.emit_stun(now, transport_id, src_addr, bytes, poll),
            Err(error) => poll.failures.push(error.into()),
        };
        if let Some(Ok(peer_controlled)) = msg.get_attr::<IceControlled>()
            && self.role == IceRole::Controlled
        {
            if self.mode == IceMode::Lite || self.tie_breaker < peer_controlled.0 {
                return role_conflict(self, poll);
            } else {
                self.set_role(IceRole::Controlling);
                poll.events
                    .push(IceEvent::RoleConflictFlipped(IceRole::Controlling));
            }
        }
        if let Some(Ok(peer_controlling)) = msg.get_attr::<IceControlling>()
            && self.role == IceRole::Controlling
        {
            if self.tie_breaker >= peer_controlling.0 {
                return role_conflict(self, poll);
            } else {
                self.set_role(IceRole::Controlled);
                poll.events
                    .push(IceEvent::RoleConflictFlipped(IceRole::Controlled));
            }
        }

        // An authenticated STUN Binding Request refreshes RFC 7675 consent.
        self.last_consent_at = Some(now);

        let mut remote_cand_type = CandidateType::Host;
        if let Some(ref mut full) = self.full {
            if let Some(existing_rc) = full
                .remote_candidates
                .iter()
                .find(|c| c.socket_addr() == Some(src_addr))
            {
                remote_cand_type = existing_rc.candidate_type.clone();
            } else if matches!(
                transport_id,
                TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_)
            ) {
                let peer_prio = msg
                    .get_attr::<Priority>()
                    .and_then(Result::ok)
                    .map(|p| p.0)
                    .unwrap_or_else(|| {
                        compute_candidate_priority(
                            TYPE_PREF_PRFLX,
                            compute_local_preference(src_addr.ip(), 0),
                            1,
                        )
                    });
                let prflx = Candidate::udp_prflx(peer_prio, src_addr);
                remote_cand_type = CandidateType::Prflx;
                full.remote_candidates.push(prflx.clone());
                let is_ctrl = self.role == IceRole::Controlling;
                for (idx, lc) in self.local_candidates.iter().enumerate() {
                    if lc.transport_id == transport_id {
                        full.checklist.upsert_pair(idx, lc, &prflx, is_ctrl);
                    }
                }
            }

            if let Some(pair_id) = full.checklist.find_pair_id(transport_id, src_addr) {
                full.checklist.push_triggered(pair_id);
                if self.remote_creds.is_some() && full.next_ta_at.is_none() {
                    full.next_ta_at = Some(now);
                }
            }
        }

        let nominated_flag = msg.has_attr::<UseCandidate>() && self.role == IceRole::Controlled;
        // A request accepted with the current credentials retires the
        // previous ones in authenticate_request. A grace-period nomination
        // can keep the route alive but cannot confirm the new generation.
        if nominated_flag && self.prev_local_creds.is_none() {
            self.generation_nominated = true;
        }
        let should_select = match &self.selected_pair {
            None => true,
            Some(cur) if !cur.nominated => {
                nominated_flag || (cur.peer_addr == src_addr && cur.transport_id == transport_id)
            }
            Some(cur) => {
                nominated_flag && (cur.peer_addr != src_addr || cur.transport_id != transport_id)
            }
        };

        if should_select {
            let local_type = self.local_type_for(transport_id);
            self.update_selected_pair(
                now,
                SelectedPair {
                    transport_id,
                    peer_addr: src_addr,
                    local_type,
                    remote_type: remote_cand_type,
                    nominated: nominated_flag
                        || self
                            .selected_pair
                            .as_ref()
                            .is_some_and(|c| c.nominated && c.peer_addr == src_addr),
                },
                poll,
            );
        }

        if let Ok(bytes) = encode_binding_success(&msg, src_addr, Some(used_signing_pwd.as_bytes()))
        {
            self.emit_stun(now, transport_id, src_addr, bytes, poll);
        }

        self.drive_ta_step(now, poll);
    }

    fn handle_inbound_stun_response(
        &mut self,
        now: Instant,
        src_addr: SocketAddr,
        raw: &[u8],
        msg: StunMessage,
        poll: &mut IcePoll,
    ) {
        let Some(ref mut full) = self.full else {
            return;
        };

        if msg.has_attr::<Fingerprint>() && !StunMessage::verify_fingerprint(raw) {
            return;
        }

        let tx_id = *msg.transaction_id();
        let Some(peek_tag) = full.tx_pool.get_tag(&tx_id) else {
            return;
        };

        if matches!(
            peek_tag,
            FullTxTag::ConnectivityCheck { .. } | FullTxTag::ConsentProbe { .. }
        ) && msg.message_class() == MessageClass::SuccessResponse
            && let Some(ref rem) = self.remote_creds
            && !StunMessage::verify_integrity(raw, rem.pwd.as_bytes())
        {
            return;
        }

        let Some(done) = full.tx_pool.on_response(now, src_addr, msg) else {
            return;
        };
        if let Some(rtt) = done.rtt {
            poll.events.push(IceEvent::StunRttSample(rtt));
        }

        match (done.tag, done.response.message_class()) {
            (
                FullTxTag::GatherSrflx {
                    base_transport,
                    base_addr,
                },
                MessageClass::SuccessResponse,
            ) => {
                if let Some(Ok(XorMappedAddress(mapped))) =
                    done.response.get_attr::<XorMappedAddress>()
                {
                    self.record_server_reflexive(now, base_transport, base_addr, mapped, poll);
                }
            }
            (
                FullTxTag::ConnectivityCheck {
                    pair_id, nominate, ..
                },
                MessageClass::SuccessResponse,
            ) => {
                self.check_succeeded(now, pair_id, nominate, poll);
            }
            (
                FullTxTag::ConnectivityCheck {
                    pair_id, sent_role, ..
                },
                MessageClass::ErrorResponse,
            ) => {
                let conflict = done
                    .response
                    .get_attr::<ErrorCode>()
                    .and_then(Result::ok)
                    .is_some_and(|error| error.code == ERROR_CODE_ROLE_CONFLICT);
                self.check_rejected(now, pair_id, sent_role, conflict, poll);
            }
            (FullTxTag::ConsentProbe { .. }, MessageClass::SuccessResponse) => {
                self.last_consent_at = Some(now);
            }
            _ => {}
        }
    }

    fn local_type_for(&self, transport_id: TransportId) -> CandidateType {
        self.local_candidates
            .iter()
            .find(|c| c.transport_id == transport_id)
            .map(|c| c.candidate.candidate_type.clone())
            .unwrap_or(CandidateType::Host)
    }

    pub(super) fn emit_stun(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        dst: SocketAddr,
        bytes: impl Into<Bytes>,
        poll: &mut IcePoll,
    ) {
        let bytes = bytes.into();
        if let TransportId::TurnRelay(relay_idx) = transport_id {
            match self.wrap_turn_payload(now, relay_idx, dst, &bytes) {
                Ok(Some((base_tid, turn_srv, wrapped))) => {
                    poll.transmits
                        .extend(wrapped.into_iter().map(|bytes| IceTransmit {
                            transport_id: base_tid,
                            dst: turn_srv,
                            bytes,
                        }));
                }
                Ok(None) => {}
                Err(error) => poll.failures.push(error),
            }
        } else {
            poll.transmits.push(IceTransmit {
                transport_id,
                dst,
                bytes,
            });
        }
    }
}

fn build_short_term_policy(
    creds: &IceCredentials,
    remote_ufrag: Option<&str>,
) -> StunIntegrityParams {
    let expected_username = remote_ufrag
        .filter(|r| !r.is_empty())
        .map(|rem| format!("{}:{}", creds.ufrag, rem));
    StunIntegrityParams::ShortTerm {
        expected_username,
        local_ufrag_prefix: Some(creds.ufrag.clone()),
        password: creds.pwd.as_bytes().to_vec(),
    }
}
