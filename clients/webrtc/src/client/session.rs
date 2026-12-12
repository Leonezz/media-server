//! The shared WHIP/WHEP session loop. The media endpoint controls only media
//! input, output and keyframe callbacks. Both roles drive the same transport.
use std::{
    future::pending,
    sync::{Arc, Mutex},
    time::Instant,
};

use client_utils::{
    http::{HttpClientBackend, HttpClientConnection},
    sink::{ClientControl, MediaSink},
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
        ClientNegotiatedSession, WhepClientAnswerParams, WhepClientOfferParams,
        WhipClientOfferParams, apply_client_offer_answer, build_whep_client_offer,
        build_whip_client_offer, negotiate_whep_server_offer_as_client,
    },
};

use super::{
    IceTransportPolicy, WebRtcClient, WebRtcControl, WhepSignalingMode, WhipPublishSpec,
    signaling::{Created, MAX_SIGNALING_BODY_BYTES, Resource, build_trickle_sdpfrag},
    transport::Transport,
};
use crate::{
    engine::{WebRtcClientEngine, WebRtcClientEvent},
    errors::{WebRtcClientError, WebRtcClientResult},
};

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

    async fn next_frame(&mut self) -> Option<MediaFrame> {
        pending().await
    }

    async fn on_event(&mut self, event: WebRtcClientEvent) -> bool;
}

impl<S: MediaSink> Media for &mut S {
    async fn on_event(&mut self, event: WebRtcClientEvent) -> bool {
        if let WebRtcClientEvent::MediaFrame(frame) = event {
            return self.send_frame(*frame).await.is_ok();
        }
        true
    }
}

struct Session<T: WireTap, M, C> {
    transport: Transport,
    engine: WebRtcClientEngine<Arc<Mutex<T>>>,
    controls: Option<mpsc::Receiver<C>>,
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
        let options_servers = self.discover_ice_servers(&target).await?;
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
        let Created {
            mut resource,
            ice_servers,
            mut response,
        } = self
            .post_sdp_offer(&target, offer.as_ref().map(|s| s.local_sdp.as_str()))
            .await?;

        // All fallible work after POST shares one teardown path, including
        // response decoding, server-offer PATCH, transport setup and media I/O.
        let result = async {
            let body = response.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
            drop(response);
            let remote_sdp = String::from_utf8_lossy(&body);
            let negotiated = if let Some(mut offer) = offer {
                let kind = if media.spec().is_some() {
                    "whip-answer"
                } else {
                    "whep-answer"
                };
                self.emit_sdp_tap(kind, TapDir::Rx, &remote_sdp);
                apply_client_offer_answer(&mut offer, &remote_sdp)?;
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
            drop(remote_sdp);
            drop(body);
            if negotiated.video.is_none() && negotiated.audio.is_none() {
                return Err(WebRtcClientError::NoSupportedMediaTracks);
            }
            self.configure_ice_servers(&mut ice, options_servers, ice_servers)
                .await;
            let engine = WebRtcClientEngine::new(
                Instant::now(),
                ClockAnchor::now(),
                ice,
                cert,
                negotiated,
                self.config.mtu,
                self.tap.clone(),
            )?;
            Session {
                transport,
                engine,
                controls,
                media,
            }
            .drive(self, &mut resource)
            .await
        }
        .await;
        resource.close().await;
        result
    }
}

impl<T: WireTap, M: Media, C: Into<WebRtcControl> + Send> Session<T, M, C> {
    async fn drive<B: HttpClientBackend>(
        mut self,
        client: &WebRtcClient<B, T>,
        resource: &mut Resource,
    ) -> WebRtcClientResult<()> {
        self.media.prefeed(&mut self.engine)?;
        self.transport.configure_tcp(&client.config, &self.engine);
        loop {
            self.transport.flush(&mut self.engine).await;
            let mut trickle = Vec::new();
            while let Some(event) = self.engine.pop_event() {
                match event {
                    WebRtcClientEvent::TrickleLocalCandidate(candidate) => {
                        if client.config.trickle_ice {
                            trickle.push(candidate);
                        }
                    }
                    WebRtcClientEvent::Closed(_) => return Ok(()),
                    event => {
                        if !self.media.on_event(event).await {
                            return Ok(());
                        }
                    }
                }
            }
            if self.engine.is_closed() {
                return Ok(());
            }
            if !trickle.is_empty() {
                let body = build_trickle_sdpfrag(&self.engine, trickle);
                client.send_trickle_sdpfrag(resource, &body).await;
            }

            let deadline = self.engine.poll_timeout();
            let ready = self.engine.can_send_media();
            tokio::select! {
                command = recv_control(&mut self.controls) => match command {
                    WebRtcControl::Client(ClientControl::Stop) => return Ok(()),
                    WebRtcControl::Client(ClientControl::RequestKeyFrame) => {
                        if self.media.spec().is_none() {
                            self.engine.request_keyframe(Instant::now())?;
                        }
                    }
                    WebRtcControl::Client(ClientControl::SelectLayer(rid)) => {
                        if self.media.spec().is_none() {
                            client.select_whep_layer(resource, &rid).await?;
                        }
                    }
                    WebRtcControl::IceRestart | WebRtcControl::RebindUdpAndRestart => {
                        self.restart(client, resource, command == WebRtcControl::RebindUdpAndRestart).await?;
                    }
                },
                result = self.transport.receive(&mut self.engine) => result?,
                frame = self.media.next_frame(), if ready => {
                    let Some(frame) = frame else { return Ok(()) };
                    self.engine.push_media_frame(Instant::now(), frame)?;
                }
                () = sleep_until_opt(deadline) => self.engine.handle_timeout(Instant::now())?,
            }
        }
    }

    async fn restart<B: HttpClientBackend>(
        &mut self,
        client: &WebRtcClient<B, T>,
        resource: &mut Resource,
        rebind: bool,
    ) -> WebRtcClientResult<()> {
        let request = if rebind {
            if client.config.transport_policy == IceTransportPolicy::TcpOnly {
                return Ok(());
            }
            let rebound = self.transport.rebind(&client.config)?;
            let ips = client.effective_ips_for_sockets(Some(rebound));
            let port = rebound.port;
            self.engine
                .prepare_ice_restart(Instant::now(), Some((&ips, port)))
        } else {
            self.engine.prepare_ice_restart(Instant::now(), None)
        };
        let answer = client
            .exchange_ice_restart_http(resource, request.to_sdpfrag_string())
            .await?;
        self.engine
            .apply_ice_restart_response(Instant::now(), &answer)?;
        self.transport.configure_tcp(&client.config, &self.engine);
        Ok(())
    }
}

async fn recv_control<C: Into<WebRtcControl>>(
    controls: &mut Option<mpsc::Receiver<C>>,
) -> WebRtcControl {
    match controls {
        Some(rx) => rx
            .recv()
            .await
            .map(Into::into)
            .unwrap_or(WebRtcControl::Client(ClientControl::Stop)),
        None => pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => time::sleep_until(time::Instant::from_std(t)).await,
        None => pending().await,
    }
}
