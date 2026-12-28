//! Async dual-backend WebRTC WHIP (push) & WHEP (pull) client (`WebRtcClient`).
//!
//! Supports:
//! - Compile-time selectable `HyperHttpBackend` (default) and zero-`hyper` `NativeHttp1Backend`
//! - HTTP & HTTPS (`rustls` TLS 1.3) signaling with `Basic` / `Bearer` / RFC 7616 `Digest` auth
//! - RFC 9725 `OPTIONS` / `POST` `Link: <...>; rel="ice-server"` discovery (STUN `srflx` & TURN `relay`)
//! - WHEP Client-Offer (`POST application/sdp`) and WHEP Server-Offer (empty `POST` + `PATCH application/sdp`)
//! - Trickle ICE (`PATCH application/trickle-ice-sdpfrag`) & Zero-Downtime ICE Restart (with optional UDP port rebind)
//! - Single-layer & multi-layer RFC 8851/8853 Simulcast WHIP publishing + WHEP `/layer` switching
//! - Dual-Stack UDP, Full-ICE TURN Relay (`RelayOnly` or automatic), and RFC 6544 / RFC 4571 `ICE-TCP`

use std::{
    fmt,
    marker::PhantomData,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use client_utils::{
    http::{DefaultHttpBackend, HttpClientBackend, HttpClientConfig},
    sink::{ClientControl, FrameSink, PlaybackTracks, TokioMpscMediaSink},
    tap::{NoopTap, WireTap},
};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::MediaFrame;
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use tokio::sync::{mpsc, watch};
use webrtc_proto::{
    negotiate::{MediaKinds, WhipSimulcastLayerSpec},
    types::IceServerConfig,
};

use crate::errors::WebRtcClientResult;
use control::Inbox;
use publication::Publication;

mod control;
mod interfaces;
mod playback;
mod publication;
mod session;
mod signaling;
mod tcp;
#[cfg(test)]
mod tests;
mod transport;

/// A layer command can be acknowledged while the source is still waiting
/// for a new keyframe. These counters do not prove the identity of a decoded RID.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WhepLayerProgress {
    /// Local exchanges started, including an exchange interrupted by Stop.
    /// Dispatch alone does not establish that the server saw the request.
    pub started: u64,
    /// Commands confirmed by the layer resource.
    pub confirmed: u64,
    /// Confirmations followed by at least one newly assembled coded video
    /// frame flushed to the sink before the next layer response or shutdown.
    pub video_delivered: u64,
}

/// Optional feedback for a single pull. Concurrent pulls do not share state.
#[derive(Default)]
pub struct WhepPlaybackFeedback {
    /// Tracks accepted by WHEP before media delivery.
    pub tracks: Option<watch::Sender<Option<PlaybackTracks>>>,
    /// Latest fixed-layer exchange and delivery counters for this pull.
    pub fixed_layer: Option<watch::Sender<WhepLayerProgress>>,
}

/// Measured I/O summary returned when a WHIP or WHEP session completes.
///
/// - `frames_delivered`: frames (`Video`, `Audio`, and synthesized `VideoConfig` / `AudioConfig` /
///   `Metadata`) accepted and flushed by the playback `FrameSink` via `DeliveryDriver` (excludes
///   live-backlog drops, un-flushed items on `Stop`, and `SinkClosed`-rejected items).
/// - `frames_published`: negotiated `Video` and `Audio` access units completely packetized into
///   SRTP by `WebRtcClientEngine` (excludes probed-only frames, out-of-band `VideoConfig` /
///   `AudioConfig` / `Metadata`, unnegotiated tracks, and multi-batch frames interrupted by `Stop`
///   or cancellation before their final RTP batch).
/// - `bytes_received` / `bytes_sent`: actual UDP datagram and RFC 4571 framed ICE-TCP wire bytes
///   read from or written to candidate and selected media sockets (includes STUN/ICE, DTLS, TURN
///   framing, SRTP/SRTCP, and RFC 4571 2-byte length prefixes; excludes HTTP WHIP/WHEP signaling
///   and packets dropped under backpressure before socket write).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebRtcSessionReport {
    pub rtp_sync: Option<client_utils::sink::RtpSync>,
    /// Total permanent WHEP gap events across both tracks after reordering
    /// and repair. One event can span multiple missing packets.
    pub rtp_sequence_gaps: u64,
    pub audio_rtp_gaps: crate::engine::RtpGapSummary,
    pub video_rtp_gaps: crate::engine::RtpGapSummary,
    pub fixed_layer: WhepLayerProgress,
    pub auto_layer: WhepLayerProgress,
    pub selected_ice_pair: Option<crate::engine::SelectedIcePair>,
    /// Locally started restarts, including a pending or interrupted PATCH.
    /// This does not imply the request reached the server.
    pub ice_restarts_started: u64,
    /// Restart responses with valid remote credentials installed. An
    /// in-flight PATCH interrupted by Stop does not count as confirmation.
    pub ice_restarts: u64,
    /// Applied restarts with a nomination under the new ICE credentials.
    pub ice_restarts_renominated: u64,
    /// WHEP restarts followed by a newly assembled video frame flushed to
    /// the sink after both response and nomination, before the next restart.
    /// This measures delivery, not which local socket carried each fragment.
    pub ice_restarts_video_delivered: u64,
    pub offered: MediaKinds,
    pub video_codec: Option<RtpVideoCodec>,
    pub audio_codec: Option<RtpAudioCodec>,
    /// WHEP tracks that produced a complete coded access unit. Configuration
    /// events, metadata and transport bytes do not establish reception.
    pub received: MediaKinds,
    /// WHIP tracks with a complete frame packetized locally. No inference
    /// about delivery or decoding at the remote endpoint is possible.
    pub packetized: MediaKinds,
    pub frames_delivered: u64,
    pub frames_published: u64,
    pub bytes_received: u64,
    pub bytes_sent: u64,
}

impl WebRtcSessionReport {
    pub fn selected(&self) -> MediaKinds {
        MediaKinds {
            video: self.video_codec.is_some(),
            audio: self.audio_codec.is_some(),
        }
    }

    pub fn omitted(&self) -> MediaKinds {
        MediaKinds {
            video: self.offered.video && self.video_codec.is_none(),
            audio: self.offered.audio && self.audio_codec.is_none(),
        }
    }
}

/// ICE candidate gathering & transport selection policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IceTransportPolicy {
    /// Gather UDP (`host`, STUN `srflx`, TURN `relay`) and fall back to active `ICE-TCP` if no UDP path exists.
    #[default]
    UdpAndTcp,
    /// Gather and use UDP candidates only (`host`, STUN `srflx`, TURN `relay`).
    UdpOnly,
    /// Force RFC 6544 / RFC 4571 active `ICE-TCP` transport (`tcptype active` -> server `tcptype passive`).
    TcpOnly,
    /// W3C `iceTransportPolicy: "relay"` — suppress local `host` candidates and route 100% of media via TURN relay.
    RelayOnly,
}

/// WHEP SDP Offer/Answer signaling mode (`draft-ietf-wish-whep` §4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WhepSignalingMode {
    /// Standard Client-Offer WHEP: `POST` with `Content-Type: application/sdp` -> `201 Created` Answer SDP.
    #[default]
    ClientOffer,
    /// Server-Offer WHEP: empty `POST` -> `201 Created` Server Offer SDP -> `PATCH application/sdp` Client Answer.
    ServerOffer,
}

/// Extended session control commands for active WHIP/WHEP client sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebRtcControl {
    /// Standard cross-protocol control (`Stop`, `RequestKeyFrame`, `SelectLayer`).
    Client(ClientControl),
    /// Resume automatic WHEP selection. Every SelectLayer value is a literal RID.
    AutoLayer,
    /// Perform an RFC 9725 §4.2 zero-downtime ICE Restart on the current UDP socket.
    IceRestart,
    /// Bind a brand-new local ephemeral UDP port (simulating NAT rebinding / network migration)
    /// and perform an RFC 9725 §4.2 zero-downtime ICE Restart.
    RebindUdpAndRestart,
    /// Send a DataChannel message over the negotiated SCTP/DCEP association.
    SendDataChannel {
        label: String,
        protocol: String,
        payload: webrtc_proto::sctp::DataChannelPayload,
    },
}

impl From<ClientControl> for WebRtcControl {
    fn from(c: ClientControl) -> Self {
        Self::Client(c)
    }
}

/// Optional facts from the current source generation. These seed automatic
/// discovery when a replay contains only one of the already observed tracks.
#[derive(Default)]
pub struct WhipProbe {
    pub video: Option<VideoCodecCommon>,
    pub audio: Option<AudioCodecCommon>,
    /// Explicit layer restrictions, independent of codec discovery. An
    /// empty list discovers the RIDs from the source frames.
    pub simulcast_layers: Vec<WhipSimulcastLayerSpec>,
    pub keyframe_request_tx: Option<mpsc::Sender<Option<String>>>,
}

/// Explicit track & Simulcast configuration for [`WebRtcClient::push_with_spec`].
#[derive(Default)]
pub struct WhipPublishSpec {
    pub stream_id: Option<String>,
    pub video_codec: Option<RtpVideoCodec>,
    pub video_fmtp: Option<String>,
    pub simulcast_layers: Vec<WhipSimulcastLayerSpec>,
    pub audio_codec: Option<RtpAudioCodec>,
    /// Required for explicit MPEG4-GENERIC publications. Probed publications
    /// derive it from the source's AudioSpecificConfig.
    pub aac: Option<Box<webrtc_proto::negotiate::AacHbrParameters>>,
    /// Optional notification channel receiving `Some(rid)` or `None` whenever the server sends RTCP `PLI`/`FIR`.
    pub keyframe_request_tx: Option<mpsc::Sender<Option<String>>>,
}

#[derive(Clone)]
pub struct WebRtcClientConfig {
    pub session: client_utils::sink::SessionOptions,
    pub http: HttpClientConfig,
    /// A concrete address pins the ICE sockets. With an unspecified bind
    /// and no explicit candidates, resolve the signaling destination's routes.
    pub bind_address: IpAddr,
    /// A non-empty list is authoritative. A concrete bind alone advertises
    /// just that address. Automatic selection never advertises other NICs.
    pub candidate_ips: Vec<IpAddr>,
    pub ice_servers: Vec<IceServerConfig>,
    /// Issue an RFC 9725 `OPTIONS` preflight request to discover `Link: rel="ice-server"` before Offer generation.
    pub preflight_options: bool,
    pub transport_policy: IceTransportPolicy,
    pub whep_mode: WhepSignalingMode,
    /// Additional WHEP client-offer profile. Server offers carry their own ASC.
    pub whep_aac: Option<Box<webrtc_proto::negotiate::AacHbrParameters>>,
    /// Ask a YAMS WHEP origin to end a single-track session when a
    /// complementary track becomes available. The owner must reconnect.
    pub follow_whep_tracks: bool,
    pub preferred_video_codec: Option<RtpVideoCodec>,
    pub want_video: bool,
    pub want_audio: bool,
    pub enable_video_rtx: bool,
    pub enable_video_fec: bool,
    pub enable_audio_red: bool,
    pub enable_datachannel: bool,
    /// Optional bounded sink for DataChannel messages received on WHEP/WHIP sessions.
    pub data_message_tx: Option<mpsc::Sender<webrtc_proto::sctp::DataChannelMessage>>,
    pub trickle_ice: bool,
    pub ice_timeout: Duration,
    /// Maximum interval without a positive transport write while output is pending.
    pub write_timeout: Duration,
    pub mtu: usize,
}

impl fmt::Debug for WebRtcClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebRtcClientConfig")
            .field("http", &self.http)
            .field("ice_server_count", &self.ice_servers.len())
            .field("transport_policy", &self.transport_policy)
            .field("whep_mode", &self.whep_mode)
            .finish_non_exhaustive()
    }
}

impl Default for WebRtcClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            http: HttpClientConfig::default(),
            bind_address: IpAddr::from([0; 4]),
            candidate_ips: Vec::new(),
            ice_servers: Vec::new(),
            preflight_options: false,
            transport_policy: IceTransportPolicy::UdpAndTcp,
            whep_mode: WhepSignalingMode::ClientOffer,
            whep_aac: None,
            follow_whep_tracks: false,
            preferred_video_codec: None,
            want_video: true,
            want_audio: true,
            enable_video_rtx: true,
            enable_video_fec: false,
            enable_audio_red: false,
            enable_datachannel: false,
            data_message_tx: None,
            trickle_ice: true,
            ice_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(5),
            mtu: 1200,
        }
    }
}

/// Dual-backend WebRTC WHIP (push) & WHEP (pull) client with zero-cost [`WireTap`] introspection.
pub struct WebRtcClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: WebRtcClientConfig,
    backend: PhantomData<B>,
    tap: Arc<Mutex<T>>,
}

impl Default for WebRtcClient<DefaultHttpBackend, NoopTap> {
    fn default() -> Self {
        Self::new(WebRtcClientConfig::default())
    }
}

impl WebRtcClient<DefaultHttpBackend, NoopTap> {
    pub fn new(config: WebRtcClientConfig) -> Self {
        Self::with_backend(config)
    }
}

impl<B: HttpClientBackend> WebRtcClient<B, NoopTap> {
    pub fn with_backend(config: WebRtcClientConfig) -> Self {
        Self {
            config,
            backend: PhantomData,
            tap: Arc::new(Mutex::new(NoopTap)),
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> WebRtcClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> WebRtcClient<B, T2> {
        WebRtcClient {
            config: self.config,
            backend: self.backend,
            tap: Arc::new(Mutex::new(tap)),
        }
    }

    pub fn config(&self) -> &WebRtcClientConfig {
        &self.config
    }

    pub fn shared_tap(&self) -> Arc<Mutex<T>> {
        self.tap.clone()
    }

    /// Pull media from a WHEP endpoint into a `tokio::sync::mpsc::Sender<MediaFrame>` (`StreamCenter` bridge).
    pub async fn pull(
        &self,
        url: &str,
        frame_tx: mpsc::Sender<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        let mut sink = TokioMpscMediaSink::new(frame_tx);
        self.pull_into_sink(url, &mut sink, control_rx).await
    }

    /// Pull media from a WHEP endpoint into any runtime-isolated [`FrameSink`].
    pub async fn pull_into_sink<S: FrameSink>(
        &self,
        url: &str,
        sink: &mut S,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        self.run_session(
            url,
            playback::new(
                sink,
                &self.config.session,
                self.config.want_video,
                &self.tap,
            )?,
            Inbox::new(control_rx),
            None,
        )
        .await
    }

    /// Pull media from a WHEP endpoint with full [`WebRtcControl`] support (including live ICE Restart).
    pub async fn pull_with_webrtc_control<S: FrameSink>(
        &self,
        url: &str,
        sink: &mut S,
        control_rx: Option<mpsc::Receiver<WebRtcControl>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        self.pull_with_feedback(url, sink, control_rx, WhepPlaybackFeedback::default())
            .await
    }

    /// Observe track negotiation and fixed-layer progress for this playback.
    pub async fn pull_with_feedback<S: FrameSink>(
        &self,
        url: &str,
        sink: &mut S,
        control_rx: Option<mpsc::Receiver<WebRtcControl>>,
        feedback: WhepPlaybackFeedback,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        self.run_session(
            url,
            playback::new(
                sink,
                &self.config.session,
                self.config.want_video,
                &self.tap,
            )?
            .with_track_selection(feedback.tracks),
            Inbox::new(control_rx),
            feedback.fixed_layer,
        )
        .await
    }

    /// Push live `MediaFrame`s to a WHIP endpoint, automatically probing initial frames to discover
    /// video/audio codecs and optional Simulcast `video_layer()` `rid`s.
    pub async fn push(
        &self,
        url: &str,
        frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        self.push_with_probe(url, frame_rx, control_rx, WhipProbe::default())
            .await
    }

    /// Probe tracks as in [`Self::push`] and forward PLI/FIR without blocking media.
    /// A full channel suppresses new requests until the consumer catches up.
    pub async fn push_with_probe<C: Into<WebRtcControl> + Send>(
        &self,
        url: &str,
        mut frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<C>>,
        probe: WhipProbe,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        self.prepare_signaling(url)?;
        let mut controls = Inbox::new(control_rx);
        let Some((spec, buffered)) = self
            .config
            .session
            .until_cancelled(
                controls.until_stop(publication::probe_initial_whip_frames(&mut frame_rx, probe)),
            )
            .await?
        else {
            return Ok(WebRtcSessionReport::default());
        };
        self.run_session(
            url,
            Publication::probed(spec, buffered, frame_rx),
            controls,
            None,
        )
        .await
    }

    /// Push live `MediaFrame`s to a WHIP endpoint using an explicit [`WhipPublishSpec`] (e.g. 3-layer
    /// Simulcast with resolution restrictions and `PLI`/`FIR` keyframe callbacks).
    pub async fn push_with_spec(
        &self,
        url: &str,
        spec: WhipPublishSpec,
        frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<WebRtcControl>>,
    ) -> WebRtcClientResult<WebRtcSessionReport> {
        self.run_session(
            url,
            Publication::explicit(spec, frame_rx),
            Inbox::new(control_rx),
            None,
        )
        .await
    }
}
