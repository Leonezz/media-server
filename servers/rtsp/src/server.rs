use std::collections::BTreeMap;

use observability::ObservabilityHub;
use tokio::sync::mpsc::UnboundedSender;
use unified_io::tcp::TcpIO;
use uuid::Uuid;

use crate::{
    config::RtspServerConfig, errors::RtspServerResult, middleware, obs::RtspSessionNode,
    session::RtspSession,
};

#[derive(Debug)]
pub struct RtspServer {
    stream_center_event_sender: UnboundedSender<stream_center::events::StreamCenterEvent>,
    config: RtspServerConfig,
    obs_hub: ObservabilityHub,
}

impl RtspServer {
    pub fn new(
        stream_center_event_sender: UnboundedSender<stream_center::events::StreamCenterEvent>,
        config: RtspServerConfig,
    ) -> Self {
        Self {
            stream_center_event_sender,
            config,
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(&self) -> RtspServerResult<()> {
        tracing::info!("rtsp server is starting with config: {:?}", self.config);
        let listener =
            tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?;
        loop {
            let (tcp_stream, addr) = listener.accept().await?;
            tracing::info!("got new rtsp connection, peer addr: {}", addr);

            let obs_id = Uuid::now_v7().to_string();
            let mut labels = BTreeMap::new();
            labels.insert("peer".to_owned(), addr.to_string());
            let obs_guard =
                self.obs_hub
                    .register(&obs_id, labels, RtspSessionNode::new(addr.to_string()));

            let mut session = RtspSession::new(
                self.stream_center_event_sender.clone(),
                Box::pin(TcpIO::new(tcp_stream)),
                addr.to_owned(),
            )
            .with_observability(obs_id, obs_guard)
            .with_middleware(Box::new(middleware::file_dumpper::DialogFileDumpper::new(
                format!(
                    "./debug/rtsp-{}.log",
                    chrono::Local::now().format("%Y%m%d-%H%M%S")
                )
                .as_str(),
            )))
            .with_middleware(Box::new(
                middleware::response_header_appender::ResponseHeaderAppender {},
            ));
            tokio::task::spawn(async move {
                let reason = match session.run().await {
                    Ok(()) => {
                        tracing::info!("rtsp session gracefully closed, peer addr: {}", addr);
                        "graceful"
                    }
                    Err(err) => {
                        tracing::error!("rtsp session exit with error: {}", err);
                        "closed_or_eof"
                    }
                };
                session.finish_observability(reason);
            });
        }
    }
}
