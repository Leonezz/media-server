//! Establishment, restart grace, consent, retransmission and TURN deadlines.
use std::time::Instant;

use stun_proto::tx_pool::StunTxTimeoutEvent;

use super::{
    IceAgent, IceEvent, IcePoll, IceState,
    checks::{FullTxTag, OUTBOUND_CONSENT_INTERVAL},
};
use crate::ice::checklist::PairState;

impl IceAgent {
    /// Earliest timer deadline across establishment guard, RFC 7675 consent expiry,
    /// ICE Restart grace window, Full-ICE `Ta` pacer, STUN RTOs, and TURN client timers.
    pub fn next_timeout(&self) -> Option<Instant> {
        if matches!(self.state, IceState::Failed | IceState::Disconnected) {
            return None;
        }
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(earliest.map_or(t, |cur| cur.min(t)));
        };

        if self.selected_pair.is_none() {
            if let Some(deadline) = self.establish_deadline {
                consider(deadline);
            }
        } else if let Some(last_consent) = self.last_consent_at
            && let Some(deadline) = last_consent.checked_add(self.consent_timeout)
        {
            consider(deadline);
        }

        if let Some((_, Some(grace_until))) = self.prev_local_creds {
            consider(grace_until);
        }

        if let Some(ref full) = self.full {
            if let Some(ta) = full.next_ta_at {
                consider(ta);
            }
            if let Some(cp) = full.next_consent_probe_at {
                consider(cp);
            }
            if let Some(tx_t) = full.tx_pool.next_timeout() {
                consider(tx_t);
            }
            if let Some(deadline) = full.next_turn_timeout() {
                consider(deadline);
            }
        }

        earliest
    }

    /// Advance all Sans-I/O timers to `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> IcePoll {
        let mut poll = IcePoll::default();
        if matches!(self.state, IceState::Failed | IceState::Disconnected) {
            return poll;
        }

        if let Some((_, Some(grace_until))) = self.prev_local_creds
            && now >= grace_until
            && let Some((old, _)) = self.prev_local_creds.take()
        {
            poll.events.push(IceEvent::PreviousUfragRetired(old.ufrag));
        }

        if self.selected_pair.is_none() {
            if self.establish_deadline.is_some_and(|dl| now >= dl) {
                self.state = IceState::Failed;
                poll.events.push(IceEvent::StateChanged(IceState::Failed));
                poll.events.push(IceEvent::EstablishTimedOut);
                return poll;
            }
        } else if let Some(last_consent) = self.last_consent_at
            && now.saturating_duration_since(last_consent) >= self.consent_timeout
        {
            self.state = IceState::Disconnected;
            self.selected_pair = None;
            poll.events
                .push(IceEvent::StateChanged(IceState::Disconnected));
            poll.events.push(IceEvent::ConsentExpired);
            return poll;
        }

        let mut retransmits_to_send = Vec::new();
        let mut should_send_consent = false;

        if let Some(ref mut full) = self.full {
            for ev in full.tx_pool.handle_timeout(now) {
                match ev {
                    StunTxTimeoutEvent::Retransmit(transmit) => {
                        if let Some(tag) = full.tx_pool.get_tag(&transmit.tx_id) {
                            retransmits_to_send.push((
                                tag.transport_id(),
                                transmit.dst,
                                transmit.bytes,
                            ));
                        }
                    }
                    StunTxTimeoutEvent::TimedOut {
                        tag: FullTxTag::ConnectivityCheck { pair_id, .. },
                        ..
                    } => {
                        if let Some(pair) = full.checklist.pair_mut(pair_id) {
                            pair.state = PairState::Failed;
                        }
                    }
                    StunTxTimeoutEvent::TimedOut { .. } => {}
                }
            }

            full.poll_turn_timers(now, &mut poll);

            if let Some(cp_at) = full.next_consent_probe_at
                && now >= cp_at
            {
                if self.selected_pair.is_some() {
                    should_send_consent = true;
                    full.next_consent_probe_at = now.checked_add(OUTBOUND_CONSENT_INTERVAL);
                } else {
                    full.next_consent_probe_at = None;
                }
            }
        }

        for (tid, dst, raw) in retransmits_to_send {
            self.emit_stun(now, tid, dst, raw, &mut poll);
        }

        if should_send_consent {
            self.send_consent_probe(now, &mut poll);
        }

        self.drive_ta_step(now, &mut poll);

        poll
    }
}
