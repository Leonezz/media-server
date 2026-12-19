//! Publishing accepts at most one bounded media batch per driver turn.
use client_utils::{sink::ClientControl, tap::WireTap};
use media_core::MediaFrame;
use tokio::sync::mpsc;

use super::{Session, clock_now, sleep_until_optional};
use crate::{
    client::{MoqSessionReport, control},
    engine::{MoqClientEngineEvent, PublishDrain},
    errors::{MoqClientError, MoqClientResult, TimeoutStage},
};

impl<T: WireTap> Session<'_, T> {
    pub(in crate::client) async fn publish(
        &mut self,
        frame_rx: mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<mpsc::Receiver<ClientControl>>,
        keyframe_req_tx: Option<mpsc::UnboundedSender<()>>,
    ) -> MoqClientResult<MoqSessionReport> {
        let mut active_frame_rx = Some(frame_rx);
        let mut blocked_state = None;
        let mut frames_published = 0u64;
        let cancel = &self.config.session.cancellation;
        loop {
            self.flush().await?;

            for ev in self.engine.poll_events() {
                match ev {
                    MoqClientEngineEvent::KeyframeRequested => {
                        if let Some(tx) = &keyframe_req_tx {
                            let _ = tx.send(());
                        }
                    }
                    MoqClientEngineEvent::RequestRejected { code, .. } => {
                        return Err(MoqClientError::RequestRejected { code });
                    }
                    MoqClientEngineEvent::ProtocolError(error) => {
                        return Err(MoqClientError::Proto(error));
                    }
                    MoqClientEngineEvent::PublishFailed(error) => {
                        return Err(error.into());
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        return Err(MoqClientError::ConnectionClosed(reason));
                    }
                    MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::VideoTrack { .. }
                    | MoqClientEngineEvent::MediaInterrupted { .. }
                    | MoqClientEngineEvent::ObjectRejected { .. }
                    | MoqClientEngineEvent::Frame(_)
                    | MoqClientEngineEvent::FetchCompleted(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::Goaway { .. } => {}
                }
            }

            self.engine.drive(clock_now());
            let mut next_deadline = self.flush().await?;
            let now = clock_now();
            if self.engine.is_setup_completed() {
                if let Some(neg_deadline) = self
                    .engine
                    .publish_negotiation_deadline(self.config.setup_timeout)?
                {
                    if now >= neg_deadline {
                        return Err(MoqClientError::Timeout(TimeoutStage::PublishAcceptance));
                    }
                    next_deadline =
                        Some(next_deadline.map_or(neg_deadline, |d| d.min(neg_deadline)));
                }
                if let Some(deadline) = self.engine.drain_deadline(now, self.config.idle_timeout)? {
                    if self.engine.is_push_drain_complete() {
                        return Ok(MoqSessionReport {
                            frames_delivered: 0,
                            frames_published,
                            bytes_received: self.bytes_received,
                            bytes_sent: self.bytes_sent,
                        });
                    }
                    if now >= deadline {
                        return Err(MoqClientError::Timeout(TimeoutStage::PublishDrain));
                    }
                    next_deadline = Some(next_deadline.map_or(deadline, |d| d.min(deadline)));
                } else if !self.engine.can_accept_push_frame() {
                    let progress = self.engine.stream_progress();
                    let stall_dl = blocked_state
                        .get_or_insert_with(|| PublishDrain::new(now, progress))
                        .deadline(now, progress, self.config.idle_timeout)?;
                    if now >= stall_dl {
                        return Err(MoqClientError::Timeout(TimeoutStage::PublishDrain));
                    }
                    next_deadline = Some(next_deadline.map_or(stall_dl, |d| d.min(stall_dl)));
                } else {
                    blocked_state = None;
                }
            }

            let can_feed = self.engine.is_setup_completed() && self.engine.can_accept_push_frame();
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }

                ctrl = control::receive(&mut control_rx) => {
                    match ctrl {
                        Some(ClientControl::Stop) => {
                            return Ok(MoqSessionReport {
                                frames_delivered: 0,
                                frames_published,
                                bytes_received: self.bytes_received,
                                bytes_sent: self.bytes_sent,
                            });
                        }
                        Some(ClientControl::RequestKeyFrame | ClientControl::SelectLayer(_)) => {}
                        None => {
                            control_rx = None;
                        }
                    }
                }

                result = self.receive() => result?,

                maybe_frame = control::receive(&mut active_frame_rx), if can_feed => {
                    match maybe_frame {
                        Some(frame) => {
                            let now = clock_now();
                            self.engine.push_frame(now, &frame)?;
                            frames_published = frames_published.saturating_add(1);
                            if let Some(rx) = &mut active_frame_rx {
                                for _ in 0..31 {
                                    if !self.engine.can_accept_push_frame() {
                                        break;
                                    }
                                    match rx.try_recv() {
                                        Ok(next_f) => {
                                            self.engine.push_frame(now, &next_f)?;
                                            frames_published = frames_published.saturating_add(1);
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                        None => {
                            active_frame_rx = None;
                            let now = clock_now();
                            self.engine.begin_graceful_push_drain(now);
                        }
                    }
                }

                () = sleep_until_optional(next_deadline) => {
                    self.handle_timeout()?;
                }
            }
        }
    }
}
