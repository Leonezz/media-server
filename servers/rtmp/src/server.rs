use std::collections::BTreeMap;

use observability::ObservabilityHub;
use stream_center::events::StreamCenterEvent;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{config::RtmpSessionConfig, obs::RtmpSessionNode};

use super::{config::RtmpServerConfig, errors::RtmpServerResult, session::RtmpSession};

#[derive(Debug)]
pub struct RtmpServer {
    config: RtmpServerConfig,
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    obs_hub: ObservabilityHub,
}

impl RtmpServer {
    pub fn new(
        config: RtmpServerConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    ) -> Self {
        Self {
            config,
            stream_center_event_sender,
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(&mut self) -> RtmpServerResult<()> {
        tracing::info!("rtmp server is running: {:?}", self.config);
        let listener =
            tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?;
        loop {
            let (tcp_stream, addr) = listener.accept().await?;
            let peer_addr = tcp_stream.peer_addr().ok().or(Some(addr));
            tracing::info!(
                "got new rtmp connection, addr: {}, peer addr: {:?}",
                addr,
                peer_addr
            );
            let session_id = Uuid::now_v7().to_string();
            let mut labels = BTreeMap::new();
            labels.insert("peer".to_owned(), addr.to_string());
            let obs_guard = self.obs_hub.register(
                &session_id,
                labels,
                RtmpSessionNode::new(peer_addr.map(|p| p.to_string()), self.config.chunk_size),
            );

            let mut session = RtmpSession::new(
                tcp_stream,
                self.stream_center_event_sender.clone(),
                RtmpSessionConfig {
                    chunk_size: self.config.chunk_size,
                    write_timeout_ms: self.config.write_timeout_ms,
                    read_timeout_ms: self.config.read_timeout_ms,
                },
            )
            .with_observability(session_id, peer_addr, obs_guard);
            tokio::spawn(async move {
                let close_reason = match session.run().await {
                    Ok(()) => {
                        tracing::info!(
                            "rtmp session successfully closed, addr: {}, peer addr: {:?}",
                            addr,
                            peer_addr
                        );
                        "graceful"
                    }
                    Err(err) => {
                        tracing::error!("{:?}", err);
                        "error"
                    }
                };
                session.log_stats().await;
                let _ = session.clean_up_with_reason(close_reason).await;
            });
        }
    }
}
