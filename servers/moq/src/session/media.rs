//! Media-only handoff, replay and grant lifetimes. The transport loop
//! can also drive opaque object sessions without allocating media resources.
use super::*;
use crate::engine::moqt_engine::MoqtSessionEngine;

pub(super) struct MediaSession {
    pub(super) bindings: SessionBindings,
    pub(super) admissions: binding::Admissions,
    drain_until: Option<time::Instant>,
    handoff_until: Option<time::Instant>,
}

impl MediaSession {
    pub(super) fn new(bindings: SessionBindings) -> Self {
        Self {
            bindings,
            admissions: binding::Admissions::default(),
            drain_until: None,
            handoff_until: None,
        }
    }

    pub(super) async fn prepare(
        &mut self,
        driver: &QuicMoqConnectionDriver,
        next_deadline: &mut Option<Instant>,
    ) -> ControlFlow<&'static str, Option<time::Instant>> {
        if self.admissions.is_idle() {
            self.bindings.retire_finished_publication();
        }
        let expiry = self.bindings.expires_at();
        if expiry.is_some_and(|deadline| time::Instant::now() >= deadline) {
            return Break("grant_expired");
        }
        if self.bindings.is_egress_draining() && self.drain_until.is_none() {
            self.drain_until = Some(time::Instant::now() + SUBSCRIPTION_DRAIN_TIMEOUT);
        }
        if let Some(deadline) = self.drain_until {
            let now = time::Instant::now();
            *next_deadline =
                Some(next_deadline.map_or(deadline.into_std(), |dl| dl.min(deadline.into_std())));
            // Active child streams have their own lifetimes and can keep
            // the connection's delivery queue nonempty indefinitely.
            if self.admissions.is_idle()
                && (!driver.has_pending_delivery()
                    || self.bindings.derived_readers().next().is_some())
            {
                // A catalog ACK can precede the track requests it enabled.
                // Give the peer one bounded opportunity to claim the
                // remaining tracks. Repeated requests cannot restart it.
                let until = *self.handoff_until.get_or_insert_with(|| {
                    now.checked_add(driver.subscription_handoff_window())
                        .unwrap_or(deadline)
                        .min(deadline)
                });
                if now >= until
                    || !self
                        .bindings
                        .egress()
                        .is_some_and(Egress::has_unclaimed_media)
                {
                    if self.bindings.keep_discovering().await {
                        self.drain_until = None;
                        self.handoff_until = None;
                        *next_deadline = Some(Instant::now());
                        return Continue(self.bindings.expires_at());
                    }
                    return Break("upstream_ended");
                }
                *next_deadline =
                    Some(next_deadline.map_or(until.into_std(), |dl| dl.min(until.into_std())));
            }
            if now >= deadline {
                tracing::warn!(
                    operation = "moq.drain",
                    code = "moq.drain_timeout",
                    session = %self.bindings.session_id,
                    timeout_ms = SUBSCRIPTION_DRAIN_TIMEOUT.as_millis() as u64,
                    "MoQ final delivery was not acknowledged"
                );
                return Break("upstream_failed");
            }
        }

        *next_deadline = (*next_deadline)
            .into_iter()
            .chain(self.bindings.next_ingest_expiry())
            .min();
        Continue(expiry)
    }

    pub(super) async fn progress(
        &mut self,
        moqt: Option<&mut MoqtSessionEngine>,
    ) -> ControlFlow<&'static str> {
        let (mut ingest, egress, discovery) = self.bindings.drivers();
        tokio::select! {
            change = discovery.next() => {
                if let Some(moqt) = moqt {
                    self.bindings.on_discovery(moqt, change);
                }
            }
            result = self.admissions.next() => {
                if let Some(moqt) = moqt {
                    self.admissions.complete(&mut self.bindings, moqt, Instant::now(), result);
                }
            }
            () = egress_ready(egress), if self.drain_until.is_none() => {
                if let Some(moqt) = moqt {
                    self.bindings.dispatch_pending(moqt);
                }
            }
            maybe_ctrl = recv_ingest_control(ingest.as_deref_mut()) => {
                match maybe_ctrl {
                    Some(StreamControl::RequestKeyFrame) => {
                        if let (Some(ingest), Some(moqt)) = (ingest, moqt) {
                            ingest.request_keyframe(moqt);
                        }
                    }
                    Some(_) => {}
                    None => return Break("publication_ended"),
                }
            }
        }
        Continue(())
    }

    pub(super) async fn close(mut self) {
        self.admissions.tasks.abort_all();
        while let Some(result) = self.admissions.tasks.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("moq.admission", &error);
            }
        }
        self.bindings.close().await;
    }
}

async fn egress_ready(egress: Option<&mut Egress>) {
    match egress {
        Some(eg) => eg.timeline.ready().await,
        None => std::future::pending().await,
    }
}

async fn recv_ingest_control(ingest: Option<&mut Ingest>) -> Option<StreamControl> {
    match ingest {
        Some(ing) => ing.publication.recv_control().await,
        None => std::future::pending().await,
    }
}
