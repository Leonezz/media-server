use axum::{
    body::Body,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::httpfmp4::{obs::HttpFmp4SessionObs, session::HttpFmp4Session},
};

use super::media::Fmp4;

pub(crate) async fn serve_pull(
    State(ctx): State<HttpServerContext>,
    Fmp4(request): Fmp4,
) -> HttpServerResult<Response> {
    use futures::StreamExt;
    let grant = request.grant().clone();
    let obs =
        HttpFmp4SessionObs::register(&ctx.observability, request.payload().stream.to_string());
    let body = HttpFmp4Session::new(ctx.httpfmp4_config.clone(), ctx.stream_center, request)
        .with_observability(obs)
        .into_body_stream()
        .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "video/mp4"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        Body::from_stream(body.take_until(async move { grant.expired().await })),
    )
        .into_response())
}
