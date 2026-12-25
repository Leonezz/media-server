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
    Fmp4(request): Fmp4,
) -> HttpServerResult<Response> {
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
