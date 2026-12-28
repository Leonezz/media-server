//! Thin single-loop Tokio driver (`RtspClient`) driving [`RtspClientEngine`](crate::engine::RtspClientEngine) over TCP (`rtsp://`),
//! TLS (`rtsps://`), and per-track UDP unicast with optional negotiated RTP/RTCP multiplexing.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use client_utils::{
    sink::{ClientControl, DeliveryDriver, FrameSink, PlaybackTracks},
    tap::{NoopTap, WireTap},
    tls::ClientTlsConfig,
};
use media_core::MediaFrame;
use tokio::sync::{mpsc, watch};

use crate::{
    engine::{RtspClientEngineConfig, RtspTrackReport},
    errors::RtspClientResult,
    sdp::RtspPublishTracks,
    url::RtspTargetUrl,
};

mod publication;
mod session;
mod transport;
use publication::Publication;

#[derive(Debug, Clone)]
pub struct RtspClientConfig {
    pub session: client_utils::sink::SessionOptions,
    pub connect_timeout: Duration,
    /// Under `UdpWithTcpFallback`, maximum wait after `PLAY` with no
    /// accepted RTP packets before reconnecting over TCP Interleaved.
    pub udp_media_fallback_timeout: Duration,
    /// After discovering one track, wait this long for evidence of a second.
    /// Known tracks must provide configuration within the five-second probe budget.
    pub publish_probe_timeout: Duration,
    /// Local IPv4 interface used when joining RTSP UDP multicast groups (`0.0.0.0` = OS default).
    pub multicast_interface: std::net::Ipv4Addr,
    pub tls: ClientTlsConfig,
    pub engine: RtspClientEngineConfig,
}

impl Default for RtspClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            connect_timeout: Duration::from_secs(10),
            udp_media_fallback_timeout: Duration::from_secs(3),
            publish_probe_timeout: Duration::from_millis(60),
            multicast_interface: std::net::Ipv4Addr::UNSPECIFIED,
            tls: ClientTlsConfig::default(),
            engine: RtspClientEngineConfig::default(),
        }
    }
}

/// Why the client used the explicitly enabled UDP-to-TCP fallback.
#[derive(Debug, Clone)]
pub enum RtspUdpFallback {
    SetupRejected {
        track_index: usize,
    },
    /// The TCP retry uses a fresh connection and its own time origin.
    MediaTimeout {
        play_started_ms: u64,
        tracks: Vec<RtspTrackReport>,
    },
}

#[derive(Debug, Clone)]
pub struct RtspSessionReport {
    pub target: RtspTargetUrl,
    pub local_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    /// The peer assigned a Session token. Its value stays in the dialog.
    pub session_established: bool,
    /// A successful PLAY response, measured from control connection setup.
    /// SETUP alone never sets this value.
    pub play_started_ms: Option<u64>,
    pub tracks: Vec<RtspTrackReport>,
    pub udp_fallback: Option<RtspUdpFallback>,
    pub frames_received: u64,
    pub frames_published: u64,
    pub rtp_packets_received: u64,
    pub rtp_packets_sent: u64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
}

pub struct RtspClient<T: WireTap = NoopTap> {
    config: RtspClientConfig,
    tap: T,
}

impl Default for RtspClient<NoopTap> {
    fn default() -> Self {
        Self::new(RtspClientConfig::default())
    }
}

impl RtspClient<NoopTap> {
    pub fn new(config: RtspClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
        }
    }
}

impl<T: WireTap> RtspClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> RtspClient<T2> {
        RtspClient {
            config: self.config,
            tap,
        }
    }

    #[inline]
    pub fn config(&self) -> &RtspClientConfig {
        &self.config
    }

    /// Pull (`DESCRIBE -> SETUP -> PLAY`) a live RTSP / RTSPS stream into `sink`.
    pub async fn pull_into_sink<S: FrameSink>(
        self,
        raw_url: &str,
        sink: &mut S,
    ) -> RtspClientResult<RtspSessionReport> {
        self.pull(raw_url, sink, None).await
    }

    /// Pull (`DESCRIBE -> SETUP -> PLAY`) a live RTSP / RTSPS stream into `sink` with optional
    /// runtime [`ClientControl`] (`Stop` -> `TEARDOWN`, `RequestKeyFrame` -> RTCP `PLI`).
    pub async fn pull<S: FrameSink>(
        self,
        raw_url: &str,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let target = RtspTargetUrl::parse(raw_url)?;
        self.pull_target(target, sink, control_rx).await
    }

    pub(super) fn validate_target(&self, target: &RtspTargetUrl) -> RtspClientResult<()> {
        if target.url_credentials.is_some() && self.config.engine.auth.is_some() {
            return Err(crate::errors::RtspClientError::InvalidUrl(
                "conflicting credentials".into(),
            ));
        }
        if self.config.engine.srtp == crate::engine::RtspSrtpPolicy::Required && !target.is_tls {
            return Err(crate::errors::RtspClientError::UnsupportedTransport {
                method: "SETUP",
                detail: "SRTP SDES requires rtsps:// TLS control".to_owned(),
            });
        }
        media_core::delivery::validate_duration(self.config.connect_timeout)
            .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        Ok(())
    }

    pub async fn pull_target<S: FrameSink>(
        self,
        target: RtspTargetUrl,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        self.pull_target_with_selection(target, sink, control_rx, None)
            .await
    }

    /// Report the tracks selected by SETUP and PLAY before delivering media.
    pub async fn pull_target_with_selection<S: FrameSink>(
        self,
        target: RtspTargetUrl,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
        track_selection: Option<watch::Sender<Option<PlaybackTracks>>>,
    ) -> RtspClientResult<RtspSessionReport> {
        self.validate_target(&target)?;
        let policy = self.config.session.delivery;
        if T::ENABLED {
            // The protocol and sink must publish to the same session even
            // for taps which cannot be cloned. No shared allocation for NoopTap.
            let tap = Arc::new(Mutex::new(self.tap));
            let delivery = DeliveryDriver::new_with_tap(sink, policy, true, &tap)?
                .with_track_selection(track_selection);
            RtspClient {
                config: self.config,
                tap,
            }
            .run_session(target, delivery, control_rx)
            .await
        } else {
            let delivery =
                DeliveryDriver::new(sink, policy, true)?.with_track_selection(track_selection);
            self.run_session(target, delivery, control_rx).await
        }
    }

    /// Push (`ANNOUNCE -> SETUP;mode=RECORD -> RECORD`) live [`MediaFrame`]s from `frames_rx`,
    /// automatically probing initial [`RtspPublishTracks`] from incoming config/media frames.
    pub async fn push(
        self,
        raw_url: &str,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let target = RtspTargetUrl::parse(raw_url)?;
        self.push_target(target, frames_rx, control_rx, None).await
    }

    /// Publish using an already parsed presentation URL and its scoped credentials.
    /// Optional bounded feedback coalesces PLI/FIR requests. RTSP has no RID,
    /// so requests always target the default video track.
    pub async fn push_target(
        self,
        target: RtspTargetUrl,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
        keyframe_requests: Option<mpsc::Sender<Option<String>>>,
    ) -> RtspClientResult<RtspSessionReport> {
        self.validate_target(&target)?;

        let mut publication = self
            .config
            .session
            .setup(
                &mut control_rx,
                Publication::probe(frames_rx, self.config.publish_probe_timeout),
            )
            .await?;
        publication.keyframe_requests = keyframe_requests;
        self.run_session(target, publication, control_rx).await
    }

    /// Push (`ANNOUNCE -> SETUP;mode=RECORD -> RECORD`) with explicitly specified [`RtspPublishTracks`].
    pub async fn push_with_tracks(
        self,
        raw_url: &str,
        tracks: RtspPublishTracks,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let target = RtspTargetUrl::parse(raw_url)?;
        self.validate_target(&target)?;

        let publication = Publication::new(frames_rx, tracks);
        self.run_session(target, publication, control_rx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_session_futures_stay_bounded_for_debug_stacks() {
        const MAX_BYTES: usize = 16 * 1024;
        let (tx, mut rx) = mpsc::channel(1);
        let mut sink = client_utils::sink::TokioMpscMediaSink::new(tx);

        let pull = RtspClient::default().pull("rtsp://127.0.0.1:554/live/s", &mut sink, None);
        let pull_size = std::mem::size_of_val(&pull);
        drop(pull);

        let push = RtspClient::default().push("rtsp://127.0.0.1:554/live/s", &mut rx, None);
        let push_size = std::mem::size_of_val(&push);
        drop(push);

        for (name, size) in [("pull", pull_size), ("push", push_size)] {
            assert!(
                size <= MAX_BYTES,
                "RtspClient::{name} future is {size} bytes (limit {MAX_BYTES})"
            );
        }
    }
}
