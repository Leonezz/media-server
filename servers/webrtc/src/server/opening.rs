//! Bounded, cancellable WHIP and WHEP setup. These futures borrow the server
//! configuration but never own or mutate packet routing tables.
use std::{
    collections::HashSet,
    net::IpAddr,
    time::{Duration, Instant},
};

use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use rand::Rng;
use server_utils::{
    contracts::webrtc::{
        IceMode, WebRtcSignalingError, WhepPlayRequest, WhepPlayResponse, WhipPublishRequest,
        WhipPublishResponse,
    },
    service_bus::{ServiceCall, ServiceRequest},
};
use stream_center::{
    errors::StreamCenterError,
    events::{EndpointInfo, StreamCenterEvent, StreamTrackIds, TrackState},
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{
    sync::{mpsc, oneshot},
    time,
};
use uuid::Uuid;
use webrtc_formats::sdp_extension::rfc8830::Msid;

use super::{WebRtcServer, routes::SessionRoutes};
use crate::{
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::{
        NegotiateParams, NegotiatedSession, SessionRole, WhepMsidConfig, WhepOfferParams,
        generate_whep_offer, negotiate_sdp,
    },
    obs::WebRtcSessionObs,
    session::{SessionCommand, SessionNotify, StreamHandle, WebRtcSession},
    transport::BoundUdpSockets,
};

const MAX_PENDING_OPENS: usize = 64;
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_QUEUE_CAPACITY: usize = 512;

pub(super) struct ReadySession {
    pub session_id: String,
    pub local_ufrag: String,
    pub cmd_tx: mpsc::Sender<SessionCommand>,
    pub session: WebRtcSession,
}

type Completion = (u32, Option<Box<ReadySession>>);

#[derive(Default)]
pub(super) struct PendingOpens<'a> {
    pending: FuturesUnordered<BoxFuture<'a, Completion>>,
    tags: HashSet<u32>,
}

impl<'a> PendingOpens<'a> {
    pub fn start<R, T, F>(
        &mut self,
        routes: &SessionRoutes,
        call: ServiceCall<R>,
        prepare: impl FnOnce(R, u32) -> F,
    ) where
        R: ServiceRequest<Response = Result<T, WebRtcSignalingError>>,
        T: Send + 'static,
        F: Future<Output = WebRtcServerResult<(Box<ReadySession>, T)>> + Send + 'a,
    {
        let (request, mut responder) = call.into_parts();
        if responder.is_closed() {
            return;
        }
        if self.pending.len() >= MAX_PENDING_OPENS {
            let _ = responder.send(Err(WebRtcSignalingError::Internal(
                "too many pending WebRTC sessions".into(),
            )));
            return;
        }
        // STUN transaction tags must be unique among both live and opening peers.
        let tag = loop {
            let tag = rand::rng().random::<u32>();
            if tag != 0 && !routes.has_tag(tag) && self.tags.insert(tag) {
                break tag;
            }
        };
        let opening = prepare(request, tag);
        self.pending.push(Box::pin(async move {
            let result = tokio::select! {
                biased;
                _ = responder.closed() => return (tag, None),
                result = time::timeout(OPEN_TIMEOUT, opening) => result,
            };
            let err = match result {
                Ok(Ok((ready, reply))) => {
                    // The dispatcher polls this future and installs routes before
                    // reading another command. Dropping an orphan releases its
                    // publisher channel or its RAII subscription.
                    let accepted = responder.send(Ok(reply)).is_ok();
                    return (tag, accepted.then_some(ready));
                }
                Ok(Err(err)) => map_server_error_to_signaling(err),
                Err(_) => WebRtcSignalingError::Internal("WebRTC session setup timed out".into()),
            };
            let _ = responder.send(Err(err));
            (tag, None)
        }));
    }

    pub async fn next(&mut self) -> (u32, Box<ReadySession>) {
        while let Some((tag, ready)) = self.pending.next().await {
            self.tags.remove(&tag);
            if let Some(session) = ready {
                return (tag, session);
            }
        }
        std::future::pending().await
    }
}

pub(super) struct SessionFactory<'a> {
    pub server: &'a WebRtcServer,
    pub candidate_ips: &'a [IpAddr],
    pub udp_sockets: &'a BoundUdpSockets,
    pub tcp_port: Option<u16>,
    pub notify_tx: mpsc::UnboundedSender<SessionNotify>,
}

impl SessionFactory<'_> {
    fn new_session_ice(&self, offer: Option<&str>, session_tag: u32) -> IceAgent {
        // Full ICE controls when offering or answering an ICE-Lite peer.
        let initial_role = if self.server.config.ice_mode == IceMode::Full
            && offer.is_none_or(sdp_contains_ice_lite)
        {
            IceRole::Controlling
        } else {
            IceRole::Controlled
        };
        let consent_timeout = Duration::from_millis(self.server.config.ice_timeout_ms);
        let mut ice = IceAgent::new(
            Instant::now(),
            IceAgentConfig {
                mode: self.server.config.ice_mode,
                initial_role,
                session_tag,
                establish_timeout: consent_timeout.min(Duration::from_secs(15)),
                consent_timeout,
                ice_servers: self.server.resolved_ice_servers.clone(),
            },
        );
        ice.add_local_host_candidates(self.candidate_ips, self.udp_sockets.port, self.tcp_port);
        ice
    }

    fn build(
        &self,
        session_id: String,
        stream_id: StreamIdentifier,
        mut ice: IceAgent,
        negotiated: NegotiatedSession,
        handle: StreamHandle,
    ) -> WebRtcServerResult<Box<ReadySession>> {
        ice.set_remote_credentials(
            negotiated.remote_ufrag.clone(),
            negotiated.remote_pwd.clone(),
        );
        let local_ufrag = ice.local_ufrag().to_owned();
        let session_obs = WebRtcSessionObs::register(
            &self.server.obs_hub,
            session_id.clone(),
            stream_id.to_string(),
            self.server.config.ice_mode,
            ice.role(),
            local_ufrag.clone(),
            &negotiated,
            self.candidate_ips,
            self.udp_sockets.port,
        );
        let (cmd_tx, cmd_rx) = mpsc::channel(SESSION_QUEUE_CAPACITY);
        let session = WebRtcSession::new(
            session_id.clone(),
            stream_id,
            ice,
            self.server.cert.dtls_cert.clone(),
            negotiated,
            self.udp_sockets.clone(),
            self.server.stream_center_tx.clone(),
            self.notify_tx.clone(),
            cmd_rx,
            handle,
            session_obs,
        )?;
        Ok(Box::new(ReadySession {
            session_id,
            local_ufrag,
            cmd_tx,
            session,
        }))
    }

    pub async fn publish(
        &self,
        req: WhipPublishRequest,
        tag: u32,
    ) -> WebRtcServerResult<(Box<ReadySession>, WhipPublishResponse)> {
        let stream_id = StreamIdentifier {
            app: req.app,
            stream_name: req.stream_name,
        };

        let ice = self.new_session_ice(Some(&req.offer_sdp), tag);

        let negotiated = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &req.offer_sdp,
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &self.server.cert.sha256_fingerprint,
            candidate_ips: self.candidate_ips,
            udp_port: self.udp_sockets.port,
            tcp_port: self.tcp_port,
            ice_mode: self.server.config.ice_mode,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })?;

        let session_id = Uuid::new_v4().to_string();
        let track_ids = StreamTrackIds {
            complete: true,
            announced_audio_codec: negotiated
                .audio
                .as_ref()
                .map(|_| codec_common::audio::AudioCodecCommon::OPUS),
            video_msids: negotiated
                .video
                .as_ref()
                .map(|t| {
                    t.msids
                        .iter()
                        .map(|m| (m.id.clone(), m.appdata.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            audio_msids: negotiated
                .audio
                .as_ref()
                .map(|t| {
                    t.msids
                        .iter()
                        .map(|m| (m.id.clone(), m.appdata.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            simulcast_rids: negotiated
                .video
                .as_ref()
                .map(|t| t.simulcast_layers.iter().map(|l| l.rid.clone()).collect())
                .unwrap_or_default(),
            announced_video_codec: negotiated
                .video
                .as_ref()
                .map(|t| codec_common::video::VideoCodecCommon::from(t.codec)),
        };

        let (res_tx, res_rx) = oneshot::channel();
        self.server
            .stream_center_tx
            .send(StreamCenterEvent::Publish {
                protocol: PublishProtocol::WebRTC,
                stream_id: stream_id.clone(),
                endpoint: EndpointInfo::new(Some(session_id.clone()), None),
                track_ids: Box::new(track_ids),
                context: req.query_params,
                result_sender: res_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let pub_resp = res_rx.await.map_err(|_| {
            WebRtcServerError::Ice("stream center publish response dropped".into())
        })??;

        let reply = WhipPublishResponse {
            session_id: session_id.clone(),
            answer_sdp: negotiated.answer_sdp.clone(),
            etag: ice.local_ufrag().to_owned(),
        };
        let ready = self.build(
            session_id,
            stream_id,
            ice,
            negotiated,
            StreamHandle::Publish(pub_resp),
        )?;
        Ok((ready, reply))
    }

    pub async fn play(
        &self,
        req: WhepPlayRequest,
        tag: u32,
    ) -> WebRtcServerResult<(Box<ReadySession>, WhepPlayResponse)> {
        let stream_id = StreamIdentifier {
            app: req.app,
            stream_name: req.stream_name,
        };

        let (desc_tx, desc_rx) = oneshot::channel();
        self.server
            .stream_center_tx
            .send(StreamCenterEvent::Describe {
                stream_id: stream_id.clone(),
                result_sender: desc_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let desc = desc_rx
            .await
            .map_err(|_| WebRtcServerError::Ice("stream center describe dropped".into()))??;

        let session_id = Uuid::new_v4().to_string();

        let ice = self.new_session_ice(req.offer_sdp.as_deref(), tag);

        let options = stream_center::stream_source::ParsedContext::from(&req.query_params);
        let video = desc.snapshot.for_layer(options.preferred_layer.as_deref());
        let audio = desc.snapshot.audio;
        // WHEP cannot change the advertised codecs after the offer. Restrict the
        // plan to observed or signaled tracks and let an early caller retry.
        let has_video = !options.audio_only
            && video.codec().is_some_and(|codec| {
                rtp_formats::payload_types::RtpVideoCodec::try_from(codec).is_ok()
            });
        let has_audio = !options.video_only
            && audio.codec() == Some(codec_common::audio::AudioCodecCommon::OPUS);
        if !has_video && !has_audio {
            return Err(WebRtcServerError::Negotiation(
                "no compatible source tracks available".into(),
            ));
        }

        let whep_msid = WhepMsidConfig {
            default_stream_id: Some(format!("{}-{}", stream_id.app, stream_id.stream_name)),
            video_msids: desc
                .track_ids
                .video_msids
                .into_iter()
                .map(|(id, appdata)| Msid::new(id, appdata))
                .collect(),
            audio_msids: desc
                .track_ids
                .audio_msids
                .into_iter()
                .map(|(id, appdata)| Msid::new(id, appdata))
                .collect(),
            preferred_video_codec: video.codec(),
        };

        let negotiated = match req.offer_sdp.as_deref() {
            Some(offer_sdp) => negotiate_sdp(NegotiateParams {
                role: SessionRole::WhepPlay,
                offer_sdp,
                local_ufrag: ice.local_ufrag(),
                local_pwd: ice.local_pwd(),
                cert_fingerprint: &self.server.cert.sha256_fingerprint,
                candidate_ips: self.candidate_ips,
                udp_port: self.udp_sockets.port,
                tcp_port: self.tcp_port,
                ice_mode: self.server.config.ice_mode,
                has_video,
                has_audio,
                whep_msid,
            })?,
            None => generate_whep_offer(WhepOfferParams {
                local_ufrag: ice.local_ufrag(),
                local_pwd: ice.local_pwd(),
                cert_fingerprint: &self.server.cert.sha256_fingerprint,
                candidate_ips: self.candidate_ips,
                udp_port: self.udp_sockets.port,
                tcp_port: self.tcp_port,
                ice_mode: self.server.config.ice_mode,
                has_video,
                has_audio,
                whep_msid,
            })?,
        };

        // Do not allocate a subscriber until negotiation succeeds. A change of
        // publication or decoder during negotiation invalidates the advertised SDP.
        let mut context = req.query_params;
        if negotiated.audio.is_none() {
            context.insert("videoOnly".into(), String::new());
        }
        if negotiated.video.is_none() {
            context.insert("audioOnly".into(), String::new());
        }
        let (sub_tx, sub_rx) = oneshot::channel();
        self.server
            .stream_center_tx
            .send(StreamCenterEvent::Subscribe {
                stream_id: stream_id.clone(),
                protocol: PlayProtocol::WebRTC,
                endpoint: EndpointInfo::new(Some(session_id.clone()), None),
                context,
                result_sender: sub_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let sub_resp = sub_rx
            .await
            .map_err(|_| WebRtcServerError::Ice("stream center subscribe dropped".into()))??;

        let selected = sub_resp.selected_layer.as_deref();
        let latest_video = sub_resp.snapshot.for_layer(selected);
        let described_video = desc.snapshot.for_layer(selected);
        if sub_resp.snapshot.publication_id != desc.snapshot.publication_id
            || (negotiated.video.is_some()
                && (!track_matches_offer(described_video, latest_video)
                    || video.codec() != latest_video.codec()))
            || (negotiated.audio.is_some() && !track_matches_offer(audio, sub_resp.snapshot.audio))
        {
            return Err(WebRtcServerError::Negotiation(
                "stream changed during negotiation, retry playback".into(),
            ));
        }

        let reply = WhepPlayResponse {
            session_id: session_id.clone(),
            sdp: negotiated.answer_sdp.clone(),
            etag: ice.local_ufrag().to_owned(),
            has_simulcast: !sub_resp.available_layers.is_empty(),
        };
        let ready = self.build(
            session_id,
            stream_id,
            ice,
            negotiated,
            StreamHandle::Subscribe(Box::new(sub_resp)),
        )?;
        Ok((ready, reply))
    }
}

/// WHIP signals the codec before the first decoder config reaches the source.
/// That first header confirms the advertised codec. Later replacements invalidate it.
fn track_matches_offer<C: PartialEq>(offered: TrackState<C>, current: TrackState<C>) -> bool {
    matches!(
        (offered, current),
        (
            TrackState::Present { codec, revision },
            TrackState::Present { codec: actual, revision: latest }
        ) if codec == actual && (revision == latest || (revision == 0 && latest == 1))
    )
}

fn sdp_contains_ice_lite(sdp: &str) -> bool {
    sdp.lines().any(|line| line.trim() == "a=ice-lite")
}

fn map_server_error_to_signaling(err: WebRtcServerError) -> WebRtcSignalingError {
    match err {
        WebRtcServerError::StreamCenter(StreamCenterError::DuplicateStream(id)) => {
            WebRtcSignalingError::Conflict(format!("stream is already publishing: {id}"))
        }
        WebRtcServerError::StreamCenter(StreamCenterError::StreamNotFound(id)) => {
            WebRtcSignalingError::NotFound(format!("stream not found: {id}"))
        }
        WebRtcServerError::StreamCenter(StreamCenterError::InvalidLayer(layer)) => {
            WebRtcSignalingError::BadRequest(format!("invalid simulcast layer: {layer}"))
        }
        WebRtcServerError::SessionNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("session not found: {id}"))
        }
        WebRtcServerError::Negotiation(msg) => WebRtcSignalingError::BadRequest(msg),
        WebRtcServerError::Sdp(err) => WebRtcSignalingError::BadRequest(err.to_string()),
        other => WebRtcSignalingError::Internal(other.to_string()),
    }
}
