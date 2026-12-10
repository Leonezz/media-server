//! RFC 8445 §6.1.2 Full-ICE Candidate Checklist, Pair Priority, Pruning, and Triggered Queue.

use std::{collections::VecDeque, net::SocketAddr};

use serde::{Deserialize, Serialize};
use stun_formats::header::TransactionId;
use webrtc_formats::sdp_extension::rfc8445::{Candidate, CandidateTcpType, CandidateType};

use crate::transport::TransportId;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairState {
    #[default]
    Waiting,
    InProgress,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone)]
pub struct LocalIceCandidate {
    pub candidate: Candidate,
    pub transport_id: TransportId,
    /// Base socket address used for redundant pair pruning per RFC 8445 §6.1.2.4 (`host` for `srflx`).
    pub base_addr: SocketAddr,
    /// Optional point-to-point remote socket address (used for active RFC 6544 TCP streams).
    pub pinned_remote_addr: Option<SocketAddr>,
}

#[derive(Debug, Clone)]
pub struct CandidatePair {
    pub id: u64,
    pub local_idx: usize,
    pub local_transport: TransportId,
    pub local_base_addr: SocketAddr,
    pub local_addr: SocketAddr,
    pub local_type: CandidateType,
    pub local_priority: u32,
    pub remote_addr: SocketAddr,
    pub remote_type: CandidateType,
    pub remote_priority: u32,
    pub priority: u64,
    pub state: PairState,
    pub nominated: bool,
    pub nomination_in_flight: Option<TransactionId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChecklistPairSummary {
    pub local: String,
    pub remote: String,
    pub local_type: String,
    pub remote_type: String,
    pub state: PairState,
    pub nominated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChecklistSnapshot {
    pub waiting: usize,
    pub in_progress: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub pairs: Vec<ChecklistPairSummary>,
}

/// Compute RFC 8445 §6.1.2.3 candidate pair priority:
/// `pair_priority = 2^32 * MIN(G, D) + 2 * MAX(G, D) + (G > D ? 1 : 0)`
#[inline]
pub fn compute_pair_priority(controlling_prio: u32, controlled_prio: u32) -> u64 {
    let g = controlling_prio as u64;
    let d = controlled_prio as u64;
    let min_gd = g.min(d);
    let max_gd = g.max(d);
    let tie = if g > d { 1u64 } else { 0u64 };
    (min_gd << 32) + (max_gd << 1) + tie
}

#[derive(Debug, Default)]
pub struct Checklist {
    next_pair_id: u64,
    pairs: Vec<CandidatePair>,
    triggered_queue: VecDeque<u64>,
}

impl Checklist {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.pairs.clear();
        self.triggered_queue.clear();
    }

    pub fn pairs(&self) -> &[CandidatePair] {
        &self.pairs
    }

    pub fn pair_mut(&mut self, id: u64) -> Option<&mut CandidatePair> {
        self.pairs.iter_mut().find(|p| p.id == id)
    }

    pub fn find_pair_id(&self, transport_id: TransportId, remote_addr: SocketAddr) -> Option<u64> {
        self.pairs
            .iter()
            .find(|p| p.local_transport == transport_id && p.remote_addr == remote_addr)
            .map(|p| p.id)
    }

    /// Insert or match a candidate pair `(local, remote)` with RFC 8445 §6.1.2.4 redundant base pruning
    /// and RFC 6544 §6.2 active-to-passive TCP pairing.
    pub fn upsert_pair(
        &mut self,
        local_idx: usize,
        local: &LocalIceCandidate,
        remote: &Candidate,
        is_controlling: bool,
    ) -> Option<u64> {
        let udp_match = local.candidate.is_udp() && remote.is_udp();
        let tcp_active_to_passive = local.candidate.is_tcp()
            && local.candidate.tcp_type() == Some(CandidateTcpType::Active)
            && remote.is_tcp()
            && remote.tcp_type() == Some(CandidateTcpType::Passive);
        if !udp_match && !tcp_active_to_passive {
            return None;
        }
        let local_addr = local.candidate.socket_addr()?;
        let remote_addr = remote.socket_addr()?;
        if local_addr.is_ipv4() != remote_addr.is_ipv4() {
            return None;
        }
        if let Some(pinned) = local.pinned_remote_addr
            && pinned != remote_addr
        {
            return None;
        }

        // RFC 8445 §6.1.2.4: prune redundant pair sharing identical `(local_base_addr, local_transport, remote_addr)`
        if let Some(existing) = self.pairs.iter_mut().find(|p| {
            p.local_transport == local.transport_id
                && p.local_base_addr == local.base_addr
                && p.remote_addr == remote_addr
        }) {
            return Some(existing.id);
        }

        let (g, d) = if is_controlling {
            (local.candidate.priority, remote.priority)
        } else {
            (remote.priority, local.candidate.priority)
        };
        let prio = compute_pair_priority(g, d);
        let id = self.next_pair_id;
        self.next_pair_id += 1;

        self.pairs.push(CandidatePair {
            id,
            local_idx,
            local_transport: local.transport_id,
            local_base_addr: local.base_addr,
            local_addr,
            local_type: local.candidate.candidate_type.clone(),
            local_priority: local.candidate.priority,
            remote_addr,
            remote_type: remote.candidate_type.clone(),
            remote_priority: remote.priority,
            priority: prio,
            state: PairState::Waiting,
            nominated: false,
            nomination_in_flight: None,
        });
        self.sort_by_priority();
        Some(id)
    }

    pub fn recompute_priorities(&mut self, is_controlling: bool) {
        for p in &mut self.pairs {
            let (g, d) = if is_controlling {
                (p.local_priority, p.remote_priority)
            } else {
                (p.remote_priority, p.local_priority)
            };
            p.priority = compute_pair_priority(g, d);
        }
        self.sort_by_priority();
    }

    fn sort_by_priority(&mut self) {
        self.pairs.sort_by_key(|a| std::cmp::Reverse(a.priority));
    }

    /// Enqueue a high-priority Triggered Check (RFC 8445 §6.1.4.1).
    pub fn push_triggered(&mut self, pair_id: u64) {
        if !self.triggered_queue.contains(&pair_id) {
            self.triggered_queue.push_back(pair_id);
        }
    }

    /// Pop next pair to check on a `Ta` timer tick (Triggered Check first, else highest-priority `Waiting`).
    pub fn pop_next_check(&mut self) -> Option<&mut CandidatePair> {
        while let Some(trig_id) = self.triggered_queue.pop_front() {
            if let Some(pos) = self.pairs.iter().position(|p| {
                p.id == trig_id && matches!(p.state, PairState::Waiting | PairState::Failed)
            }) {
                return Some(&mut self.pairs[pos]);
            }
        }
        let pos = self
            .pairs
            .iter()
            .position(|p| p.state == PairState::Waiting)?;
        Some(&mut self.pairs[pos])
    }

    pub fn has_pending_checks(&self) -> bool {
        !self.triggered_queue.is_empty()
            || self
                .pairs
                .iter()
                .any(|p| matches!(p.state, PairState::Waiting | PairState::InProgress))
    }

    pub fn best_succeeded_pair(&self) -> Option<&CandidatePair> {
        self.pairs
            .iter()
            .filter(|p| p.state == PairState::Succeeded)
            .max_by_key(|p| (p.nominated, p.priority))
    }

    pub fn snapshot(&self) -> ChecklistSnapshot {
        let mut snap = ChecklistSnapshot::default();
        for p in &self.pairs {
            match p.state {
                PairState::Waiting => snap.waiting += 1,
                PairState::InProgress => snap.in_progress += 1,
                PairState::Succeeded => snap.succeeded += 1,
                PairState::Failed => snap.failed += 1,
            }
        }
        snap.pairs = self
            .pairs
            .iter()
            .take(8)
            .map(|p| ChecklistPairSummary {
                local: p.local_addr.to_string(),
                remote: p.remote_addr.to_string(),
                local_type: p.local_type.as_str().to_owned(),
                remote_type: p.remote_type.as_str().to_owned(),
                state: p.state,
                nominated: p.nominated,
            })
            .collect();
        snap
    }
}
