use axum::{Extension, extract::State, response::Response};
use tokio_util::sync::CancellationToken;

use crate::{
    errors::HttpServerResult, server::HttpServerContext,
    sessions::httpfmp4::session::HttpFmp4Session,
};

use super::media::{Fmp4, live_response};

pub(crate) async fn serve_pull(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<CancellationToken>>,
    fmp4: Fmp4,
    req: axum::extract::Request,
) -> HttpServerResult<Response> {
    if super::ws::is_ws_upgrade_request(req.headers()) {
        let ws_tasks = req
            .extensions()
            .get::<crate::server::WsTasks>()
            .cloned()
            .map(Extension);
        return super::ws::serve_fmp4(State(ctx), shutdown, ws_tasks, fmp4, req).await;
    }
    let Fmp4(request) = fmp4;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let session = HttpFmp4Session::new(ctx.httpfmp4_config, ctx.stream_center, request)
        .with_playback(ctx.playback)
        .with_observability(&ctx.observability, shutdown.as_ref());
    let session_id = session.session_id().to_owned();
    let mut body = session.into_body_stream().await?;
    body.lifetime.shutdown = shutdown;
    Ok(live_response(
        "video/mp4",
        session_id,
        body.lifetime.clone(),
        body,
    ))
}
