//! The shared WHIP/WHEP session loop. The media endpoint controls only media
//! input, output and keyframe callbacks. Both roles drive the same transport.
use std::{
    future::pending,
    sync::{Arc, Mutex},
    time::Instant,
};

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{HttpClient, HttpClientBackend, HttpClientConnection},
    rtp::new_rtp_negotiation,
    sink::{ClientControl, SequencedMediaFrame, settle_delivery},
    tap::{TapDir, WireTap},
};
use futures::FutureExt;
use media_core::MediaFrame;
use rtp_session::clock::ClockAnchor;
use tokio::{sync::mpsc, time};
use url::Url;
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use webrtc_proto::{
    cert::WebRtcCertificate,
    ice::{IceAgent, IceRole},
    negotiate::{
        ClientNegotiatedSession, OfferExtensions, SessionRole, WhepClientAnswerParams,
        WhepClientOfferParams, WhipClientOfferParams, apply_client_offer_answer,
        build_whep_client_offer_with_extensions, build_whip_client_offer_with_extensions,
        negotiate_whep_server_offer_as_client,
    },
    peer::CloseReason,
};
use webrtc_transport::WriteError;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, reason};

use super::{
    WebRtcClient, WebRtcControl, WebRtcSessionReport, WhepLayerProgress, WhepSignalingMode,
    WhipPublishSpec,
    control::{ControlQueue, Inbox, LayerCommand, Request, Response},
    interfaces::Interfaces,
    signaling::{Created, MAX_SIGNALING_BODY_BYTES, Resource, decode_sdp},
    transport::Transport,
};
use crate::{
    engine::{WebRtcClientEngine, WebRtcClientEvent},
    errors::{WebRtcClientError, WebRtcClientResult, WebRtcTimeout},
};

pub(super) enum MediaAction {
    Frame(Box<MediaFrame>),
    End,
    Continue,
    RequestKeyFrame,
}

pub(super) trait Media: Send {
    fn spec(&self) -> Option<&WhipPublishSpec> {
        None
    }

    fn prefeed<T: WireTap>(
        &mut self,
        _engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        Ok(())
    }

    /// Feed a publisher or advance queued sink writes. The driver may drop
    /// this future on any I/O event, so the endpoint owns any pending write.
    fn drive_media(&mut self) -> impl Future<Output = WebRtcClientResult<MediaAction>> + Send;

    fn on_event(&mut self, event: WebRtcClientEvent) -> WebRtcClientResult<()>;
    fn on_media_established(&mut self, _session: &ClientNegotiatedSession) {}
    fn finish(
        &mut self,
        _prefix: std::collections::VecDeque<SequencedMediaFrame>,
    ) -> impl Future<Output = ClientUtilsResult<()>> + Send {
        std::future::ready(Ok(()))
    }
    fn settle_delivery(&mut self) -> ClientUtilsResult<()> {
        Ok(())
    }
    fn frames_delivered(&self) -> u64 {
        0
    }
    fn last_video_delivered(&self) -> Option<u64> {
        None
    }
}

#[derive(Default)]
struct LayerProgress {
    fixed: WhepLayerProgress,
    auto: WhepLayerProgress,
    waiting: Option<(LayerCommand, u64)>,
    fixed_observer: Option<tokio::sync::watch::Sender<WhepLayerProgress>>,
}

impl LayerProgress {
    fn progress(&mut self, command: LayerCommand) -> &mut WhepLayerProgress {
        match command {
            LayerCommand::Fixed => &mut self.fixed,
            LayerCommand::Auto => &mut self.auto,
        }
    }

    fn notify(&self, command: LayerCommand) {
        if command == LayerCommand::Fixed
            && let Some(tx) = &self.fixed_observer
        {
            tx.send_replace(self.fixed);
        }
    }

    fn start(&mut self, rid: Option<&str>) {
        let command = if rid.is_some() {
            LayerCommand::Fixed
        } else {
            LayerCommand::Auto
        };
        self.progress(command).started += 1;
        self.notify(command);
    }

    fn response(&mut self, command: Option<LayerCommand>, cursor: u64, delivered: Option<u64>) {
        self.settle(delivered);
        // Any new layer response supersedes an outstanding observation,
        // including a response that did not confirm the requested target.
        self.waiting = command.map(|command| (command, cursor));
        if let Some(command) = command {
            self.progress(command).confirmed += 1;
            self.notify(command);
        }
    }

    // Frames already buffered by RTP playout or the sink when the HTTP
    // exchange completed cannot establish post-confirmation video delivery.
    fn settle(&mut self, delivered: Option<u64>) {
        if let Some((command, cursor)) = self.waiting
            && delivered.is_some_and(|seq| seq >= cursor)
        {
            self.waiting = None;
            self.progress(command).video_delivered += 1;
            self.notify(command);
        }
    }
}

#[derive(Default)]
struct RestartProgress {
    applied: u64,
    renominated: u64,
    video_delivered: u64,
    waiting: Option<RestartWait>,
}

#[derive(Clone, Copy)]
enum RestartWait {
    Nomination,
    Video { cursor: u64 },
}

impl RestartProgress {
    fn response(&mut self) {
        self.applied += 1;
        self.waiting = Some(RestartWait::Nomination);
    }

    fn observe(&mut self, started: u64, nominated: bool, cursor: u64, delivered: Option<u64>) {
        // PATCHes are serialized and a rejected response ends the session.
        // Once the next restart begins, its events cannot complete the last one.
        if started != self.applied {
            self.waiting = None;
            return;
        }
        match self.waiting {
            Some(RestartWait::Nomination) if nominated => {
                self.renominated += 1;
                self.waiting = Some(RestartWait::Video { cursor });
            }
            Some(RestartWait::Video { cursor }) if delivered.is_some_and(|seq| seq >= cursor) => {
                self.video_delivered += 1;
                self.waiting = None;
            }
            _ => {}
        }
    }
}

enum DriveEnd {
    Complete,
    EngineClosed(Option<CloseReason>),
}

struct Session<T: WireTap, M, C> {
    transport: Transport,
    // Keep the WebRTC engine off async state-machine stacks in debug builds.
    engine: Box<WebRtcClientEngine<Arc<Mutex<T>>>>,
    controls: Inbox<C>,
    media: M,
    layers: LayerProgress,
    restarts: RestartProgress,
}

impl<B: HttpClientBackend, T: WireTap> WebRtcClient<B, T> {
    fn local_offer(
        &self,
        publish: Option<&WhipPublishSpec>,
        ice: &IceAgent,
        cert: &WebRtcCertificate,
        candidates: &[Candidate],
    ) -> WebRtcClientResult<Option<ClientNegotiatedSession>> {
        let extensions = OfferExtensions {
            datachannel: self.config.enable_datachannel,
            video_fec: self.config.enable_video_fec,
            audio_red: self.config.enable_audio_red,
            aac: match publish {
                Some(spec) => spec.aac.as_deref(),
                None => self.config.whep_aac.as_deref(),
            },
        };
        let (kind, offer) = if let Some(spec) = publish {
            (
                "whip-offer",
                build_whip_client_offer_with_extensions(
                    WhipClientOfferParams {
                        local_ufrag: ice.local_ufrag(),
                        local_pwd: ice.local_pwd(),
                        cert_fingerprint: &cert.sha256_fingerprint,
                        local_candidates: candidates,
                        stream_id: spec.stream_id.as_deref().unwrap_or("yams-whip-stream"),
                        video_codec: spec.video_codec,
                        video_fmtp: spec.video_fmtp.clone(),
                        enable_video_rtx: self.config.enable_video_rtx,
                        simulcast_layers: &spec.simulcast_layers,
                        audio_codec: spec.audio_codec,
                        enable_trickle: self.config.trickle_ice,
                    },
                    extensions,
                )?,
            )
        } else if self.config.whep_mode == WhepSignalingMode::ClientOffer {
            (
                "whep-offer",
                build_whep_client_offer_with_extensions(
                    WhepClientOfferParams {
                        local_ufrag: ice.local_ufrag(),
                        local_pwd: ice.local_pwd(),
                        cert_fingerprint: &cert.sha256_fingerprint,
                        local_candidates: candidates,
                        want_video: self.config.want_video,
                        want_audio: self.config.want_audio,
                        preferred_video_codec: self.config.preferred_video_codec,
                        enable_trickle: self.config.trickle_ice,
                    },
                    extensions,
                )?,
            )
        } else {
            return Ok(None);
        };
        self.emit_sdp_tap(kind, TapDir::Tx, &offer.local_sdp, None);
        Ok(Some(offer))
    }

    pub(super) fn prepare_signaling(
        &self,
        url: &str,
    ) -> WebRtcClientResult<(Url, Arc<HttpClient<B>>)> {
        let target = Url::parse(url)?;
        media_core::delivery::validate_duration(self.config.http.connect_timeout)
            .map_err(|_| ClientUtilsError::InvalidTimeout)?;
        media_core::delivery::validate_duration(self.config.ice_timeout)
            .map_err(|_| ClientUtilsError::InvalidTimeout)?;
        let http = Arc::new(HttpClient::<B>::new(self.config.http.clone(), &target)?);
        Ok((target, http))
    }

    pub(super) async fn run_session<M: Media, C: Into<WebRtcControl> + Send>(
        &self,
        url: &str,
        media: M,
        mut controls: Inbox<C>,
        fixed_observer: Option<tokio::sync::watch::Sender<WhepLayerProgress>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        let (target, http) = self.prepare_signaling(url)?;
        // OPTIONS, POST and answer processing share a signaling deadline.
        // Keep the resource owner outside this timeout so an incomplete
        // response body still results in exactly one bounded DELETE.
        let deadline = time::Instant::now()
            .checked_add(self.config.http.connect_timeout)
            .ok_or(ClientUtilsError::InvalidTimeout)?;
        let Some((interfaces, options_servers)) = self
            .config
            .session
            .until_cancelled(controls.during_setup(
                deadline,
                Box::pin(async {
                    let interfaces = Interfaces::resolve(&self.config, &target).await?;
                    let servers = self.discover_ice_servers(&http, &target).await?;
                    Ok((interfaces, servers))
                }),
            ))
            .await?
        else {
            return Ok(WebRtcSessionReport::default());
        };
        let cert = WebRtcCertificate::generate()?;
        let mut transport = Transport::bind(&self.config, interfaces)?;
        let ips = transport.active_ips()?;
        let ice_now = time::Instant::now();
        ice_now
            .checked_add(self.config.ice_timeout)
            .ok_or(ClientUtilsError::InvalidTimeout)?;
        let mut ice = self.build_initial_ice_agent(
            ice_now.into_std(),
            IceRole::Controlling,
            &ips,
            transport.sockets(),
        );
        let candidates = self.build_initial_sdp_candidates(&ips, transport.sockets());
        let offer = self.local_offer(media.spec(), &ice, &cert, &candidates)?;
        let Some(Created {
            mut resource,
            ice_servers,
            mut response,
        }) = self
            .config
            .session
            .until_cancelled(controls.during_setup(
                deadline,
                Box::pin(self.post_sdp_offer(
                    http,
                    &target,
                    offer.as_ref().map(|s| (s.role, s.local_sdp.as_str())),
                )),
            ))
            .await?
        else {
            return Ok(WebRtcSessionReport::default());
        };

        // All fallible work after POST shares one teardown path, including
        // response decoding, server-offer PATCH, transport setup and media I/O.
        let negotiation = async {
            let body = response.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
            drop(response);
            let (kind, rtp_negotiation) = match offer.as_ref().map(|offer| offer.role) {
                Some(SessionRole::WhipPublish) => ("whip-answer", None),
                Some(SessionRole::WhepPlay) => ("whep-answer", new_rtp_negotiation::<T>()),
                None => ("whep-server-offer", new_rtp_negotiation::<T>()),
            };
            let remote_sdp = decode_sdp(&body, kind, WebRtcClientError::InvalidRemoteSdp)?;
            self.emit_sdp_tap(kind, TapDir::Rx, remote_sdp, rtp_negotiation);
            let negotiated = if let Some(mut offer) = offer {
                apply_client_offer_answer(&mut offer, remote_sdp).ctx(
                    WebRtcClientError::InvalidRemoteSdp,
                    |e| {
                        frame!("webrtc.answer", kind, bytes = body.len())
                            .with_reason(e.diagnostic())
                    },
                )?;
                offer
            } else {
                let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
                    server_offer_sdp: remote_sdp,
                    local_ufrag: ice.local_ufrag(),
                    local_pwd: ice.local_pwd(),
                    cert_fingerprint: &cert.sha256_fingerprint,
                    local_candidates: &candidates,
                    want_video: self.config.want_video,
                    want_audio: self.config.want_audio,
                })
                .ctx(WebRtcClientError::InvalidRemoteSdp, |e| {
                    frame!("webrtc.server_offer", bytes = body.len()).with_reason(e.diagnostic())
                })?;
                ice.set_role(if answer.remote_ice_lite {
                    IceRole::Controlling
                } else {
                    IceRole::Controlled
                });
                self.emit_sdp_tap("whep-client-answer", TapDir::Tx, &answer.local_sdp, None);
                self.patch_sdp_answer(&resource, &answer.local_sdp).await?;
                answer
            };
            drop(body);
            if negotiated.video.is_none() && negotiated.audio.is_none() {
                return Err(WebRtcClientError::NoSupportedMediaTracks);
            }
            self.configure_ice_servers(&mut ice, options_servers, ice_servers)
                .await;
            let tunnels = if !ice.ice_servers().is_empty() {
                let pool = webrtc_transport::IceTunnelPool::connect_with_write_timeout(
                    ice.ice_servers(),
                    &self.config.http.tls,
                    self.config.write_timeout,
                )
                .await;
                if !pool.is_empty() {
                    pool.register_on(&mut ice);
                }
                pool
            } else {
                webrtc_transport::IceTunnelPool::empty()
            };
            // Transfer the engine in its session allocation. Returning it by
            // value reserves space for both the setup result and its binding
            // across the drive await, even when the driver itself is pinned.
            let engine = WebRtcClientEngine::with_negotiation(
                time::Instant::now().into_std(),
                ClockAnchor::now(),
                ice,
                cert,
                negotiated,
                self.config.mtu,
                (self.tap.clone(), rtp_negotiation),
            )?;
            Ok((Box::new(engine), tunnels))
        };
        let result = match self
            .config
            .session
            // Keep the SDP and ICE state out of the caller's stack while
            // the response body or server-offer PATCH is pending.
            .until_cancelled(controls.during_setup(deadline, Box::pin(negotiation)))
            .await
        {
            Ok(Some((mut engine, tunnels))) => {
                transport.set_tunnels(tunnels);
                transport.attach_udp(&mut engine);
                Box::pin(
                    Session {
                        transport,
                        engine,
                        controls,
                        media,
                        layers: LayerProgress {
                            fixed_observer,
                            ..Default::default()
                        },
                        restarts: RestartProgress::default(),
                    }
                    .drive(self, &mut resource),
                )
                .await
            }
            Ok(None) => Ok(WebRtcSessionReport::default()),
            Err(error) => Err(error),
        };
        // Dropping close still schedules the single bounded DELETE in Resource.
        tokio::select! {
            _ = self.config.session.cancellation.cancelled() => {}
            _ = resource.close() => {}
        }
        result
    }
}

impl<T: WireTap, M: Media, C: Into<WebRtcControl> + Send> Session<T, M, C> {
    fn observe_restart(&mut self) {
        if self.restarts.waiting.is_some() {
            self.restarts.observe(
                self.engine.ice().restart_count(),
                self.engine.ice().generation_nominated(),
                self.engine.frame_cursor(),
                self.media.last_video_delivered(),
            );
        }
    }

    async fn drive<B: HttpClientBackend>(
        mut self,
        client: &WebRtcClient<B, T>,
        resource: &mut Resource<B, T>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        let input = self.drive_transport(client, resource).await;
        self.finish(client, input).await?;
        self.layers.settle(self.media.last_video_delivered());
        self.observe_restart();
        Ok(WebRtcSessionReport {
            rtp_sync: self.engine.rtp_sync(),
            rtp_sequence_gaps: self.engine.rtp_sequence_gaps(),
            audio_rtp_gaps: self.engine.audio_rtp_gaps,
            video_rtp_gaps: self.engine.video_rtp_gaps,
            fixed_layer: self.layers.fixed,
            auto_layer: self.layers.auto,
            selected_ice_pair: self.engine.selected_ice_pair,
            ice_restarts_started: self.engine.ice().restart_count(),
            ice_restarts: self.restarts.applied,
            ice_restarts_renominated: self.restarts.renominated,
            ice_restarts_video_delivered: self.restarts.video_delivered,
            offered: self.engine.negotiated().offered,
            video_codec: self.engine.negotiated().video.as_ref().map(|v| v.codec),
            audio_codec: self.engine.negotiated().audio.as_ref().map(|a| a.codec),
            received: self.engine.received,
            packetized: self.engine.packetized,
            frames_delivered: self.media.frames_delivered(),
            frames_published: self.engine.frames_published(),
            bytes_received: self.transport.bytes_received(),
            bytes_sent: self.transport.bytes_sent(),
        })
    }

    // End the HTTP exchange and stop accepting packets before draining the
    // prefix already owned by the Sink driver. Stop and cancellation can still
    // interrupt a blocked drain without replacing an earlier failure.
    async fn finish<B: HttpClientBackend>(
        &mut self,
        client: &WebRtcClient<B, T>,
        input: WebRtcClientResult<DriveEnd>,
    ) -> WebRtcClientResult<()> {
        let playback = self.media.spec().is_none();
        let upstream = match input {
            Ok(DriveEnd::Complete) => {
                return settle_delivery("whep.settle", Ok(()), self.media.settle_delivery());
            }
            Ok(DriveEnd::EngineClosed(Some(CloseReason::CloseNotify))) if playback => Ok(()),
            Ok(DriveEnd::EngineClosed(reason)) => Err(match reason {
                Some(CloseReason::CloseNotify) => WebRtcClientError::PeerClosed,
                Some(CloseReason::IceTimeout) => {
                    WebRtcClientError::Timeout(WebRtcTimeout::IceEstablish)
                }
                Some(CloseReason::ConsentExpired) => {
                    WebRtcClientError::Timeout(WebRtcTimeout::IceConsent)
                }
                Some(reason) => webrtc_proto::errors::WebRtcProtoError::DtlsClosed(reason).into(),
                None => WebRtcClientError::PeerClosed,
            }),
            Err(error) => Err(error),
        };
        if !playback {
            return upstream;
        }
        let prefix = match &upstream {
            // A rejected frame or committed gap is itself the delivery boundary.
            Err(
                WebRtcClientError::RtpFormat(rtp_formats::errors::RtpError::IncompleteAccessUnit(
                    _,
                ))
                | WebRtcClientError::ClientUtils(
                    ClientUtilsError::Delivery(_) | ClientUtilsError::Cancelled,
                ),
            )
            | Ok(()) => Default::default(),
            Err(_) => self.engine.take_playout_prefix(),
        };
        let drained = client
            .config
            .session
            .until_cancelled(drain_until_stop(
                &mut self.controls,
                self.media.finish(prefix),
            ))
            .await
            .and_then(|()| self.media.settle_delivery());
        settle_delivery("whep.drain", upstream, drained)
    }

    async fn drive_transport<B: HttpClientBackend>(
        &mut self,
        client: &WebRtcClient<B, T>,
        resource: &mut Resource<B, T>,
    ) -> WebRtcClientResult<DriveEnd> {
        self.media.prefeed(&mut self.engine)?;
        self.transport.configure_tcp(&client.config, &self.engine);
        let playback = self.media.spec().is_none();
        let mut media_ready = self.engine.can_send_media();
        let setup_deadline = time::Instant::now()
            .checked_add(client.config.ice_timeout)
            .ok_or(WebRtcClientError::Timeout(WebRtcTimeout::DtlsHandshake))?
            .into_std();
        let mut queue = ControlQueue::default();
        // These counters belong to the session, not a PATCH exchange. A
        // closed consumer must still be visible after a burst of queue drops.
        let mut rx_full = FailureCount::default();
        let mut rx_closed = FailureCount::default();
        loop {
            // One HTTP request owns the ETag until completion. Re-entering the
            // inner loop must never recreate a pending PATCH or rebind twice.
            let request = queue.take_next(&mut self.transport, &mut self.engine)?;
            if let Some(Request::Layer(rid)) = &request {
                self.layers.start(rid.as_deref());
            }
            let idle = request.is_none();
            let exchange = Request::execute(request, client, resource);
            tokio::pin!(exchange);
            loop {
                if self.layers.waiting.is_some() {
                    self.layers.settle(self.media.last_video_delivered());
                }
                self.observe_restart();
                while let Some((count, error)) = self.engine.pop_ice_failure() {
                    log_failure!(
                        WARN,
                        "webrtc.ice",
                        &error,
                        reason!("webrtc.ice"),
                        "ICE candidate operation failed",
                        count = count
                    );
                }
                while let Some(event) = self.engine.pop_event() {
                    match event {
                        WebRtcClientEvent::TrickleLocalCandidate(candidate) => {
                            if client.config.trickle_ice {
                                queue.trickle(candidate);
                            }
                        }
                        WebRtcClientEvent::MediaEstablished => {
                            self.media.on_media_established(self.engine.negotiated());
                        }
                        WebRtcClientEvent::RtpDiscontinuity { cause, .. }
                            if matches!(
                                client.config.session.delivery,
                                media_core::delivery::DeliveryPolicy::Ordered { .. }
                            ) =>
                        {
                            return Err(rtp_formats::errors::RtpError::from(cause).into());
                        }
                        WebRtcClientEvent::DataMessage(msg) => {
                            if let Some(tx) = &client.config.data_message_tx
                                && let Err(err) = tx.try_send(msg)
                            {
                                let (failures, full) = match err {
                                    mpsc::error::TrySendError::Full(_) => (&mut rx_full, true),
                                    mpsc::error::TrySendError::Closed(_) => (&mut rx_closed, false),
                                };
                                if let Some(count) =
                                    failures.record_at(time::Instant::now().into_std())
                                {
                                    tracing::warn!(
                                        operation = "webrtc.datachannel.rx_deliver",
                                        full,
                                        count,
                                        "dropped inbound DataChannel message"
                                    );
                                }
                            }
                        }
                        WebRtcClientEvent::AppDataDropped { dropped, limit } => {
                            tracing::warn!(
                                operation = "webrtc.dtls.app_data",
                                dropped,
                                limit,
                                "dropping DTLS app_data because pending queue is full"
                            );
                        }
                        WebRtcClientEvent::Closed(reason) => {
                            return Ok(DriveEnd::EngineClosed(Some(reason)));
                        }
                        event => self.media.on_event(event)?,
                    }
                }
                if let Err(error) = self.transport.flush(&mut self.engine) {
                    return transport_failure(&mut self.controls, error);
                }
                // A first WHIP RTP write makes its initial SR immediately
                // due. Drain it before consuming another ready source frame.
                let now = time::Instant::now().into_std();
                if !playback
                    && self.engine.send_due_rtcp(now)?
                    && let Err(error) = self.transport.flush(&mut self.engine)
                {
                    return transport_failure(&mut self.controls, error);
                }
                if self.engine.is_closed() {
                    return Ok(DriveEnd::EngineClosed(self.engine.close_reason()));
                }
                if self.engine.can_send_media() {
                    media_ready = true;
                }
                if !media_ready {
                    let now = time::Instant::now().into_std();
                    if now >= setup_deadline {
                        self.engine.handle_timeout(now)?;
                        if self.engine.can_send_media() {
                            media_ready = true;
                        } else if self.engine.is_closed() {
                            return Ok(DriveEnd::EngineClosed(self.engine.close_reason()));
                        } else {
                            let stage = if self.engine.ice().selected_pair().is_none() {
                                WebRtcTimeout::IceEstablish
                            } else {
                                WebRtcTimeout::DtlsHandshake
                            };
                            return Err(WebRtcClientError::Timeout(stage));
                        }
                    }
                }
                if idle && !queue.is_empty() {
                    break;
                }
                let engine_deadline = self.engine.poll_timeout();
                let deadline = match (engine_deadline, (!media_ready).then_some(setup_deadline)) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, b) => b,
                };
                let continuing = self.engine.has_pending_media();
                let writable = self.engine.can_send_media() && self.transport.can_queue_media();
                let ready = playback || (!continuing && writable);
                tokio::select! {
                    _ = client.config.session.cancellation.cancelled() => {
                        return Err(ClientUtilsError::Cancelled.into());
                    }
                    command = self.controls.next() => match command {
                        WebRtcControl::Client(ClientControl::Stop) => return Ok(DriveEnd::Complete),
                        WebRtcControl::Client(ClientControl::RequestKeyFrame) => {
                            if playback {
                                self.engine.request_keyframe(time::Instant::now().into_std())?;
                            }
                        }
                        WebRtcControl::Client(ClientControl::SelectLayer(rid)) => {
                            if playback {
                                queue.select_layer(Some(rid))?;
                            }
                        }
                        WebRtcControl::AutoLayer => {
                            if playback {
                                queue.select_layer(None)?;
                            }
                        }
                        WebRtcControl::IceRestart => queue.restart(false)?,
                        WebRtcControl::RebindUdpAndRestart => {
                            if self.transport.sockets().is_some() {
                                queue.restart(true)?;
                            }
                        }
                        WebRtcControl::SendDataChannel {
                            label,
                            protocol,
                            payload,
                        } => {
                            let _ = self.engine.send_datachannel_message(
                                time::Instant::now().into_std(),
                                &label,
                                &protocol,
                                payload,
                            )?;
                        }
                    },
                    response = &mut exchange, if !idle => {
                        match response? {
                            Response::Layer(command) => self.layers.response(
                                command, self.engine.frame_cursor(), self.media.last_video_delivered(),
                            ),
                            Response::Restart(answer) => {
                                self.engine.apply_ice_restart_response(time::Instant::now().into_std(), &answer)?;
                                self.restarts.response();
                                // A controlled peer may receive the nomination before HTTP completes.
                                self.observe_restart();
                                self.transport.configure_tcp(&client.config, &self.engine);
                            }
                            Response::NoChange => {}
                        }
                        break;
                    }
                    result = self.transport.receive(&mut self.engine) => {
                        if let Err(error) = result {
                            return transport_failure(&mut self.controls, error);
                        }
                    },
                    () = std::future::ready(()), if continuing && writable => {
                        self.engine.advance_media(time::Instant::now().into_std())?;
                        tokio::task::yield_now().await;
                    }
                    result = self.media.drive_media(), if ready => match result? {
                        MediaAction::Continue => {},
                        MediaAction::RequestKeyFrame => self.engine.request_keyframe(time::Instant::now().into_std())?,
                        MediaAction::Frame(frame) => {
                            self.engine.push_media_frame(time::Instant::now().into_std(), *frame)?;
                        }
                        MediaAction::End if playback => return Ok(DriveEnd::Complete),
                        MediaAction::End => {
                            if let Err(error) = self.transport.flush(&mut self.engine) {
                                return transport_failure(&mut self.controls, error);
                            }
                            let drain = self.transport.finish_publication(&mut self.engine);
                            client.config.session.until_cancelled(drain_until_stop(&mut self.controls, drain)).await?;
                            return Ok(DriveEnd::Complete);
                        }
                    },
                    () = sleep_until_opt(deadline) => self.engine.handle_timeout(time::Instant::now().into_std())?,
                }
            }
        }
    }
}

/// A ready Stop can lose the session select! to a simultaneous remote EOF.
/// Never wait for a future stop or mask a failed write, timeout or worker panic.
fn transport_failure<C: Into<WebRtcControl> + Send>(
    controls: &mut Inbox<C>,
    error: WebRtcClientError,
) -> WebRtcClientResult<DriveEnd> {
    if matches!(
        yams_diagnostics::find_source::<WriteError>(&error),
        Some(WriteError::Closed | WriteError::TunnelClosed)
    ) && controls.next().now_or_never() == Some(WebRtcControl::Client(ClientControl::Stop))
    {
        return Ok(DriveEnd::Complete);
    }
    Err(error)
}

/// The Sink or selected transport owns its deadline. Keep Stop responsive
/// without restarting the pending operation or timing the sum of all writes.
async fn drain_until_stop<C: Into<WebRtcControl> + Send, E>(
    controls: &mut Inbox<C>,
    drain: impl Future<Output = Result<(), E>>,
) -> Result<(), E> {
    tokio::select! {
        biased;
        () = async {
            while controls.next().await != WebRtcControl::Client(ClientControl::Stop) {}
        } => Ok(()),
        result = drain => result,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => time::sleep_until(time::Instant::from_std(t)).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use client_utils::{
        http::{
            HttpEndpoint, HttpMethod, HttpRequest, HttpResponseHead, HttpStreamingUpload,
            UploadProgress,
        },
        tap::{MemoryTap, NoopTap, RtpWireTransport, TapEvent, TapTransportKind},
        tls::ClientTlsConfig,
    };
    use rtp_formats::payload_types::RtpVideoCodec;
    use tokio_util::bytes::Bytes;
    use webrtc_formats::sdp_extension::{
        rfc8445::ScopedIceCredentials, rfc8840::TrickleIceSdpFrag,
    };
    use webrtc_proto::{
        ice::IceAgentConfig,
        negotiate::{build_whep_client_offer, build_whip_client_offer},
        peer::{TransportEngine, TransportInput},
        transport::TransportId,
        types::IceMode,
    };

    use super::*;
    use crate::client::{
        IceTransportPolicy, WebRtcClientConfig, playback, publication::Publication,
    };

    struct MockHttpBackend;

    #[test]
    fn restart_progress_requires_matching_nomination_and_fresh_flushed_video() {
        let mut restarts = RestartProgress::default();
        restarts.observe(0, true, 4, Some(3));
        restarts.observe(1, false, 6, Some(5));
        assert_eq!(restarts.applied, 0);
        restarts.response();
        restarts.observe(1, false, 7, Some(6));
        assert_eq!(restarts.renominated, 0);
        // The old path still feeds media while the new nomination is pending.
        restarts.observe(1, true, 9, Some(6));
        restarts.observe(1, true, 10, Some(8));
        assert_eq!(restarts.renominated, 1);
        assert_eq!(restarts.video_delivered, 0, "buffered video is not new");
        restarts.observe(1, true, 10, Some(9));
        restarts.observe(1, true, 11, Some(10));
        assert_eq!(restarts.video_delivered, 1);

        // An early nomination can precede its HTTP response. Use the later
        // boundary, and never credit the next generation's frames to this one.
        restarts.observe(2, true, 12, Some(11));
        restarts.response();
        restarts.observe(2, true, 14, Some(13));
        restarts.observe(3, false, 15, Some(14));
        assert_eq!(restarts.renominated, 2);
        assert_eq!(restarts.video_delivered, 1);
        restarts.response();
        restarts.observe(3, false, 16, Some(15));
        restarts.observe(4, true, 17, Some(16));
        assert_eq!(restarts.applied, 3);
        assert_eq!(restarts.renominated, 2);
        assert_eq!(restarts.video_delivered, 1);
    }

    fn video_frame(frame_seq: u64) -> client_utils::sink::SequencedMediaFrame {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
        };
        client_utils::sink::SequencedMediaFrame {
            frame_seq,
            received_at: Instant::now(),
            frame: MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(100),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[1]),
                },
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn whep_live_gap_requests_one_keyframe_for_video_only() {
        use client_utils::sink::SessionOptions;
        let (mut sink, mut rx) = client_utils::sink::frame_channel(8);
        let mut media = playback::new(
            &mut sink,
            &SessionOptions::default(),
            true,
            &Arc::new(Mutex::new(NoopTap)),
        )
        .unwrap();
        media.set_video_track(true);
        media.offer(video_frame(0)).unwrap();
        media.drain(false).await.unwrap();
        assert_eq!(rx.try_recv().unwrap().frame_seq, 0);
        let gap = |video| WebRtcClientEvent::RtpDiscontinuity {
            video,
            cause: rtp_formats::errors::ReassemblyError::SequenceGap {
                expected: 11,
                received: 12,
            },
        };
        media.on_event(gap(false)).unwrap();
        assert!(media.drive_media().now_or_never().is_none());
        media.on_event(gap(true)).unwrap();
        assert!(matches!(
            media.drive_media().await.unwrap(),
            MediaAction::RequestKeyFrame
        ));
        media.on_event(gap(true)).unwrap();
        assert!(media.drive_media().now_or_never().is_none());
        media.offer(video_frame(1)).unwrap();
        media.drain(false).await.unwrap();
        assert_eq!(rx.try_recv().unwrap().frame_seq, 1);
        assert!(media.drive_media().now_or_never().is_none());
    }

    #[tokio::test]
    async fn fixed_layer_observer_only_advances_on_fresh_flushed_video() {
        let (tx, mut rx) = tokio::sync::watch::channel(WhepLayerProgress::default());
        let mut layers = LayerProgress {
            fixed_observer: Some(tx),
            ..Default::default()
        };
        layers.start(Some("l"));
        assert_eq!(rx.borrow_and_update().started, 1);
        layers.response(Some(LayerCommand::Fixed), 17, Some(16));
        assert_eq!(rx.borrow_and_update().confirmed, 1);
        layers.settle(None);
        layers.settle(Some(16));
        assert!(!rx.has_changed().unwrap());
        layers.settle(Some(17));
        assert_eq!(rx.borrow_and_update().video_delivered, 1);
        layers.settle(Some(18));
        layers.start(None);
        layers.response(Some(LayerCommand::Auto), 19, Some(18));
        layers.settle(Some(19));
        assert!(!rx.has_changed().unwrap());
        assert_eq!(layers.auto.video_delivered, 1);
        layers.start(Some("h"));
        assert_eq!(rx.borrow_and_update().started, 2);
        assert_eq!(rx.borrow().confirmed, 1);
        layers.response(Some(LayerCommand::Fixed), 20, Some(19));
        layers.response(None, 20, Some(19));
        layers.settle(Some(20));
        drop(layers);
        assert_eq!(rx.borrow_and_update().video_delivered, 1);
        assert!(rx.changed().await.is_err());
    }

    #[tokio::test]
    async fn layer_progress_excludes_backlog_unflushed_video_and_non_video() {
        use client_utils::sink::{DeliveryDriver, SequencedMediaFrame, SessionOptions};
        let (sink, _rx) = client_utils::sink::frame_channel(8);
        let mut media =
            DeliveryDriver::new(sink, SessionOptions::ordered().delivery, true).unwrap();
        let mut layers = LayerProgress::default();
        media.offer(video_frame(0)).unwrap();
        layers.response(Some(LayerCommand::Fixed), 1, media.last_video_delivered());
        media.progress().await.unwrap();
        assert_eq!(media.last_video_delivered(), None);
        media.progress().await.unwrap();
        assert_eq!(media.last_video_delivered(), Some(0));
        layers.response(Some(LayerCommand::Auto), 1, media.last_video_delivered());
        assert_eq!(layers.fixed.video_delivered, 0);

        media.offer(video_frame(1)).unwrap();
        media.progress().await.unwrap();
        layers.response(Some(LayerCommand::Fixed), 2, media.last_video_delivered());
        media.flush_ready().unwrap();
        assert_eq!(media.last_video_delivered(), Some(1));
        assert_eq!(layers.auto.video_delivered, 0);
        let metadata = SequencedMediaFrame {
            frame: MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::default(),
            },
            ..video_frame(2)
        };
        media.offer(metadata).unwrap();
        media.drain(false).await.unwrap();
        assert_eq!(media.last_video_delivered(), Some(1));
        layers.response(Some(LayerCommand::Fixed), 3, media.last_video_delivered());
        for seq in 3..=4 {
            media.offer(video_frame(seq)).unwrap();
        }
        media.drain(false).await.unwrap();
        layers.settle(media.last_video_delivered());
        assert_eq!(layers.fixed.confirmed, 3);
        assert_eq!(layers.fixed.video_delivered, 1);
        assert_eq!(layers.auto.confirmed, 1);
    }

    struct MockConn {
        body: Option<Bytes>,
    }

    struct UnusedUpload;

    impl HttpClientConnection for MockConn {
        async fn send_request(&mut self, req: HttpRequest) -> ClientUtilsResult<HttpResponseHead> {
            match req.method {
                HttpMethod::Post => {
                    let pt = RtpVideoCodec::Vp8.default_payload_type();
                    let sdp = format!(
                        "v=0\r\no=- 12345 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                         a=group:BUNDLE 0\r\na=ice-ufrag:remufrag\r\na=ice-pwd:remPassword12345678901234\r\n\
                         a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n\
                         a=setup:active\r\nm=video 9 UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 0.0.0.0\r\n\
                         a=mid:0\r\na=recvonly\r\na=rtpmap:{pt} VP8/90000\r\n"
                    );
                    self.body = Some(Bytes::from(sdp));
                    Ok(HttpResponseHead {
                        version: "HTTP/1.1".into(),
                        status: 201,
                        reason: "Created".into(),
                        headers: vec![
                            ("Location".into(), "./session/1".into()),
                            ("Content-Type".into(), "application/sdp".into()),
                        ],
                    })
                }
                HttpMethod::Patch if req.target == "/restart/session/1" => {
                    time::sleep(Duration::from_millis(2500)).await;
                    self.body = Some(Bytes::from_static(
                        b"a=ice-ufrag:next\r\na=ice-pwd:nextPassword12345678901234\r\na=mid:0\r\n",
                    ));
                    Ok(HttpResponseHead {
                        version: "HTTP/1.1".into(),
                        status: 200,
                        reason: "OK".into(),
                        headers: vec![
                            ("ETag".into(), "\"next\"".into()),
                            (
                                "Content-Type".into(),
                                iana_formats::media_types::MIME_APPLICATION_TRICKLE_ICE_SDPFRAG
                                    .into(),
                            ),
                        ],
                    })
                }
                HttpMethod::Patch => Ok(HttpResponseHead {
                    version: "HTTP/1.1".into(),
                    status: 412,
                    reason: "PRIVATE_PATCH".into(),
                    headers: Vec::new(),
                }),
                _ => {
                    self.body = None;
                    Ok(HttpResponseHead {
                        version: "HTTP/1.1".into(),
                        status: 204,
                        reason: "No Content".into(),
                        headers: Vec::new(),
                    })
                }
            }
        }

        async fn next_body_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
            Ok(self.body.take())
        }
    }

    impl HttpStreamingUpload for UnusedUpload {
        fn write_progress(&self) -> UploadProgress {
            UploadProgress::default()
        }

        async fn write_chunk(&mut self, _: Bytes) -> ClientUtilsResult<Option<HttpResponseHead>> {
            Ok(None)
        }

        async fn finish(self) -> ClientUtilsResult<(HttpResponseHead, Bytes)> {
            unreachable!()
        }
    }

    impl HttpClientBackend for MockHttpBackend {
        type Connection<T: WireTap> = MockConn;
        type Upload<T: WireTap> = UnusedUpload;

        async fn connect<T: WireTap>(
            _: &HttpEndpoint,
            _: &ClientTlsConfig,
            _: Duration,
            _: Arc<Mutex<T>>,
        ) -> ClientUtilsResult<Self::Connection<T>> {
            Ok(MockConn { body: None })
        }

        async fn start_streaming_upload<T: WireTap>(
            _: &HttpEndpoint,
            _: HttpRequest,
            _: &ClientTlsConfig,
            _: Duration,
            _: Arc<Mutex<T>>,
        ) -> ClientUtilsResult<Self::Upload<T>> {
            Ok(UnusedUpload)
        }
    }

    fn build_mock_session<M: Media>(
        now: Instant,
        client: &WebRtcClient<MockHttpBackend, NoopTap>,
        role: SessionRole,
        dtls_passive: bool,
        peer_cert: &WebRtcCertificate,
        (remote_ufrag, remote_pwd): (&str, &str),
        media: M,
    ) -> Session<NoopTap, M, WebRtcControl> {
        let (transport, engine) = build_mock_engine(
            now,
            client,
            role,
            dtls_passive,
            peer_cert,
            (remote_ufrag, remote_pwd),
            Interfaces::localhost(),
        );
        Session {
            transport,
            engine: Box::new(engine),
            controls: Inbox::new(None),
            media,
            layers: LayerProgress::default(),
            restarts: RestartProgress::default(),
        }
    }

    fn build_mock_engine<T: WireTap>(
        now: Instant,
        client: &WebRtcClient<MockHttpBackend, T>,
        role: SessionRole,
        dtls_passive: bool,
        peer_cert: &WebRtcCertificate,
        (remote_ufrag, remote_pwd): (&str, &str),
        interfaces: Interfaces,
    ) -> (Transport, WebRtcClientEngine<Arc<Mutex<T>>>) {
        let cert = WebRtcCertificate::generate().unwrap();
        let transport = Transport::bind(&client.config, interfaces).unwrap();
        let mut ice = IceAgent::new(
            now,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role: IceRole::Controlling,
                establish_timeout: client.config.ice_timeout,
                consent_timeout: client.config.ice_timeout.max(Duration::from_secs(15)),
                ..Default::default()
            },
        );
        let port = transport.sockets().map_or(50000, |sockets| sockets.port);
        ice.add_local_host_candidates(&["127.0.0.1".parse().unwrap()], port, None);
        let mut offer = if role == SessionRole::WhipPublish {
            build_whip_client_offer(WhipClientOfferParams {
                local_ufrag: ice.local_ufrag(),
                local_pwd: ice.local_pwd(),
                cert_fingerprint: &cert.sha256_fingerprint,
                local_candidates: &[],
                stream_id: "test-stream",
                video_codec: Some(RtpVideoCodec::Vp8),
                video_fmtp: None,
                enable_video_rtx: false,
                simulcast_layers: &[],
                audio_codec: None,
                enable_trickle: false,
            })
            .unwrap()
        } else {
            build_whep_client_offer(WhepClientOfferParams {
                local_ufrag: ice.local_ufrag(),
                local_pwd: ice.local_pwd(),
                cert_fingerprint: &cert.sha256_fingerprint,
                local_candidates: &[],
                want_video: true,
                want_audio: false,
                preferred_video_codec: Some(RtpVideoCodec::Vp8),
                enable_trickle: false,
            })
            .unwrap()
        };
        let setup_attr = if dtls_passive { "active" } else { "passive" };
        let dir_attr = if role == SessionRole::WhipPublish {
            "recvonly"
        } else {
            "sendonly"
        };
        let pt = RtpVideoCodec::Vp8.default_payload_type();
        let answer_sdp = format!(
            "v=0\r\no=- 12345 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
             a=group:BUNDLE 0\r\na=ice-ufrag:{remote_ufrag}\r\na=ice-pwd:{remote_pwd}\r\n\
             a=fingerprint:sha-256 {}\r\n\
             a=setup:{setup_attr}\r\nm=video 9 UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 0.0.0.0\r\n\
             a=mid:0\r\na={dir_attr}\r\na=rtpmap:{pt} VP8/90000\r\n",
            peer_cert.sha256_fingerprint
        );
        apply_client_offer_answer(&mut offer, &answer_sdp).unwrap();
        let mut engine = WebRtcClientEngine::new(
            now,
            ClockAnchor::now(),
            ice,
            cert,
            offer,
            client.config.mtu,
            client.shared_tap(),
        )
        .unwrap();
        transport.attach_udp(&mut engine);
        (transport, engine)
    }

    fn udp_playback(peer: &IceAgent) -> (Transport, WebRtcClientEngine<Arc<Mutex<NoopTap>>>) {
        let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
            transport_policy: IceTransportPolicy::UdpOnly,
            ..Default::default()
        });
        build_mock_engine(
            time::Instant::now().into_std(),
            &client,
            SessionRole::WhepPlay,
            true,
            &WebRtcCertificate::generate().unwrap(),
            (peer.local_ufrag(), peer.local_pwd()),
            Interfaces::localhost(),
        )
    }

    struct UdpMediaPair {
        transport: Transport,
        engine: WebRtcClientEngine<Arc<Mutex<MemoryTap>>>,
        peer: TransportEngine,
        socket: tokio::net::UdpSocket,
        old: SocketAddr,
        tap: MemoryTap,
    }

    impl UdpMediaPair {
        async fn connect(role: SessionRole) -> Self {
            Self::connect_on(role, Interfaces::localhost()).await
        }

        async fn connect_on(role: SessionRole, interfaces: Interfaces) -> Self {
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let remote = socket.local_addr().unwrap();
            let now = time::Instant::now().into_std();
            let tap = MemoryTap::new();
            let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
                transport_policy: IceTransportPolicy::UdpOnly,
                ..Default::default()
            })
            .with_tap(tap.clone());
            let cert = WebRtcCertificate::generate().unwrap();
            let mut ice = IceAgent::new(
                now,
                IceAgentConfig {
                    mode: IceMode::Full,
                    initial_role: IceRole::Controlled,
                    ..Default::default()
                },
            );
            ice.add_local_host_candidates(&[remote.ip()], remote.port(), None);
            let (transport, mut engine) = build_mock_engine(
                now,
                &client,
                role,
                true,
                &cert,
                (ice.local_ufrag(), ice.local_pwd()),
                interfaces,
            );
            let udp = transport.sockets().unwrap().v4.as_ref().unwrap();
            let old = SocketAddr::new(remote.ip(), udp.local_addr().unwrap().port());
            udp.writable().await.unwrap();
            ice.set_remote_credentials(
                engine.ice().local_ufrag().into(),
                engine.ice().local_pwd().into(),
            );
            let mut peer = TransportEngine::new(
                ice,
                webrtc_proto::dtls::DtlsSession::new_client(cert.dtls_cert, now).unwrap(),
                Some(engine.certificate().sha256_fingerprint.clone()),
            );
            let candidates = engine.ice().local_candidates().cloned().collect::<Vec<_>>();
            peer.drive(now, TransportInput::Start(&candidates), |_| {})
                .unwrap();
            for _ in 0..16 {
                while let Some(packet) = peer.pop_transmit() {
                    engine
                        .handle_packet(now, packet.transport_id, remote, &packet.bytes)
                        .unwrap();
                }
                while let Some(packet) = engine.pop_transmit() {
                    peer.drive(
                        now,
                        TransportInput::Packet {
                            transport_id: packet.transport_id,
                            src_addr: old,
                            data: &packet.bytes,
                        },
                        |_| {},
                    )
                    .unwrap();
                }
                if engine.is_srtp_ready() && peer.is_srtp_ready() {
                    break;
                }
            }
            assert!(engine.is_srtp_ready() && peer.is_srtp_ready());
            assert!(engine.ice().generation_nominated());
            assert_eq!(peer.ice().peer_addr(), Some(old));
            Self {
                transport,
                engine,
                peer,
                socket,
                old,
                tap,
            }
        }

        fn tapped_rtp_addresses(&self, dir: TapDir) -> Vec<SocketAddr> {
            self.tap
                .snapshot()
                .into_iter()
                .filter_map(|(_, event)| match event {
                    TapEvent::TransportUnit {
                        direction,
                        kind:
                            TapTransportKind::Rtp {
                                transport: RtpWireTransport::Udp { local, remote },
                                ..
                            },
                        ..
                    } if direction == dir => {
                        assert_eq!(remote, self.socket.local_addr().unwrap());
                        Some(local)
                    }
                    _ => None,
                })
                .collect()
        }

        async fn read_client_datagram(&self) -> (Vec<u8>, SocketAddr) {
            let mut buf = vec![0; 2048];
            let (len, src) = time::timeout(Duration::from_secs(1), self.socket.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            buf.truncate(len);
            (buf, src)
        }

        fn video(ms: u64, size: usize) -> MediaFrame {
            use codec_common::{
                FrameType, MediaFrameTimestamp,
                video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
            };
            let mut frame = vec![0x10, 0, 0, 0x9D, 1, 0x2A, 0x40, 1, 0xF0, 0];
            frame.resize(size, 0x42);
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(ms),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: frame.into(),
                },
            }
        }

        async fn send_video(&mut self, ms: u64) -> SocketAddr {
            self.engine
                .push_media_frame(time::Instant::now().into_std(), Self::video(ms, 10))
                .unwrap();
            self.transport.flush(&mut self.engine).unwrap();
            let (data, src) = self.read_client_datagram().await;
            self.peer
                .drive(
                    time::Instant::now().into_std(),
                    TransportInput::Packet {
                        transport_id: TransportId::UdpV4,
                        src_addr: src,
                        data: &data,
                    },
                    |_| {},
                )
                .unwrap();
            let received = self.peer.pop_received().unwrap_or_else(|| {
                panic!(
                    "expected protected RTP for {ms} ms, got {:?}",
                    webrtc_proto::demux::demux_packet(&data),
                )
            });
            assert!(!received.is_rtcp && received.plaintext.is_ok());
            src
        }
    }

    #[tokio::test]
    async fn whip_rebind_keeps_media_on_the_selected_udp_socket_until_nomination() {
        let mut pair = UdpMediaPair::connect(SessionRole::WhipPublish).await;
        let restart = pair.transport.rebind(&mut pair.engine).unwrap();
        let socket = pair.transport.sockets().unwrap().v4.as_ref().unwrap();
        socket.writable().await.unwrap();
        let new = socket.local_addr().unwrap();
        assert_ne!(new, pair.old);
        assert_eq!(
            pair.send_video(33).await,
            pair.old,
            "PATCH is still in flight"
        );

        let now = time::Instant::now().into_std();
        let (creds, _) = pair.peer.ice_mut().restart_ice(
            now,
            restart.credentials.media.ice_ufrag.unwrap(),
            restart.credentials.media.ice_pwd.unwrap(),
            &[],
        );
        let answer = TrickleIceSdpFrag {
            ice: Default::default(),
            credentials: ScopedIceCredentials::for_media(creds.ufrag, creds.pwd),
            mid: restart.mid,
            candidates: pair.peer.ice().local_candidates().cloned().collect(),
            end_of_candidates: false,
        };
        pair.engine
            .apply_ice_restart_response(now, &answer.to_sdpfrag_string())
            .unwrap();
        pair.transport.flush(&mut pair.engine).unwrap();
        let (check, src) = pair.read_client_datagram().await;
        assert_eq!(src, new, "new ICE checks must use the new socket");
        assert!(!pair.engine.ice().generation_nominated());
        assert_eq!(
            pair.send_video(66).await,
            pair.old,
            "PATCH alone cannot move media"
        );
        pair.peer
            .drive(
                now,
                TransportInput::Packet {
                    transport_id: TransportId::UdpV4,
                    src_addr: src,
                    data: &check,
                },
                |_| {},
            )
            .unwrap();
        // Full ICE also sends a triggered check back to the new candidate.
        // Complete that transaction explicitly before reading the next SRTP packet.
        use stun_formats::{header::MessageClass, message::Message};
        let remote = pair.socket.local_addr().unwrap();
        let mut triggered = None;
        while let Some(reply) = pair.peer.pop_transmit() {
            let msg = Message::decode(&reply.bytes).unwrap();
            if msg.message_class() == MessageClass::Request {
                triggered = Some(*msg.transaction_id());
            } else {
                // A current transaction delivered to the old physical port
                // cannot confirm the replacement or consume its transaction.
                pair.socket.send_to(&reply.bytes, pair.old).await.unwrap();
                time::timeout(
                    Duration::from_secs(1),
                    pair.transport.receive(&mut pair.engine),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(!pair.engine.ice().generation_nominated());
            }
            pair.engine
                .handle_packet(now, reply.transport_id, remote, &reply.bytes)
                .unwrap();
        }
        pair.transport.flush(&mut pair.engine).unwrap();
        let (response, src) = pair.read_client_datagram().await;
        let msg = Message::decode(&response).expect("response to the Full peer's reverse check");
        assert_eq!(msg.message_class(), MessageClass::SuccessResponse);
        assert_eq!(Some(*msg.transaction_id()), triggered);
        assert_eq!(src, new);
        pair.peer
            .drive(
                now,
                TransportInput::Packet {
                    transport_id: TransportId::UdpV4,
                    src_addr: src,
                    data: &response,
                },
                |_| {},
            )
            .unwrap();
        assert!(pair.engine.ice().generation_nominated());
        assert_eq!(pair.peer.ice().peer_addr(), Some(new));
        assert_eq!(pair.send_video(99).await, new);
        assert_eq!(
            pair.tapped_rtp_addresses(TapDir::Tx),
            [pair.old, pair.old, new]
        );
    }

    #[tokio::test]
    async fn whip_rebind_deadline_preserves_a_partial_frame_until_nomination() {
        let mut pair = UdpMediaPair::connect(SessionRole::WhipPublish).await;
        let restart = pair.transport.rebind(&mut pair.engine).unwrap();
        let new = pair
            .transport
            .sockets()
            .unwrap()
            .v4
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();
        let now = time::Instant::now().into_std();
        let deadline = pair.engine.ice().previous_credentials_deadline().unwrap();
        pair.engine
            .push_media_frame(now, UdpMediaPair::video(33, 100_000))
            .unwrap();
        let mut headers = Vec::new();
        while let Some(packet) = pair.engine.pop_transmit() {
            assert_eq!(packet.udp_source_port, Some(pair.old.port()));
            headers.push(packet.history.unwrap().header);
        }
        assert!(!headers.is_empty() && headers.iter().all(|h| !h.marker));
        // The media branch can win select! at exactly the deadline before
        // handle_timeout runs. No packetizer state may be spent on a lost route.
        pair.engine.advance_media(deadline).unwrap();
        assert!(pair.engine.has_pending_media());
        assert!(!pair.engine.can_send_media());
        assert_eq!(pair.engine.frames_published(), 0);
        assert!(!pair.engine.send_due_rtcp(deadline).unwrap());
        pair.engine.handle_timeout(deadline).unwrap();
        assert!(pair.engine.pop_transmit().is_none());
        assert!(
            pair.engine
                .poll_timeout()
                .is_none_or(|next| next > deadline)
        );

        let (creds, _) = pair.peer.ice_mut().restart_ice(
            deadline,
            restart.credentials.media.ice_ufrag.unwrap(),
            restart.credentials.media.ice_pwd.unwrap(),
            &[],
        );
        let answer = TrickleIceSdpFrag {
            ice: Default::default(),
            credentials: ScopedIceCredentials::for_media(creds.ufrag, creds.pwd),
            mid: restart.mid,
            candidates: pair.peer.ice().local_candidates().cloned().collect(),
            end_of_candidates: false,
        };
        pair.engine
            .apply_ice_restart_response(deadline, &answer.to_sdpfrag_string())
            .unwrap();
        assert!(!pair.engine.can_send_media());
        let request = pair.engine.pop_transmit().unwrap();
        let reply =
            pair.peer
                .ice_mut()
                .handle_packet(deadline, request.transport_id, new, &request.bytes);
        for packet in reply.poll.transmits {
            pair.engine
                .handle_packet(
                    deadline,
                    packet.transport_id,
                    pair.socket.local_addr().unwrap(),
                    &packet.bytes,
                )
                .unwrap();
        }
        assert!(pair.engine.ice().generation_nominated() && pair.engine.can_send_media());
        for _ in 0..8 {
            if !pair.engine.has_pending_media() {
                break;
            }
            pair.engine.advance_media(deadline).unwrap();
            while let Some(packet) = pair.engine.pop_transmit() {
                if let Some(rtp) = packet.history {
                    assert_eq!(packet.udp_source_port, Some(new.port()));
                    headers.push(rtp.header);
                }
            }
        }
        assert!(!pair.engine.has_pending_media());
        assert_eq!(pair.engine.frames_published(), 1);
        assert!(headers.last().unwrap().marker);
        for packets in headers.windows(2) {
            assert!(!packets[0].marker);
            assert_eq!(packets[1].timestamp, packets[0].timestamp);
            assert_eq!(
                packets[1].sequence_number,
                packets[0].sequence_number.wrapping_add(1)
            );
        }
    }

    #[tokio::test]
    async fn whip_rebind_requires_nomination_after_old_socket_eviction_or_expiry() {
        for evict in [false, true] {
            let mut pair = UdpMediaPair::connect(SessionRole::WhipPublish).await;
            let old = Arc::downgrade(pair.transport.sockets().unwrap().v4.as_ref().unwrap());
            pair.transport.rebind(&mut pair.engine).unwrap();
            let deadline = pair.engine.ice().previous_credentials_deadline().unwrap();
            assert!(pair.engine.can_send_media());
            // The driver can yield between packetization and flushing. The
            // queued write must never be redirected to an unconfirmed socket.
            pair.engine
                .push_media_frame(time::Instant::now().into_std(), UdpMediaPair::video(33, 10))
                .unwrap();
            if evict {
                pair.transport.rebind(&mut pair.engine).unwrap();
            } else {
                time::pause();
                time::advance(Duration::from_secs(1)).await;
                // Another credential rotation without rebinding cannot extend
                // the original media port's independent deadline.
                pair.engine
                    .prepare_ice_restart(time::Instant::now().into_std(), None);
                assert!(pair.engine.ice().previous_credentials_deadline().unwrap() > deadline);
                assert!(pair.engine.can_send_media());
                time::sleep_until(time::Instant::from_std(deadline)).await;
                pair.engine.handle_timeout(deadline).unwrap();
            }
            pair.transport.flush(&mut pair.engine).unwrap();
            if !evict {
                time::resume();
            }
            assert!(old.upgrade().is_none());
            assert!(!pair.engine.ice().generation_nominated());
            assert!(!pair.engine.can_send_media());
            assert!(pair.engine.is_srtp_ready());
            assert_eq!(pair.tapped_rtp_addresses(TapDir::Tx), [pair.old]);
            assert_eq!(pair.transport.bytes_sent(), 0);
            let ssrc = pair.engine.negotiated().video.as_ref().unwrap().ssrc;
            assert!(!pair.engine.has_sent_rtp(ssrc));
        }
    }

    #[tokio::test]
    async fn full_ice_rebind_check_does_not_move_media_before_nomination() {
        let mut pair = UdpMediaPair::connect(SessionRole::WhipPublish).await;
        let restart = pair.transport.rebind(&mut pair.engine).unwrap();
        let now = time::Instant::now().into_std();
        let (_, poll) = pair.peer.ice_mut().restart_ice(
            now,
            restart.credentials.media.ice_ufrag.unwrap(),
            restart.credentials.media.ice_pwd.unwrap(),
            &restart.candidates,
        );
        let check = &poll.transmits[0];
        assert_ne!(check.dst, pair.old);
        let remote = pair.socket.local_addr().unwrap();
        pair.engine
            .handle_packet(now, check.transport_id, remote, &check.bytes)
            .unwrap();
        let response = pair.engine.pop_transmit().unwrap();
        let result = pair.peer.ice_mut().handle_packet(
            now,
            response.transport_id,
            check.dst,
            &response.bytes,
        );
        assert!(
            result
                .poll
                .events
                .iter()
                .any(|ev| matches!(ev, webrtc_proto::ice::IceEvent::StunRttSample(_)))
        );
        assert!(!pair.peer.ice().generation_nominated());
        assert_eq!(pair.peer.ice().peer_addr(), Some(pair.old));
    }

    #[tokio::test]
    async fn whip_rebind_keeps_rtcp_and_wildcard_tap_on_the_sending_socket() {
        let mut interfaces = Interfaces::localhost();
        interfaces.bind = std::net::Ipv4Addr::UNSPECIFIED.into();
        let mut pair = UdpMediaPair::connect_on(SessionRole::WhipPublish, interfaces).await;
        let bound = SocketAddr::from(([0; 4], pair.old.port()));
        pair.transport.rebind(&mut pair.engine).unwrap();
        assert_eq!(pair.send_video(33).await, pair.old);
        assert_eq!(pair.tapped_rtp_addresses(TapDir::Tx), [bound]);
        let ssrc = pair.engine.negotiated().video.as_ref().unwrap().ssrc;
        assert!(pair.engine.has_sent_rtp(ssrc));
        let now = time::Instant::now().into_std();
        assert!(pair.engine.send_due_rtcp(now).unwrap());
        pair.transport.flush(&mut pair.engine).unwrap();
        let (data, src) = pair.read_client_datagram().await;
        assert_eq!(src, pair.old);
        pair.peer
            .drive(
                now,
                TransportInput::Packet {
                    transport_id: TransportId::UdpV4,
                    src_addr: src,
                    data: &data,
                },
                |_| {},
            )
            .unwrap();
        let report = pair.peer.pop_received().unwrap();
        assert!(report.is_rtcp && report.plaintext.is_ok());
        assert!(pair.tap.snapshot().into_iter().any(|(_, event)| matches!(
            event, TapEvent::TransportUnit {
                direction: TapDir::Tx, kind: TapTransportKind::Rtcp {
                    transport: RtpWireTransport::Udp {local, ..}
                }, ..
            } if local == bound
        )));
    }

    #[tokio::test]
    async fn whep_rebind_tap_tracks_the_actual_receiving_udp_socket() {
        use rtp_formats::{
            header::{PayloadType, RtpHeaderBuilder},
            packet::RtpTrivialPacket,
        };
        use wire_codec::WireEncode;
        for bind in [
            std::net::Ipv4Addr::LOCALHOST,
            std::net::Ipv4Addr::UNSPECIFIED,
        ] {
            let mut interfaces = Interfaces::localhost();
            interfaces.bind = bind.into();
            let mut pair = UdpMediaPair::connect_on(SessionRole::WhepPlay, interfaces).await;
            pair.transport.rebind(&mut pair.engine).unwrap();
            let new = SocketAddr::new(pair.old.ip(), pair.transport.sockets().unwrap().port);
            assert_ne!(new, pair.old);
            let pt = pair
                .engine
                .negotiated()
                .video
                .as_ref()
                .unwrap()
                .payload_type;
            let destinations = [pair.old, new, pair.old];
            for (i, dst) in destinations.into_iter().enumerate() {
                let pkt = RtpTrivialPacket::new(
                    RtpHeaderBuilder::new(PayloadType::try_from(pt).unwrap())
                        .ssrc(42)
                        .sequence_number(i as u16)
                        .timestamp(i as u32 * 1800)
                        .marker(true)
                        .build(),
                    Bytes::from_static(&[0x10, 0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0]),
                );
                pair.peer
                    .send_rtp(
                        time::Instant::now().into_std(),
                        &pkt.encode_to_bytes().unwrap(),
                        1200,
                    )
                    .unwrap()
                    .unwrap();
                let media = pair.peer.pop_transmit().unwrap();
                assert!(media.is_media);
                pair.socket.send_to(&media.bytes, dst).await.unwrap();
                time::timeout(
                    Duration::from_secs(1),
                    pair.transport.receive(&mut pair.engine),
                )
                .await
                .unwrap()
                .unwrap();
            }
            assert_eq!(
                pair.tapped_rtp_addresses(TapDir::Rx),
                destinations.map(|addr| SocketAddr::new(bind.into(), addr.port()))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn udp_rebind_drains_one_generation_and_expires_even_without_nomination_or_io() {
        let mut peer = IceAgent::new(time::Instant::now().into_std(), IceAgentConfig::default());
        let (mut transport, mut engine) = udp_playback(&peer);
        let sockets = |transport: &Transport| {
            let bound = transport.sockets().unwrap();
            bound
                .v4
                .iter()
                .chain(&bound.v6)
                .map(Arc::downgrade)
                .collect::<Vec<_>>()
        };
        let mut queue = ControlQueue::default();
        let mut restart = |transport: &mut Transport,
                           engine: &mut WebRtcClientEngine<_>,
                           rebind| {
            queue.restart(rebind).unwrap();
            assert!(matches!(
                queue.take_next(transport, engine).unwrap(),
                Some(Request::Restart(_))
            ));
            // A Lite answer alone cannot nominate a pair. Further PATCHes may
            // follow the response even if the connectivity checks are delayed.
            let now = time::Instant::now().into_std();
            let credentials = peer.begin_ice_restart(now);
            let answer = TrickleIceSdpFrag {
                ice: Default::default(),
                credentials: ScopedIceCredentials::for_media(credentials.ufrag, credentials.pwd),
                mid: None,
                candidates: Vec::new(),
                end_of_candidates: true,
            };
            engine
                .apply_ice_restart_response(now, &answer.to_sdpfrag_string())
                .unwrap();
            assert!(!engine.ice().generation_nominated());
            time::Instant::from_std(engine.ice().previous_credentials_deadline().unwrap())
        };
        let first = sockets(&transport);
        assert!(!first.is_empty());
        restart(&mut transport, &mut engine, true);
        assert!(first.iter().all(|socket| socket.upgrade().is_some()));
        time::advance(Duration::from_secs(1)).await;
        let second = sockets(&transport);
        let deadline = restart(&mut transport, &mut engine, true);
        assert!(first.iter().all(|socket| socket.upgrade().is_none()));
        time::advance(Duration::from_secs(1)).await;
        // A restart on the current port cannot extend its predecessor's life.
        assert!(restart(&mut transport, &mut engine, false) > deadline);
        assert!(second.iter().all(|socket| socket.upgrade().is_some()));
        time::timeout_at(
            deadline + Duration::from_millis(10),
            transport.receive(&mut engine),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(time::Instant::now() >= deadline);
        assert!(second.iter().all(|socket| socket.upgrade().is_none()));
        assert!(engine.ice().has_previous_credentials());
    }

    #[tokio::test]
    async fn full_ice_early_check_keeps_previous_udp_readable_across_nomination() {
        use tokio::net::UdpSocket;

        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let remote = socket.local_addr().unwrap();
        let now = time::Instant::now().into_std();
        let mut peer = IceAgent::new(
            now,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role: IceRole::Controlled,
                ..Default::default()
            },
        );
        peer.add_local_host_candidates(&[remote.ip()], remote.port(), None);
        let (mut transport, mut engine) = udp_playback(&peer);
        let old = std::net::SocketAddr::new(remote.ip(), transport.sockets().unwrap().port);
        let old_socket = Arc::downgrade(transport.sockets().unwrap().v4.as_ref().unwrap());
        old_socket.upgrade().unwrap().writable().await.unwrap();
        peer.set_remote_credentials(
            engine.ice().local_ufrag().into(),
            engine.ice().local_pwd().into(),
        );
        let initial =
            peer.add_remote_candidates(now, &[Candidate::udp_host("old", old.ip(), old.port())]);
        let check = &initial.transmits[0];
        engine
            .handle_packet(now, check.transport_id, remote, &check.bytes)
            .unwrap();
        let nominate = |engine: &mut WebRtcClientEngine<_>, peer: &mut IceAgent, local| {
            let now = time::Instant::now().into_std();
            while let Some(tx) = engine.pop_transmit() {
                let reply = peer.handle_packet(now, tx.transport_id, local, &tx.bytes);
                for packet in reply.poll.transmits {
                    engine
                        .handle_packet(now, packet.transport_id, remote, &packet.bytes)
                        .unwrap();
                }
            }
            assert!(engine.ice().generation_nominated());
            assert_eq!(peer.peer_addr(), Some(local));
        };
        nominate(&mut engine, &mut peer, old);

        let mut queue = ControlQueue::default();
        queue.restart(true).unwrap();
        let Some(Request::Restart(body)) = queue.take_next(&mut transport, &mut engine).unwrap()
        else {
            panic!("missing restart PATCH");
        };
        let deadline =
            time::Instant::from_std(engine.ice().previous_credentials_deadline().unwrap());
        // A delayed authenticated check on the old socket must get its
        // response from that socket, never nominate the new generation.
        socket.send_to(&check.bytes, old).await.unwrap();
        time::timeout(Duration::from_secs(1), transport.receive(&mut engine))
            .await
            .unwrap()
            .unwrap();
        transport.flush(&mut engine).unwrap();
        let mut response = [0; 1024];
        let (len, src) = time::timeout(Duration::from_secs(1), socket.recv_from(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src, old);
        let answer = stun_formats::message::Message::decode(&response[..len]).unwrap();
        assert_eq!(
            answer.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
        );
        assert_eq!(
            answer.transaction_id(),
            stun_formats::message::Message::decode(&check.bytes)
                .unwrap()
                .transaction_id()
        );
        assert!(!engine.ice().generation_nominated());
        assert!(engine.ice().has_previous_credentials());

        let patch = TrickleIceSdpFrag::parse(&body).unwrap();
        let (credentials, poll) = peer.restart_ice(
            time::Instant::now().into_std(),
            patch.credentials.media.ice_ufrag.unwrap(),
            patch.credentials.media.ice_pwd.unwrap(),
            &patch.candidates,
        );
        let early = &poll.transmits[0];
        let new = early.dst;
        assert_ne!(new.port(), old.port());
        assert_eq!(peer.peer_addr(), Some(old));

        // The Full peer's new check can beat the HTTP response. It retires
        // the former credentials while the old media route is still selected.
        socket.send_to(&early.bytes, new).await.unwrap();
        time::timeout(Duration::from_secs(1), transport.receive(&mut engine))
            .await
            .unwrap()
            .unwrap();
        assert!(!engine.ice().has_previous_credentials());
        assert!(!engine.ice().generation_nominated());
        let response = TrickleIceSdpFrag {
            ice: Default::default(),
            credentials: ScopedIceCredentials::for_media(credentials.ufrag, credentials.pwd),
            mid: patch.mid,
            candidates: peer.local_candidates().cloned().collect(),
            end_of_candidates: false,
        };
        for after_nomination in [false, true] {
            if after_nomination {
                engine
                    .apply_ice_restart_response(
                        time::Instant::now().into_std(),
                        &response.to_sdpfrag_string(),
                    )
                    .unwrap();
                nominate(&mut engine, &mut peer, new);
            }
            // A delayed datagram must still reach the engine through the old
            // socket, without ever reviving its old STUN credentials.
            let before = transport.bytes_received();
            socket.send_to(&check.bytes, old).await.unwrap();
            time::timeout(Duration::from_secs(1), transport.receive(&mut engine))
                .await
                .expect("old UDP port retired before in-flight packets could drain")
                .unwrap();
            assert_eq!(
                transport.bytes_received() - before,
                check.bytes.len() as u64
            );
            assert!(!engine.ice().has_previous_credentials());
        }
        time::pause();
        time::timeout_at(
            deadline + Duration::from_millis(10),
            transport.receive(&mut engine),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(time::Instant::now() >= deadline);
        assert!(old_socket.upgrade().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_restart_response_can_outlive_a_short_probe_but_does_not_prove_media() {
        let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
            transport_policy: IceTransportPolicy::UdpOnly,
            trickle_ice: false,
            ..Default::default()
        });
        let target = Url::parse("http://127.0.0.1:8000/restart/test").unwrap();
        for (stop_s, applied) in [(3, 0), (4, 1)] {
            let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
            let mut created = client.post_sdp_offer(http, &target, None).await.unwrap();
            let (mut sink, _rx) = client_utils::sink::frame_channel(4);
            let media =
                playback::new(&mut sink, &client.config.session, false, &client.tap).unwrap();
            let start = time::Instant::now();
            let mut session = build_mock_session(
                start.into_std(),
                &client,
                SessionRole::WhepPlay,
                true,
                &WebRtcCertificate::generate().unwrap(),
                ("peerufrag", "peerPassword12345678901234"),
                media,
            );
            let (control, rx) = mpsc::channel(2);
            session.controls = Inbox::new(Some(rx));
            let schedule = async {
                time::sleep_until(start + Duration::from_millis(900)).await;
                control
                    .send(WebRtcControl::RebindUdpAndRestart)
                    .await
                    .unwrap();
                time::sleep_until(start + Duration::from_secs(stop_s)).await;
                control.send(ClientControl::Stop.into()).await.unwrap();
            };
            let (result, ()) =
                tokio::join!(session.drive(&client, &mut created.resource), schedule);
            let report = result.unwrap();
            assert_eq!(report.ice_restarts_started, 1);
            assert_eq!(report.ice_restarts, applied);
            assert_eq!(report.ice_restarts_renominated, 0);
            assert_eq!(report.ice_restarts_video_delivered, 0);
            created.resource.close().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn whep_ordered_eof_drains_only_the_prefix_before_an_unrepaired_gap() {
        use client_utils::sink::SessionOptions;
        use rtp_formats::errors::{ReassemblyError, RtpError};

        use crate::engine::{RtpGapSummary, RtpSequenceGap};

        for (ordered, seqs, expected) in [
            (true, [10, 12, 14], &[0][..]),
            (true, [10, 12, 11], &[0, 20, 40][..]),
            (false, [10, 12, 14], &[0, 40, 80][..]),
            (false, [10, 12, 11], &[0, 20, 40][..]),
        ] {
            let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
                transport_policy: IceTransportPolicy::UdpOnly,
                trickle_ice: false,
                session: if ordered {
                    SessionOptions::ordered()
                } else {
                    SessionOptions::default()
                },
                ..Default::default()
            });
            let target = Url::parse("http://127.0.0.1:8000/whep/ordered/test").unwrap();
            let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
            let mut created = client.post_sdp_offer(http, &target, None).await.unwrap();
            let (mut sink, mut rx) = client_utils::sink::frame_channel(8);
            let media =
                playback::new(&mut sink, &client.config.session, true, &client.tap).unwrap();
            let now = time::Instant::now().into_std();
            let mut session = build_mock_session(
                now,
                &client,
                SessionRole::WhepPlay,
                true,
                &WebRtcCertificate::generate().unwrap(),
                ("peerufrag", "peerPassword12345678901234"),
                media,
            );
            session.engine.queue_whep_vp8_close(now, &seqs);
            let result = session.drive(&client, &mut created.resource).await;
            let unrepaired = seqs[2] == 14;
            if ordered && unrepaired {
                assert!(matches!(
                    result.unwrap_err(),
                    WebRtcClientError::RtpFormat(RtpError::IncompleteAccessUnit(
                        ReassemblyError::SequenceGap {
                            expected: 11,
                            received: 12
                        }
                    ))
                ));
            } else {
                let report = result.unwrap();
                let events = if unrepaired { 2 } else { 0 };
                assert_eq!(report.rtp_sequence_gaps, events);
                assert_eq!(report.audio_rtp_gaps, RtpGapSummary::default());
                assert_eq!(
                    report.video_rtp_gaps,
                    RtpGapSummary {
                        events,
                        last: unrepaired.then_some(RtpSequenceGap {
                            expected: 13,
                            received: 14,
                        }),
                    }
                );
            }
            let mut pts = Vec::new();
            while let Ok(item) = rx.try_recv() {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    pts.push(item.frame.get_presentation_timestamp_ms());
                }
            }
            assert_eq!(pts, expected);
            created.resource.close().await;
        }
    }

    async fn queue_blocked_prefix(media: &mut impl Media) {
        use client_utils::sink::SequencedMediaFrame;

        // Frame 0 is waiting in poll_flush, frame 1 has not been submitted.
        for frame_seq in 0..2 {
            let item = SequencedMediaFrame {
                frame_seq,
                received_at: time::Instant::now().into_std(),
                frame: MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Default::default(),
                },
            };
            media
                .on_event(WebRtcClientEvent::MediaFrame(Box::new(item)))
                .unwrap();
        }
        assert!(matches!(
            media.drive_media().await.unwrap(),
            MediaAction::Continue
        ));
        assert!(media.drive_media().now_or_never().is_none());
    }

    fn select_tcp_without_writer(engine: &mut WebRtcClientEngine<Arc<Mutex<NoopTap>>>) {
        use stun_formats::{
            attributes::{
                rfc8445::{IceControlled, Priority},
                rfc8489::Username,
            },
            builder::Signing,
            header::TransactionId,
            message::Message as StunMessage,
            methods::StunMethod,
        };

        // An authenticated check selects this path and queues a response.
        // Its writer has disappeared by the time the session flushes it.
        let now = time::Instant::now().into_std();
        let peer = "127.0.0.1:51001".parse().unwrap();
        engine
            .register_tcp_active_connection(now, 7, "127.0.0.1:51000".parse().unwrap(), peer)
            .unwrap();
        let request = StunMessage::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username(format!(
                "{}:{}",
                engine.ice().local_ufrag(),
                engine.negotiated().remote_ufrag
            )))
            .unwrap()
            .attr(&Priority(0x6e00_1eff))
            .unwrap()
            .attr(&IceControlled(42))
            .unwrap()
            .finish(Signing::fingerprint().with_short_term_integrity(engine.ice().local_pwd()))
            .unwrap()
            .encode()
            .unwrap();
        engine
            .handle_packet(now, TransportId::Tcp(7), peer, &request)
            .unwrap();
        assert_eq!(
            engine.ice().selected_route(),
            Some((TransportId::Tcp(7), peer))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn whep_drains_once_and_preserves_patch_or_write_failure_under_backpressure() {
        use client_utils::sink::{SequencedMediaFrame, SessionOptions};
        use media_core::delivery::DeliveryPolicy;
        use tokio::sync::oneshot;
        use yams_diagnostics::testing::LogBuffer;

        enum Release {
            Deliver,
            Fail,
            Expire,
            Stop,
            Cancel,
        }

        for (tcp_closed, release) in [
            (true, Release::Deliver),
            (false, Release::Deliver),
            (false, Release::Fail),
            (false, Release::Expire),
            (false, Release::Stop),
            (false, Release::Cancel),
        ] {
            let logs = LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(logs.writer())
                .finish();
            let _guard = yams_diagnostics::testing::set_default!(subscriber);
            let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
                transport_policy: IceTransportPolicy::TcpOnly,
                trickle_ice: false,
                session: SessionOptions::ordered(),
                ..Default::default()
            });
            let target = Url::parse("http://127.0.0.1:8000/whep/live/test").unwrap();
            let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
            let mut created = client.post_sdp_offer(http, &target, None).await.unwrap();

            let (resume, blocked) = oneshot::channel::<ClientUtilsResult<()>>();
            let (done, mut committed) = mpsc::unbounded_channel();
            let mut sink = Box::pin(futures::sink::unfold(
                (Some(blocked), done),
                |(gate, done), frame: SequencedMediaFrame| async move {
                    if let Some(gate) = gate {
                        gate.await.unwrap()?;
                    }
                    done.send(frame.frame_seq).unwrap();
                    Ok::<_, ClientUtilsError>((None, done))
                },
            ));
            let now = time::Instant::now().into_std();
            let mut media =
                playback::new(&mut sink, &client.config.session, false, &client.tap).unwrap();
            queue_blocked_prefix(&mut media).await;
            let mut session = build_mock_session(
                now,
                &client,
                SessionRole::WhepPlay,
                true,
                &WebRtcCertificate::generate().unwrap(),
                ("peerufrag", "peerPassword12345678901234"),
                media,
            );
            let (control, rx) = mpsc::channel(1);
            if tcp_closed {
                select_tcp_without_writer(&mut session.engine);
            } else {
                control
                    .try_send(ClientControl::SelectLayer("layer".into()).into())
                    .unwrap();
            }
            session.controls = Inbox::new(Some(rx));
            {
                tokio::task::yield_now().await;
                let drive = session.drive(&client, &mut created.resource);
                tokio::pin!(drive);
                // Both the failed flush and this mock PATCH finish synchronously.
                // The only outstanding operation is the prefix waiting on the gate.
                assert!(futures::poll!(&mut drive).is_pending());
                assert_eq!(control.capacity(), 1);
                match release {
                    Release::Deliver => resume.send(Ok(())).unwrap(),
                    Release::Fail => resume
                        .send(Err(ClientUtilsError::Io(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "PRIVATE_SINK",
                        ))))
                        .unwrap(),
                    Release::Expire => {
                        time::advance(DeliveryPolicy::DEFAULT_ORDERED_STALL_TIMEOUT).await
                    }
                    Release::Stop => control.try_send(ClientControl::Stop.into()).unwrap(),
                    Release::Cancel => client.config.session.cancellation.cancel(),
                }
                let error = time::timeout(Duration::from_millis(10), drive)
                    .await
                    .expect("delivery did not settle promptly")
                    .unwrap_err();
                if tcp_closed {
                    assert!(matches!(error, WebRtcClientError::Write(_)));
                    assert!(matches!(
                        yams_diagnostics::find_source::<WriteError>(&error),
                        Some(WriteError::Closed)
                    ));
                    let report = yams_diagnostics::DiagnosticReport::capture(&error);
                    assert_eq!(report.code(), "tcp_writer_closed");
                    assert_eq!(report.frames()[0].operation(), "webrtc.reconcile_tcp");
                } else {
                    assert!(matches!(
                        error,
                        WebRtcClientError::UnexpectedHttpStatus { status: 412 }
                    ));
                }
            }
            if matches!(release, Release::Deliver) {
                assert_eq!(committed.try_recv().unwrap(), 0);
                assert_eq!(committed.try_recv().unwrap(), 1);
            }
            assert!(committed.try_recv().is_err());
            created.resource.close().await;
            let text = logs.contents();
            let secondary = match release {
                Release::Fail => Some("io.broken_pipe"),
                Release::Expire => Some("client.delivery_timeout"),
                _ => None,
            };
            assert_eq!(
                text.matches("whep.drain").count(),
                usize::from(secondary.is_some()),
                "{text}"
            );
            if let Some(code) = secondary {
                assert!(text.contains(code), "{text}");
            }
            assert!(!text.contains("PRIVATE_"));
        }
    }

    #[tokio::test]
    async fn only_an_already_queued_stop_wins_a_simultaneous_stream_eof() {
        let write = |error| WebRtcClientError::Write(yams_diagnostics::ContextError::new(error));
        let (tx, rx) = mpsc::channel(2);
        let mut inbox = Inbox::new(Some(rx));
        assert!(transport_failure(&mut inbox, write(WriteError::Closed)).is_err());
        tx.send(ClientControl::RequestKeyFrame).await.unwrap();
        tx.send(ClientControl::Stop).await.unwrap();
        assert!(transport_failure(&mut inbox, write(WriteError::Closed)).is_err());
        assert!(transport_failure(&mut inbox, write(WriteError::Full)).is_err());
        transport_failure(&mut inbox, write(WriteError::Closed)).unwrap();
        tx.send(ClientControl::Stop).await.unwrap();
        assert!(transport_failure(&mut inbox, write(WriteError::TunnelFull)).is_err());
        transport_failure(&mut inbox, write(WriteError::TunnelClosed)).unwrap();
        drop(tx);
        assert!(transport_failure(&mut inbox, write(WriteError::Closed)).is_err());
        assert!(transport_failure(&mut inbox, write(WriteError::TunnelClosed)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn progressing_publication_is_not_limited_by_total_drain_time() {
        let mut controls = Inbox::<ClientControl>::new(None);
        drain_until_stop(&mut controls, async {
            time::sleep(Duration::from_secs(8)).await;
            Ok::<(), WebRtcClientError>(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stop_interrupts_a_blocked_publication_drain() {
        let (tx, rx) = mpsc::channel(1);
        let mut controls = Inbox::new(Some(rx));
        let drain = async {
            tx.send(ClientControl::Stop).await.unwrap();
            pending::<WebRtcClientResult<()>>().await
        };
        time::timeout(
            Duration::from_secs(1),
            drain_until_stop(&mut controls, drain),
        )
        .await
        .expect("Stop waited for the writer deadline")
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn whip_unestablished_ice_fails_with_timeout_instead_of_returning_ok() {
        let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
            transport_policy: IceTransportPolicy::TcpOnly,
            ice_timeout: Duration::from_millis(300),
            ..Default::default()
        });
        let (_tx, rx) = mpsc::channel(1);
        let err = client
            .push_with_spec(
                "http://127.0.0.1:8000/whip/live/test",
                WhipPublishSpec {
                    video_codec: Some(RtpVideoCodec::Vp8),
                    ..Default::default()
                },
                rx,
                None,
            )
            .await
            .expect_err("unestablished ICE must not succeed");
        assert!(
            matches!(err, WebRtcClientError::Timeout(WebRtcTimeout::IceEstablish)),
            "expected ICE establishment timeout, got {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn passive_dtls_with_established_ice_times_out_cleanly() {
        let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
            transport_policy: IceTransportPolicy::TcpOnly,
            ice_timeout: Duration::from_millis(400),
            trickle_ice: false,
            ..Default::default()
        });
        let target = Url::parse("http://127.0.0.1:8000/whip/live/dtls-stall").unwrap();
        let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
        let mut created = client.post_sdp_offer(http, &target, None).await.unwrap();

        let now = time::Instant::now().into_std();
        let local_addr: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let remote_addr: std::net::SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let mut remote_ice = IceAgent::new(
            now,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role: IceRole::Controlled,
                ..Default::default()
            },
        );
        remote_ice.add_local_host_candidates(&[remote_addr.ip()], remote_addr.port(), None);

        let peer_cert = WebRtcCertificate::generate().unwrap();
        let (_tx, rx) = mpsc::channel(1);
        let spec = WhipPublishSpec {
            video_codec: Some(RtpVideoCodec::Vp8),
            ..Default::default()
        };
        let mut session = build_mock_session(
            now,
            &client,
            SessionRole::WhipPublish,
            true,
            &peer_cert,
            (remote_ice.local_ufrag(), remote_ice.local_pwd()),
            Publication::explicit(spec, rx),
        );
        remote_ice.set_remote_credentials(
            session.engine.ice().local_ufrag().to_owned(),
            session.engine.ice().local_pwd().to_owned(),
        );
        let local_cands: Vec<_> = session.engine.ice().local_candidates().cloned().collect();
        let poll = remote_ice.add_remote_candidates(now, &local_cands);
        for tx in poll.transmits {
            session
                .engine
                .handle_packet(now, TransportId::UdpV4, remote_addr, &tx.bytes)
                .unwrap();
        }
        while let Some(reply) = session.engine.pop_transmit() {
            let out = remote_ice.handle_packet(now, TransportId::UdpV4, local_addr, &reply.bytes);
            for tx in out.poll.transmits {
                session
                    .engine
                    .handle_packet(now, TransportId::UdpV4, remote_addr, &tx.bytes)
                    .unwrap();
            }
        }
        assert!(
            session.engine.ice().selected_pair().is_some(),
            "ICE pair must be selected before testing passive DTLS stall"
        );
        assert!(!session.engine.is_srtp_ready());

        let err = session
            .drive(&client, &mut created.resource)
            .await
            .expect_err("passive DTLS stall must time out");
        assert!(
            matches!(
                err,
                WebRtcClientError::Timeout(WebRtcTimeout::DtlsHandshake)
            ),
            "expected DTLS handshake timeout, got {err:?}"
        );
        created.resource.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_returns_cancelled_error_while_stop_and_dtls_close_follow_role() {
        // 1. CancellationToken returns Err(ClientUtilsError::Cancelled), whereas Stop returns Ok(())
        let cfg = WebRtcClientConfig {
            transport_policy: IceTransportPolicy::TcpOnly,
            ice_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let cancel_token = cfg.session.cancellation.clone();
        let client = WebRtcClient::<MockHttpBackend>::with_backend(cfg);
        cancel_token.cancel();
        let (_tx, rx) = mpsc::channel(1);
        let cancel_err = client
            .push_with_spec(
                "http://127.0.0.1:8000/whip/live/cancel",
                WhipPublishSpec {
                    video_codec: Some(RtpVideoCodec::Vp8),
                    ..Default::default()
                },
                rx,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            cancel_err,
            WebRtcClientError::ClientUtils(ClientUtilsError::Cancelled)
        ));

        // 2. Peer DTLS close_notify fails WHIP publication early, but cleanly finishes WHEP playback
        for role in [SessionRole::WhipPublish, SessionRole::WhepPlay] {
            let client = WebRtcClient::<MockHttpBackend>::with_backend(WebRtcClientConfig {
                transport_policy: IceTransportPolicy::TcpOnly,
                ice_timeout: Duration::from_secs(10),
                trickle_ice: false,
                want_audio: false,
                ..Default::default()
            });
            let target = Url::parse("http://127.0.0.1:8000/webrtc/live/close-notify").unwrap();
            let http = Arc::new(HttpClient::new(client.config.http.clone(), &target).unwrap());
            let created = client.post_sdp_offer(http, &target, None).await.unwrap();

            let now = time::Instant::now().into_std();
            let peer_cert = WebRtcCertificate::generate().unwrap();
            let local_addr: std::net::SocketAddr = "127.0.0.1:51000".parse().unwrap();
            let remote_addr: std::net::SocketAddr = "127.0.0.1:51001".parse().unwrap();

            let complete_dtls_and_close = |engine: &mut WebRtcClientEngine<Arc<Mutex<NoopTap>>>| {
                engine
                    .register_tcp_active_connection(now, 1, local_addr, remote_addr)
                    .unwrap();
                while engine.pop_transmit().is_some() {}
                let mut peer_dtls =
                    webrtc_proto::dtls::DtlsSession::new_client(peer_cert.dtls_cert.clone(), now)
                        .unwrap();
                let mut to_local = peer_dtls.handle_timeout(now).unwrap().outgoing_packets;
                for _ in 0..8 {
                    for pkt in to_local.drain(..) {
                        engine
                            .handle_packet(now, TransportId::Tcp(1), remote_addr, &pkt)
                            .unwrap();
                    }
                    while let Some(tx) = engine.pop_transmit() {
                        let res = peer_dtls.handle_packet(now, &tx.bytes).unwrap();
                        to_local.extend(res.outgoing_packets);
                    }
                    if peer_dtls.is_connected() && engine.is_srtp_ready() {
                        break;
                    }
                }
                assert!(engine.is_srtp_ready());
            };

            if role == SessionRole::WhipPublish {
                let (_tx, rx) = mpsc::channel(1);
                let spec = WhipPublishSpec {
                    video_codec: Some(RtpVideoCodec::Vp8),
                    ..Default::default()
                };
                let mut session = build_mock_session(
                    now,
                    &client,
                    role,
                    true,
                    &peer_cert,
                    ("peerufrag", "peerPassword12345678901234"),
                    Publication::explicit(spec, rx),
                );
                complete_dtls_and_close(&mut session.engine);
                let err = session
                    .finish(
                        &client,
                        Ok(DriveEnd::EngineClosed(Some(CloseReason::CloseNotify))),
                    )
                    .await
                    .expect_err("WHIP must reject early server dtls_close_notify");
                assert!(matches!(err, WebRtcClientError::PeerClosed));
            } else {
                let (frame_tx, mut frame_rx) = mpsc::channel(4);
                let mut sink = client_utils::sink::TokioMpscMediaSink::new(frame_tx);
                let mut media =
                    playback::new(&mut sink, &client.config.session, false, &client.tap).unwrap();
                media
                    .on_event(WebRtcClientEvent::MediaFrame(Box::new(
                        client_utils::sink::SequencedMediaFrame {
                            frame_seq: 0,
                            received_at: now,
                            frame: MediaFrame::Metadata {
                                timestamp_nano: 0,
                                metadata: Default::default(),
                            },
                        },
                    )))
                    .unwrap();
                let mut session = build_mock_session(
                    now,
                    &client,
                    role,
                    true,
                    &peer_cert,
                    ("peerufrag", "peerPassword12345678901234"),
                    media,
                );
                complete_dtls_and_close(&mut session.engine);
                session
                    .finish(
                        &client,
                        Ok(DriveEnd::EngineClosed(Some(CloseReason::CloseNotify))),
                    )
                    .await
                    .expect("WHEP must treat peer dtls_close_notify as clean stream end");
                assert!(frame_rx.try_recv().is_ok());
            }
            created.resource.close().await;
        }
    }

    #[tokio::test]
    async fn ice_timeout_overflow_is_rejected_cleanly_before_signaling() {
        for bad in [Duration::ZERO, Duration::MAX] {
            for cfg in [
                WebRtcClientConfig {
                    transport_policy: IceTransportPolicy::TcpOnly,
                    ice_timeout: bad,
                    ..Default::default()
                },
                WebRtcClientConfig {
                    transport_policy: IceTransportPolicy::TcpOnly,
                    http: client_utils::http::HttpClientConfig {
                        connect_timeout: bad,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ] {
                let client = WebRtcClient::<MockHttpBackend>::with_backend(cfg);
                let (_tx, rx) = mpsc::channel(1);
                let err = client
                    .push_with_spec(
                        "http://127.0.0.1:8000/whip/live/overflow",
                        WhipPublishSpec {
                            video_codec: Some(RtpVideoCodec::Vp8),
                            ..Default::default()
                        },
                        rx,
                        None,
                    )
                    .await
                    .expect_err("invalid timeout must be rejected before signaling");
                assert!(
                    matches!(
                        err,
                        WebRtcClientError::ClientUtils(ClientUtilsError::InvalidTimeout)
                    ),
                    "expected InvalidTimeout, got {err:?}"
                );

                // Auto-probing `push` must also reject immediately without waiting on an idle channel.
                let (_held_tx, idle_rx) = mpsc::channel(1);
                let err = time::timeout(
                    Duration::from_millis(100),
                    client.push("http://127.0.0.1:8000/whip/live/overflow", idle_rx, None),
                )
                .await
                .expect("invalid timeout must fail before publication::probe")
                .expect_err("invalid timeout must be rejected");
                assert!(
                    matches!(
                        err,
                        WebRtcClientError::ClientUtils(ClientUtilsError::InvalidTimeout)
                    ),
                    "expected InvalidTimeout, got {err:?}"
                );
            }
        }
    }
}
