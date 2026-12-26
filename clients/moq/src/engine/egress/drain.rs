//! Graceful EOF waits for media handoff before sealing admission, then
//! waits for reliable stream completion. Only transport progress renews idle.
use std::time::{Duration, Instant};

use client_utils::tap::WireTap;
use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{primitives::RequestId, transport::error_codes::PublishDoneCode};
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
        // Only confirmed delivery progress extends the idle deadline.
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

    fn active_requests(&self) -> impl Iterator<Item = RequestId> + '_ {
        let published = self.tracks.values().filter_map(|state| match state {
            PublishTrackState::Accepted { subscription } => Some(subscription.request_id),
            PublishTrackState::PendingAccept { .. } | PublishTrackState::Ended => None,
        });
        self.subscribers
            .iter()
            .map(|sub| sub.request_id)
            .chain(published)
    }

    fn settled_tail(&self, kind: MoqStandardTrackKind) -> bool {
        if self.submitted_tail(kind) {
            return true;
        }
        // An admitted subscriber can intentionally select no more objects.
        // A paused or future-only subscription still needs a PUBLISH_DONE.
        let Some(tail) = self.packager.largest_location(kind) else {
            return false;
        };
        let mut selected = self
            .subscribers
            .iter()
            .filter(|sub| sub.track_kind == kind)
            .peekable();
        selected.peek().is_some() && selected.all(|sub| !sub.permits(tail))
    }

    fn ready_to_finish(
        &mut self,
        publish_mode: MoqPublishMode,
        has_pending_delivery: bool,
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
                    Some(PublishTrackState::Accepted { .. } | PublishTrackState::Ended)
                )
            });
        }
        if !matches!(self.namespace, Namespace::Accepted) {
            return false;
        }
        let mut produced = 0;
        let mut settled = 0;
        for &kind in &self.produced {
            if kind != MoqStandardTrackKind::Catalog {
                produced += 1;
                settled += usize::from(self.settled_tail(kind));
            }
        }
        if produced == 0 {
            return self.produced.is_empty() || self.settled_tail(MoqStandardTrackKind::Catalog);
        }
        if settled == produced {
            return true;
        }
        // There is no "last SUBSCRIBE" signal. An ACK for only the first
        // track does not settle the peer's other choices. Arm exactly once
        // after a media selection settles, never on a catalog or control ACK.
        if settled == 0 || has_pending_delivery {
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
    /// subgroup, FETCH, fill and PUBLISH_DONE FINs have been acknowledged by the peer.
    pub fn is_push_drain_complete(&self) -> bool {
        self.close_reason.is_none()
            && self.protocol_failure.is_none()
            && self.publisher.failure.is_none()
            && self.publisher.sealed()
            && !self.driver.has_pending_delivery()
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

        let has_pending_delivery = self.driver.has_pending_delivery();
        if !self.publisher.ready_to_finish(
            publish_mode,
            has_pending_delivery,
            now,
            self.driver.subscription_handoff_window(),
        ) {
            return flushed_open_fins;
        }

        let Some(moqt) = self.driver.moqt_mut() else {
            return flushed_open_fins;
        };
        // PUBLISH_DONE is terminal. A pipelined update behind the current
        // response still owns a reply on this same bidirectional stream.
        if self
            .publisher
            .active_requests()
            .any(|id| moqt.has_pending_update(id))
        {
            return flushed_open_fins;
        }
        moqt.finish_all_subgroups();
        for id in self.publisher.active_requests() {
            moqt.finish_subscription(id, PublishDoneCode::TrackEnded);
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
