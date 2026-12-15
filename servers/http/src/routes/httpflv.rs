use axum::{
    body::Body,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::httpflv::{
        obs::HttpFlvSessionObs,
        session::{HttpFlvSession, HttpFlvSessionConfig},
    },
};

use super::media::Flv;

pub(crate) async fn serve(
    State(ctx): State<HttpServerContext>,
    Flv(request, mode): Flv,
) -> HttpServerResult<Response> {
    use futures::StreamExt;
    let grant = request.grant().clone();
    let chunk_size = 4_096;
    let obs = HttpFlvSessionObs::register(
        &ctx.observability,
        request.payload().stream.to_string(),
        chunk_size,
    );
    let body = HttpFlvSession::new(
        HttpFlvSessionConfig { chunk_size, mode },
        ctx.stream_center,
        request,
    )
    .with_observability(obs)
    .into_body_stream()
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "video/x-flv"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        Body::from_stream(body.take_until(async move { grant.expired().await })),
    )
        .into_response())
}
