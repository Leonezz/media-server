//! The shared WHIP/WHEP session loop. The media endpoint controls only media
//! input, output and keyframe callbacks. Both roles drive the same transport.
use std::{
    future::pending,
    sync::{Arc, Mutex},
    time::Instant,
};

use client_utils::{
    http::{HttpClient, HttpClientBackend, HttpClientConnection},
    sink::ClientControl,
    tap::{TapDir, WireTap},
};
use media_core::MediaFrame;
use rtp_session::clock::ClockAnchor;
use tokio::{sync::mpsc, time};
use url::Url;
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use webrtc_proto::{
    cert::WebRtcCertificate,
    ice::{IceAgent, IceRole},
    negotiate::{
        ClientNegotiatedSession, SessionRole, WhepClientAnswerParams, WhepClientOfferParams,
        WhipClientOfferParams, apply_client_offer_answer, build_whep_client_offer,
        build_whip_client_offer, negotiate_whep_server_offer_as_client,
    },
};

use super::{
    WebRtcClient, WebRtcControl, WhepSignalingMode, WhipPublishSpec,
    control::{ControlQueue, Inbox, Request},
    signaling::{Created, MAX_SIGNALING_BODY_BYTES, Resource},
    transport::{Transport, selected_route},
};
use crate::{
    engine::{WebRtcClientEngine, WebRtcClientEvent},
    errors::{WebRtcClientError, WebRtcClientResult},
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
    fn finish(&mut self) -> impl Future<Output = WebRtcClientResult<()>> + Send {
        std::future::ready(Ok(()))
    }
}

struct Session<T: WireTap, M, C> {
    transport: Transport,
    engine: WebRtcClientEngine<Arc<Mutex<T>>>,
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
        let (kind, offer) = if let Some(spec) = publish {
            (
                "whip-offer",
                build_whip_client_offer(WhipClientOfferParams {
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
                })?,
            )
        } else if self.config.whep_mode == WhepSignalingMode::ClientOffer {
            (
                "whep-offer",
                build_whep_client_offer(WhepClientOfferParams {
                    local_ufrag: ice.local_ufrag(),
                    local_pwd: ice.local_pwd(),
                    cert_fingerprint: &cert.sha256_fingerprint,
                    local_candidates: candidates,
                    want_video: self.config.want_video,
                    want_audio: self.config.want_audio,
                    preferred_video_codec: self.config.preferred_video_codec,
                    enable_trickle: self.config.trickle_ice,
                })?,
            )
        } else {
            return Ok(None);
        };
        self.emit_sdp_tap(kind, TapDir::Tx, &offer.local_sdp);
        Ok(Some(offer))
    }

    pub(super) async fn run_session<M: Media, C: Into<WebRtcControl> + Send>(
        &self,
        url: &str,
        media: M,
        controls: Option<mpsc::Receiver<C>>,
    ) -> WebRtcClientResult<()> {
        let target = Url::parse(url)?;
        let http = Arc::new(HttpClient::<B>::new(self.config.http.clone(), &target)?);
        // OPTIONS, POST and answer processing share a signaling deadline.
        // Keep the resource owner outside this timeout so an incomplete
        // response body still results in exactly one bounded DELETE.
        let deadline = time::Instant::now()
            .checked_add(self.config.http.connect_timeout)
            .ok_or(WebRtcClientError::Timeout("signaling"))?;
        let mut controls = Inbox::new(controls);
        let Some(options_servers) = self
            .config
            .session
            .until_cancelled(
                controls.during_setup(deadline, self.discover_ice_servers(&http, &target)),
            )
            .await?
        else {
            return Ok(());
        };
        let cert = WebRtcCertificate::generate()?;
        let transport = Transport::bind(&self.config)?;
        let ips = self.effective_ips_for_sockets(transport.sockets());
        let mut ice = self.build_initial_ice_agent(
            Instant::now(),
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
                self.post_sdp_offer(
                    http,
                    &target,
                    offer.as_ref().map(|s| (s.role, s.local_sdp.as_str())),
                ),
            ))
            .await?
        else {
            return Ok(());
        };

        // All fallible work after POST shares one teardown path, including
        // response decoding, server-offer PATCH, transport setup and media I/O.
        let negotiation = async {
            let body = response.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
            drop(response);
            let remote_sdp = String::from_utf8_lossy(&body);
            let negotiated = if let Some(mut offer) = offer {
                let kind = if offer.role == SessionRole::WhipPublish {
                    "whip-answer"
                } else {
                    "whep-answer"
                };
                self.emit_sdp_tap(kind, TapDir::Rx, &remote_sdp);
                apply_client_offer_answer(&mut offer, &remote_sdp)
                    .map_err(|_| WebRtcClientError::InvalidRemoteSdp)?;
                offer
            } else {
                self.emit_sdp_tap("whep-server-offer", TapDir::Rx, &remote_sdp);
                let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
                    server_offer_sdp: &remote_sdp,
                    local_ufrag: ice.local_ufrag(),
                    local_pwd: ice.local_pwd(),
                    cert_fingerprint: &cert.sha256_fingerprint,
                    local_candidates: &candidates,
                    want_video: self.config.want_video,
                    want_audio: self.config.want_audio,
                })
                .map_err(|_| WebRtcClientError::InvalidRemoteSdp)?;
                ice.set_role(if answer.remote_ice_lite {
                    IceRole::Controlling
                } else {
                    IceRole::Controlled
                });
                self.emit_sdp_tap("whep-client-answer", TapDir::Tx, &answer.local_sdp);
                self.patch_sdp_answer(&resource, &answer.local_sdp).await?;
                answer
            };
            drop(remote_sdp);
            drop(body);
            if negotiated.video.is_none() && negotiated.audio.is_none() {
                return Err(WebRtcClientError::NoSupportedMediaTracks);
            }
            self.configure_ice_servers(&mut ice, options_servers, ice_servers)
                .await;
            WebRtcClientEngine::new(
                Instant::now(),
                ClockAnchor::now(),
                ice,
                cert,
                negotiated,
                self.config.mtu,
                self.tap.clone(),
            )
        };
        let result = match self
            .config
            .session
            // Keep the SDP and ICE state out of the caller's stack while
            // the response body or server-offer PATCH is pending.
            .until_cancelled(controls.during_setup(deadline, Box::pin(negotiation)))
            .await
        {
            Ok(Some(engine)) => {
                Session {
                    transport,
                    engine,
                    controls,
                    media,
                }
                .drive(self, &mut resource)
                .await
            }
            Ok(None) => Ok(()),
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
    ) -> WebRtcClientResult<()> {
        self.media.prefeed(&mut self.engine)?;
        self.transport.configure_tcp(&client.config, &self.engine);
        let mut queue = ControlQueue::default();
        loop {
            // One HTTP request owns the ETag until completion. Re-entering the
            // inner loop must never recreate a pending PATCH or rebind twice.
            let request = queue.take_next(client, &mut self.transport, &mut self.engine)?;
            let idle = request.is_none();
            let exchange = Request::execute(request, client, resource);
            tokio::pin!(exchange);
            loop {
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
                        WebRtcClientEvent::Closed(_) => {
                            return client
                                .config
                                .session
                                .until_cancelled(self.media.finish())
                                .await;
                        }
                        event => self.media.on_event(event)?,
                    }
                }
                self.transport.flush(&mut self.engine)?;
                if self.engine.is_closed() {
                    return client
                        .config
                        .session
                        .until_cancelled(self.media.finish())
                        .await;
                }
                if idle && !queue.is_empty() {
                    break;
                }
                let deadline = self.engine.poll_timeout();
                let playback = self.media.spec().is_none();
                let continuing = self.engine.has_pending_media();
                let writable = self.transport.can_queue_media();
                let ready = playback || (!continuing && writable && self.engine.can_send_media());
                tokio::select! {
                    _=client.config.session.cancellation.cancelled()=>return Ok(()),
                    command = self.controls.next() => match command {
                        WebRtcControl::Client(ClientControl::Stop) => return Ok(()),
                        WebRtcControl::Client(ClientControl::RequestKeyFrame) => {
                            if playback {
                                self.engine.request_keyframe(Instant::now())?;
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
                    },
                    response = &mut exchange, if !idle => {
                        if let Some(answer) = response? {
                            self.engine.apply_ice_restart_response(Instant::now(), &answer)?;
                            self.transport.configure_tcp(&client.config, &self.engine);
                        }
                        break;
                    }
                    result = self.transport.receive(&mut self.engine) => result?,
                    () = std::future::ready(()), if continuing && writable => {
                        self.engine.advance_media(Instant::now())?;
                        tokio::task::yield_now().await;
                    }
                    result=self.media.drive_media(),if ready=>match result? {
                        MediaAction::Continue=>{},
                        MediaAction::RequestKeyFrame=>self.engine.request_keyframe(Instant::now())?,
                        MediaAction::Frame(frame)=>self.engine.push_media_frame(Instant::now(),*frame)?,
                        MediaAction::End if playback=>return Ok(()),
                        MediaAction::End=>return client.config.session.until_cancelled(finish_publication(&mut self.controls,self.transport.finish(selected_route(&self.engine)))).await,
                    },
                    () = sleep_until_opt(deadline) => self.engine.handle_timeout(Instant::now())?,
                }
            }
        }
    }
}

/// At WHIP EOF the selected UDP queue or TCP writer owns the write deadline.
/// Keep explicit Stop responsive without timing the sum of all writes.
async fn finish_publication<C: Into<WebRtcControl> + Send>(
    controls: &mut Inbox<C>,
    drain: impl Future<Output = WebRtcClientResult<()>>,
) -> WebRtcClientResult<()> {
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
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn progressing_publication_is_not_limited_by_total_drain_time() {
        let mut controls = Inbox::<ClientControl>::new(None);
        finish_publication(&mut controls, async {
            time::sleep(std::time::Duration::from_secs(8)).await;
            Ok(())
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
            pending().await
        };
        time::timeout(
            std::time::Duration::from_secs(1),
            finish_publication(&mut controls, drain),
        )
        .await
        .expect("Stop waited for the writer deadline")
        .unwrap();
    }
}
