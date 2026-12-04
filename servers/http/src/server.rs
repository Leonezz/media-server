use axum::routing::{delete, get, options, post};
use server_utils::service_bus::ServiceBus;
use stream_center::events::StreamCenterEvent;
use tokio::sync::mpsc;

use crate::{config::HttpServerConfig, errors::HttpServerResult, routes};

#[derive(Clone)]
pub struct HttpServerContext {
    pub config: HttpServerConfig,
    pub stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    pub service_bus: ServiceBus,
}

pub struct HttpServer {
    context: HttpServerContext,
}

impl HttpServer {
    pub fn new(
        config: HttpServerConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
        service_bus: ServiceBus,
    ) -> Self {
        Self {
            context: HttpServerContext {
                config,
                stream_center_event_sender,
                service_bus,
            },
        }
    }

    pub fn build_router(context: HttpServerContext) -> axum::Router {
        axum::Router::new()
            .route("/rest/v1/hello", get(routes::hello::hello))
            .route(
                "/live_stream/v1/{app}/{stream}",
                get(routes::httpflv::serve),
            )
            .route(
                "/webrtc/v1/whip",
                post(routes::whip::serve_query).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whip/{app}/{stream}",
                post(routes::whip::serve_path).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whep",
                post(routes::whep::serve_query).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whep/{app}/{stream}",
                post(routes::whep::serve_path).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/resource/{session_id}",
                delete(routes::whip::delete_resource)
                    .patch(routes::whip::patch_resource)
                    .options(routes::whip::cors_preflight),
            )
            .route("/webrtc/v1/{*path}", options(routes::whip::cors_preflight))
            .with_state(context)
    }

    pub async fn run(&mut self) -> HttpServerResult<()> {
        tracing::info!("http server is running, config: {:?}", self.context.config);
        let listener =
            tokio::net::TcpListener::bind((self.context.config.address, self.context.config.port))
                .await
                .unwrap();
        self.serve_with_listener(listener).await
    }

    pub async fn serve_with_listener(
        &self,
        listener: tokio::net::TcpListener,
    ) -> HttpServerResult<()> {
        let app = Self::build_router(self.context.clone());
        match axum::serve(listener, app).await {
            Ok(res) => {
                tracing::info!(
                    "http server exit successfully, config: {:?}",
                    self.context.config
                );
                tracing::debug!("http server exit res: {:?}", res);
            }
            Err(err) => {
                tracing::error!("http server exit with err: {:?}", err);
            }
        }

        Ok(())
    }
}
