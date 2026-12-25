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
    Flv(request, mode): Flv,
) -> HttpServerResult<Response> {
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
