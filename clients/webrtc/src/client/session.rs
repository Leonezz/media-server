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
    sink::{ClientControl, settle_delivery},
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
    WebRtcClient, WebRtcControl, WebRtcSessionReport, WhepSignalingMode, WhipPublishSpec,
    control::{ControlQueue, Inbox, Request},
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
    fn finish(&mut self) -> impl Future<Output = ClientUtilsResult<()>> + Send {
        std::future::ready(Ok(()))
    }
    fn settle_delivery(&mut self) -> ClientUtilsResult<()> {
        Ok(())
    }
    fn frames_delivered(&self) -> u64 {
        0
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
        self.emit_sdp_tap(kind, TapDir::Tx, &offer.local_sdp);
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
        controls: Option<mpsc::Receiver<C>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        let (target, http) = self.prepare_signaling(url)?;
        // OPTIONS, POST and answer processing share a signaling deadline.
        // Keep the resource owner outside this timeout so an incomplete
        // response body still results in exactly one bounded DELETE.
        let deadline = time::Instant::now()
            .checked_add(self.config.http.connect_timeout)
            .ok_or(ClientUtilsError::InvalidTimeout)?;
        let mut controls = Inbox::new(controls);
        let Some(options_servers) = self
            .config
            .session
            .until_cancelled(controls.during_setup(
                deadline,
                Box::pin(self.discover_ice_servers(&http, &target)),
            ))
            .await?
        else {
            return Ok(WebRtcSessionReport::default());
        };
        let cert = WebRtcCertificate::generate()?;
        let mut transport = Transport::bind(&self.config)?;
        let ips = self.effective_ips_for_sockets(transport.sockets());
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
            let kind = match offer.as_ref().map(|offer| offer.role) {
                Some(SessionRole::WhipPublish) => "whip-answer",
                Some(SessionRole::WhepPlay) => "whep-answer",
                None => "whep-server-offer",
            };
            let remote_sdp = decode_sdp(&body, kind, WebRtcClientError::InvalidRemoteSdp)?;
            self.emit_sdp_tap(kind, TapDir::Rx, remote_sdp);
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
                self.emit_sdp_tap("whep-client-answer", TapDir::Tx, &answer.local_sdp);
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
                let pool = webrtc_transport::IceTunnelPool::connect(
                    ice.ice_servers(),
                    &self.config.http.tls,
                )
                .await;
                if !pool.is_empty() {
                    pool.register_on(&mut ice);
                }
                pool
            } else {
                webrtc_transport::IceTunnelPool::empty()
            };
            Ok((
                WebRtcClientEngine::new(
                    time::Instant::now().into_std(),
                    ClockAnchor::now(),
                    ice,
                    cert,
                    negotiated,
                    self.config.mtu,
                    self.tap.clone(),
                )?,
                tunnels,
            ))
        };
        let result = match self
            .config
            .session
            // Keep the SDP and ICE state out of the caller's stack while
            // the response body or server-offer PATCH is pending.
            .until_cancelled(controls.during_setup(deadline, Box::pin(negotiation)))
            .await
        {
            Ok(Some((engine, tunnels))) => {
                transport.set_tunnels(tunnels);
                Box::pin(
                    Session {
                        transport,
                        engine: Box::new(engine),
                        controls,
                        media,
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
    async fn drive<B: HttpClientBackend>(
        mut self,
        client: &WebRtcClient<B, T>,
        resource: &mut Resource<B, T>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        let input = self.drive_transport(client, resource).await;
        self.finish(client, input).await?;
        Ok(WebRtcSessionReport {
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
        let drained = client
            .config
            .session
            .until_cancelled(drain_until_stop(&mut self.controls, self.media.finish()))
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
            let request = queue.take_next(client, &mut self.transport, &mut self.engine)?;
            let idle = request.is_none();
            let exchange = Request::execute(request, client, resource);
            tokio::pin!(exchange);
            loop {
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
                let writable = self.transport.can_queue_media();
                let ready = playback || (!continuing && writable && self.engine.can_send_media());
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
                        if let Some(answer) = response? {
                            self.engine.apply_ice_restart_response(time::Instant::now().into_std(), &answer)?;
                            self.transport.configure_tcp(&client.config, &self.engine);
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
                            let drain = self.transport.finish(self.engine.ice().selected_route());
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
        Some(WriteError::Closed)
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
    use std::time::Duration;

    use client_utils::{
        http::{
            HttpEndpoint, HttpMethod, HttpRequest, HttpResponseHead, HttpStreamingUpload,
            UploadProgress,
        },
        tap::NoopTap,
        tls::ClientTlsConfig,
    };
    use rtp_formats::payload_types::RtpVideoCodec;
    use tokio_util::bytes::Bytes;
    use webrtc_proto::{
        ice::IceAgentConfig,
        negotiate::{build_whep_client_offer, build_whip_client_offer},
        transport::TransportId,
        types::IceMode,
    };

    use super::*;
    use crate::client::{
        IceTransportPolicy, WebRtcClientConfig, playback, publication::Publication,
    };

    struct MockHttpBackend;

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
    ) -> Session<NoopTap, M, ClientControl> {
        let cert = WebRtcCertificate::generate().unwrap();
        let transport = Transport::bind(&client.config).unwrap();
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
        ice.add_local_host_candidates(&["127.0.0.1".parse().unwrap()], 50000, None);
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
        let engine = WebRtcClientEngine::new(
            now,
            ClockAnchor::now(),
            ice,
            cert,
            offer,
            client.config.mtu,
            client.shared_tap(),
        )
        .unwrap();
        Session {
            transport,
            engine: Box::new(engine),
            controls: Inbox::new(None),
            media,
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
                    .try_send(ClientControl::SelectLayer("layer".into()))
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
                    Release::Stop => control.try_send(ClientControl::Stop).unwrap(),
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
    async fn only_an_already_queued_stop_wins_a_simultaneous_tcp_eof() {
        let write = |error| WebRtcClientError::Write(yams_diagnostics::ContextError::new(error));
        let (tx, rx) = mpsc::channel(2);
        let mut inbox = Inbox::new(Some(rx));
        assert!(transport_failure(&mut inbox, write(WriteError::Closed)).is_err());
        tx.send(ClientControl::RequestKeyFrame).await.unwrap();
        tx.send(ClientControl::Stop).await.unwrap();
        assert!(transport_failure(&mut inbox, write(WriteError::Closed)).is_err());
        assert!(transport_failure(&mut inbox, write(WriteError::Full)).is_err());
        transport_failure(&mut inbox, write(WriteError::Closed)).unwrap();
        drop(tx);
        assert!(transport_failure(&mut inbox, write(WriteError::Closed)).is_err());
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
