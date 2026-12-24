//! Graceful EOF waits for media handoff before sealing admission, then
//! waits for reliable stream completion. Only transport progress renews idle.
use std::time::{Duration, Instant};

use client_utils::tap::WireTap;
use moq_adapter::egress::MoqStandardTrackKind;
use moq_proto::connection_driver::StreamProgress;

use super::{
    MoqClientEngine, MoqClientResult, MoqPublishMode, MoqSessionMode, Namespace, PublishTrackState,
    Publisher,
};

pub(crate) struct PublishDrain {
    last_change: Instant,
    progress: StreamProgress,
}

impl PublishDrain {
    pub(crate) fn new(now: Instant, progress: StreamProgress) -> Self {
        Self {
            last_change: now,
            progress,
        }
    }

    pub(crate) fn deadline(
        &mut self,
        now: Instant,
        progress: StreamProgress,
        idle: Duration,
    ) -> MoqClientResult<Instant> {
        // All three counters belong exclusively to this client's subgroup streams.
        if progress != self.progress {
            self.progress = progress;
            self.last_change = now;
        }
        self.last_change
            .checked_add(idle)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("idle").into())
    }
}

pub(super) struct Drain {
    progress: PublishDrain,
    phase: Phase,
}

enum Phase {
    Handoff(Option<Instant>),
    AwaitingAcks,
}

impl Publisher {
    pub(super) fn sealed(&self) -> bool {
        matches!(
            self.drain,
            Some(Drain {
                phase: Phase::AwaitingAcks,
                ..
            })
        )
    }

    pub(in crate::engine) fn handoff_deadline(&self) -> Option<Instant> {
        match &self.drain.as_ref()?.phase {
            Phase::Handoff(until) if self.failure.is_none() => *until,
            _ => None,
        }
    }

    fn ready_to_finish(
        &mut self,
        publish_mode: MoqPublishMode,
        has_pending_subgroups: bool,
        now: Instant,
        handoff_window: Duration,
    ) -> bool {
        if self.failure.is_some()
            || self.drain.is_none()
            || self.sealed()
            || !self.queued.is_empty()
        {
            return false;
        }
        if publish_mode == MoqPublishMode::PublishTracks {
            return self.produced.iter().all(|tk| {
                matches!(
                    self.tracks.get(tk),
                    Some(PublishTrackState::Accepted { .. })
                )
            });
        }
        if !matches!(self.namespace, Namespace::Accepted) {
            return false;
        }
        let mut produced = 0;
        let mut submitted = 0;
        for &kind in &self.produced {
            if kind != MoqStandardTrackKind::Catalog {
                produced += 1;
                submitted += usize::from(self.submitted_tail(kind));
            }
        }
        if produced == 0 {
            return self.produced.is_empty() || self.submitted_tail(MoqStandardTrackKind::Catalog);
        }
        if submitted == produced {
            return true;
        }
        // There is no "last SUBSCRIBE" signal. An ACK for only the first
        // track does not settle the peer's other choices. Arm exactly once
        // after actual media has drained, never on a catalog or control ACK.
        if submitted == 0 || has_pending_subgroups {
            return false;
        }
        let Some(Drain {
            phase: Phase::Handoff(until),
            ..
        }) = &mut self.drain
        else {
            return false;
        };
        if until.is_none() {
            *until = now.checked_add(handoff_window);
        }
        until.is_some_and(|deadline| now >= deadline)
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    /// Request graceful push drain after the caller finishes feeding all media frames.
    pub fn begin_graceful_push_drain(&mut self, now: Instant) {
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.set_evict_stale_video_groups(false);
        }
        if self.publisher.drain.is_none() {
            self.publisher.drain = Some(Drain {
                progress: PublishDrain::new(now, self.driver.stream_progress()),
                phase: Phase::Handoff(None),
            });
            // A track may have been requested just after its final live group
            // closed. No later object will bootstrap that subscriber now.
            for i in 0..self.publisher.subscribers.len() {
                let sub = self.publisher.subscribers[i];
                if !self.publisher.submitted.contains_key(&sub.track_alias) {
                    self.bootstrap_subscription(now, sub);
                }
            }
        }
        self.drive(now);
    }

    pub(crate) fn drain_deadline(
        &mut self,
        now: Instant,
        idle: Duration,
    ) -> MoqClientResult<Option<Instant>> {
        self.publisher
            .drain
            .as_mut()
            .map(|drain| {
                drain
                    .progress
                    .deadline(now, self.driver.stream_progress(), idle)
            })
            .transpose()
    }

    /// True only after publisher admission, media handoff and all reliable
    /// subgroup FINs have been acknowledged by the peer.
    pub fn is_push_drain_complete(&self) -> bool {
        self.close_reason.is_none()
            && self.protocol_failure.is_none()
            && self.publisher.failure.is_none()
            && self.publisher.sealed()
            && !self.driver.has_pending_subgroups()
    }

    pub(in crate::engine) fn check_and_advance_push_drain(&mut self, now: Instant) -> bool {
        if !self.setup_completed {
            return false;
        }

        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return false;
        };

        let mut flushed_open_fins = false;
        if publish_mode == MoqPublishMode::PublishNamespace
            && self.publisher.failure.is_none()
            && self.publisher.drain.is_some()
            && !self.publisher.sealed()
            && self.publisher.queued.is_empty()
            && matches!(self.publisher.namespace, Namespace::Accepted)
            && let Some(moqt) = self.driver.moqt_mut()
            && moqt.has_unfinished_subgroups()
        {
            moqt.finish_all_subgroups();
            flushed_open_fins = true;
        }

        let has_pending_subgroups = self.driver.has_pending_subgroups();
        if !self.publisher.ready_to_finish(
            publish_mode,
            has_pending_subgroups,
            now,
            self.driver.subscription_handoff_window(),
        ) {
            return flushed_open_fins;
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.finish_all_subgroups();
        }
        if let Some(drain) = &mut self.publisher.drain {
            drain.phase = Phase::AwaitingAcks;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_needs_confirmed_progress_not_retransmissions_or_control_acknowledgements() {
        let start = Instant::now();
        let idle = Duration::from_secs(2);
        let sample = |stream_bytes_written, released_bytes, finished_streams| StreamProgress {
            stream_bytes_written,
            released_bytes,
            finished_streams,
        };
        let mut drain = PublishDrain {
            last_change: start,
            progress: sample(1024, 1, 0),
        };
        for (t, progress, deadline) in [
            // No stream progress (e.g. only keep-alive PINGs ACKed & STREAM PTOs dropped)
            (1, sample(1024, 1, 0), 2),
            // Steady ACK of already-transmitted stream packet over slow link (even with 0 new writes)
            (1, sample(1024, 2, 0), 3),
            // Flow-control window opened and accepted more queued bytes into QUIC SendStream
            (2, sample(2048, 2, 0), 4),
            // One stream's FIN confirmed by peer
            (3, sample(2048, 2, 1), 5),
            // Further PINGs / retransmissions without stream ACKs do not extend deadline
            (4, sample(2048, 2, 1), 5),
            (5, sample(2048, 2, 1), 5),
        ] {
            assert_eq!(
                drain
                    .deadline(start + Duration::from_secs(t), progress, idle)
                    .unwrap(),
                start + Duration::from_secs(deadline)
            );
        }
        assert!(
            drain
                .deadline(start, sample(2048, 2, 1), Duration::MAX)
                .is_err()
        );
    }
}
