use axum::{Extension, extract::State, response::Response};
use tokio_util::sync::CancellationToken;

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::httpflv::session::{HttpFlvSession, HttpFlvSessionConfig},
};

use super::media::{Flv, live_response};

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<CancellationToken>>,
    flv: Flv,
    req: axum::extract::Request,
) -> HttpServerResult<Response> {
    if super::ws::is_ws_upgrade_request(req.headers()) {
        let ws_tasks = req
            .extensions()
            .get::<crate::server::WsTasks>()
            .cloned()
            .map(Extension);
        return super::ws::serve_flv(State(ctx), shutdown, ws_tasks, flv, req).await;
    }
    let Flv(request, mode) = flv;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let session = HttpFlvSession::new(
        HttpFlvSessionConfig {
            chunk_size: ctx.httpflv_chunk_size.get(),
            mode,
        },
        ctx.stream_center,
        request,
    )
    .with_playback(ctx.playback)
    .with_observability(&ctx.observability, shutdown.as_ref());
    let session_id = session.session_id().to_owned();
    let mut body = session.into_body_stream().await?;
    body.lifetime.shutdown = shutdown;
    Ok(live_response(
        "video/x-flv",
        session_id,
        body.lifetime.clone(),
        body,
    ))
}
