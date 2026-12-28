//! Serialize HTTP changes to the same resource without suspending media I/O.
use std::{collections::VecDeque, future::pending};

use client_utils::{http::HttpClientBackend, sink::ClientControl, tap::WireTap};
use tokio::{sync::mpsc, time};
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use super::{
    WebRtcClient, WebRtcControl,
    signaling::{Resource, build_trickle_sdpfrag},
    transport::Transport,
};
use crate::{
    engine::WebRtcClientEngine,
    errors::{WebRtcClientError, WebRtcClientResult, WebRtcTimeout},
};

const MAX_QUEUED_CONTROLS: usize = 32;

/// Retain feedback during negotiation. Explicit Stop interrupts setup even
/// while a peer holds the SDP body open. Closing feedback leaves media running.
pub(super) struct Inbox<C> {
    receiver: Option<mpsc::Receiver<C>>,
    early: VecDeque<WebRtcControl>,
}

impl<C: Into<WebRtcControl> + Send> Inbox<C> {
    pub(super) fn new(receiver: Option<mpsc::Receiver<C>>) -> Self {
        Self {
            receiver,
            early: VecDeque::new(),
        }
    }

    async fn receive(&mut self) -> WebRtcControl {
        let Some(rx) = self.receiver.as_mut() else {
            return pending().await;
        };
        match rx.recv().await {
            Some(control) => control.into(),
            None => {
                self.receiver = None;
                pending().await
            }
        }
    }

    pub(super) async fn next(&mut self) -> WebRtcControl {
        match self.early.pop_front() {
            Some(command) => command,
            None => self.receive().await,
        }
    }

    pub(super) async fn during_setup<V>(
        &mut self,
        deadline: time::Instant,
        operation: impl Future<Output = WebRtcClientResult<V>>,
    ) -> WebRtcClientResult<Option<V>> {
        self.until_stop(async {
            time::timeout_at(deadline, operation)
                .await
                .map_err(|_| WebRtcClientError::Timeout(WebRtcTimeout::Signaling))?
        })
        .await
    }

    /// Codec probing has its own bounded time and byte budgets. Preserve
    /// restart and feedback commands in the same inbox throughout setup.
    pub(super) async fn until_stop<V>(
        &mut self,
        operation: impl Future<Output = WebRtcClientResult<V>>,
    ) -> WebRtcClientResult<Option<V>> {
        tokio::pin!(operation);
        loop {
            tokio::select! {
                biased;
                // Register any Location already available before observing Stop.
                result = &mut operation => return result.map(Some),
                command = self.receive() => {
                    if command == WebRtcControl::Client(ClientControl::Stop) {
                        return Ok(None);
                    }
                    enqueue(&mut self.early, command)?;
                }
            }
        }
    }
}

fn enqueue<T>(queue: &mut VecDeque<T>, item: T) -> WebRtcClientResult<()> {
    if queue.len() == MAX_QUEUED_CONTROLS {
        return Err(WebRtcClientError::Protocol(
            "session control queue full".into(),
        ));
    }
    queue.push_back(item);
    Ok(())
}

enum Change {
    Layer(Option<String>),
    Restart { rebind: bool },
}

#[derive(Default)]
pub(super) struct ControlQueue {
    changes: VecDeque<Change>,
    candidates: Vec<Candidate>,
}

impl ControlQueue {
    pub(super) fn is_empty(&self) -> bool {
        self.candidates.is_empty() && self.changes.is_empty()
    }

    pub(super) fn trickle(&mut self, candidate: Candidate) {
        if !self.candidates.contains(&candidate) {
            self.candidates.push(candidate);
        }
    }

    pub(super) fn select_layer(&mut self, rid: Option<String>) -> WebRtcClientResult<()> {
        enqueue(&mut self.changes, Change::Layer(rid))
    }

    pub(super) fn restart(&mut self, rebind: bool) -> WebRtcClientResult<()> {
        enqueue(&mut self.changes, Change::Restart { rebind })
    }

    pub(super) fn take_next(
        &mut self,
        transport: &mut Transport,
        engine: &mut WebRtcClientEngine<impl WireTap>,
    ) -> WebRtcClientResult<Option<Request>> {
        // Flush candidates under the credentials that gathered them, before a
        // queued restart can rotate the local ufrag or replace its UDP sockets.
        if !self.candidates.is_empty() {
            let candidates = std::mem::take(&mut self.candidates);
            return Ok(Some(Request::Trickle(build_trickle_sdpfrag(
                engine, candidates,
            ))));
        }
        let Some(change) = self.changes.pop_front() else {
            return Ok(None);
        };
        Ok(Some(match change {
            Change::Layer(rid) => Request::Layer(rid),
            Change::Restart { rebind } => {
                let frag = if rebind {
                    transport.rebind(engine)?
                } else {
                    engine.prepare_ice_restart(time::Instant::now().into_std(), None)
                };
                Request::Restart(frag.to_sdpfrag_string())
            }
        }))
    }
}

pub(super) enum Request {
    Layer(Option<String>),
    Restart(String),
    Trickle(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LayerCommand {
    Fixed,
    Auto,
}

pub(super) enum Response {
    Layer(Option<LayerCommand>),
    Restart(String),
    NoChange,
}

impl Request {
    pub(super) async fn execute<B: HttpClientBackend, T: WireTap>(
        request: Option<Self>,
        client: &WebRtcClient<B, T>,
        resource: &mut Resource<B, T>,
    ) -> WebRtcClientResult<Response> {
        let timeout = client.config.http.connect_timeout;
        match request {
            Some(Self::Layer(rid)) => {
                return time::timeout(timeout, client.select_whep_layer(resource, rid.as_deref()))
                    .await
                    .ctx(WebRtcTimeout::LayerSelection, |_| {
                        frame!("whep.select_layer", timeout_ms = timeout.as_millis() as u64)
                            .with_reason(reason!("client.timeout", phase = "layer_selection"))
                    })?
                    .map(Response::Layer);
            }
            Some(Self::Restart(body)) => {
                return time::timeout(timeout, client.exchange_ice_restart_http(resource, body))
                    .await
                    .ctx(WebRtcTimeout::IceRestart, |_| {
                        frame!(
                            "webrtc.ice_restart",
                            timeout_ms = timeout.as_millis() as u64
                        )
                        .with_reason(reason!("client.timeout", phase = "ice_restart"))
                    })?
                    .map(Response::Restart);
            }
            Some(Self::Trickle(body)) => {
                // Trickle updates can fail independently of a working pair.
                match time::timeout(timeout, client.send_trickle_sdpfrag(resource, &body)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => log_failure!(
                        DEBUG,
                        "webrtc.trickle",
                        &error,
                        error.diagnostic_or("webrtc.trickle"),
                        "ICE PATCH failed, continuing session"
                    ),
                    Err(error) => log_failure!(
                        DEBUG,
                        "webrtc.trickle",
                        &error,
                        reason!("client.timeout"),
                        "ICE PATCH timed out, continuing session"
                    ),
                }
            }
            None => {}
        }
        Ok(Response::NoChange)
    }
}
