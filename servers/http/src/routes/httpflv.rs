use std::collections::HashMap;

use axum::http::{HeaderMap, header};
use server_utils::{
    auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest},
    stream_properities::StreamProperties,
};

use crate::{
    errors::HttpServerError,
    server::HttpServerContext,
    sessions::httpflv::{
        obs::HttpFlvSessionObs,
        session::{HttpFlvSession, HttpFlvSessionConfig},
    },
};

fn deserialize_flexible_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct FlexibleOptBoolVisitor;

    impl<'de> serde::de::Visitor<'de> for FlexibleOptBoolVisitor {
        type Value = Option<bool>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a boolean or 0/1 query flag")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            match v {
                0 => Ok(Some(false)),
                1 => Ok(Some(true)),
                _ => Err(E::custom(format!("invalid boolean integer flag: {v}"))),
            }
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            match v.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(Some(true)),
                "false" | "0" => Ok(Some(false)),
                _ => Err(E::custom(format!(
                    "provided string was not `true`, `false`, `1`, or `0`: {v}"
                ))),
            }
        }
    }

    deserializer.deserialize_any(FlexibleOptBoolVisitor)
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct HttpFlvPullRequest {
    #[serde(
        default,
        alias = "audioOnly",
        alias = "audio_only",
        alias = "audio-only",
        deserialize_with = "deserialize_flexible_opt_bool"
    )]
    audio_only: Option<bool>,
    #[serde(
        default,
        alias = "videoOnly",
        alias = "video_only",
        alias = "video-only",
        deserialize_with = "deserialize_flexible_opt_bool"
    )]
    video_only: Option<bool>,
    #[serde(
        alias = "backtrackGopCnt",
        alias = "backtrack-gop-cnt",
        alias = "backtrack_gop_cnt"
    )]
    backtrack_gop_cnt: Option<usize>,
    #[serde(alias = "modex", alias = "modEx", alias = "mod_ex")]
    mod_ex: Option<String>,
    legacy: Option<String>,
    #[serde(flatten)]
    extra_query: HashMap<String, String>,
}

pub(crate) async fn serve(
    axum::extract::State(ctx): axum::extract::State<HttpServerContext>,
    axum::extract::Path((app, stream)): axum::extract::Path<(String, String)>,
    axum::extract::Query(params): axum::extract::Query<HttpFlvPullRequest>,
    headers: HeaderMap,
) -> impl axum::response::IntoResponse {
    tracing::info!(
        "get http flv pull request, app: {}, stream: {}, params: {:?}",
        app,
        stream,
        params
    );
    let stream_name = stream.strip_suffix(".flv").unwrap_or(&stream);
    if app.is_empty() || stream_name.is_empty() {
        return Err(HttpServerError::BadRequest(format!(
            "bad app and stream, app: {}, stream: {}",
            app, stream
        )));
    }

    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let auth_req = AuthRequest::new(AuthProtocol::HttpFlv, AuthAction::Play)
        .with_stream(app.clone(), stream_name.to_owned())
        .with_credential(AuthCredential::from_header_or_query(
            auth_header,
            &params.extra_query,
        ))
        .with_query_params(params.extra_query.clone());
    match ctx.auth.authenticate(&auth_req).await {
        AuthDecision::Allow => {}
        AuthDecision::Unauthorized { reason, challenge } => {
            HttpFlvSessionObs::on_request_status("401");
            return Err(HttpServerError::Unauthorized { reason, challenge });
        }
        AuthDecision::Forbidden { reason } => {
            HttpFlvSessionObs::on_request_status("403");
            return Err(HttpServerError::Forbidden(reason));
        }
    }

    let stream_key = format!("{app}/{stream_name}");

    let mut ctx_params = params.extra_query;
    if params.audio_only.unwrap_or(false) {
        ctx_params.insert(super::params::AUDIO_ONLY_KEY.to_owned(), String::new());
    }
    if params.video_only.unwrap_or(false) {
        ctx_params.insert(super::params::VIDEO_ONLY_KEY.to_owned(), String::new());
    }
    if let Some(cnt) = params.backtrack_gop_cnt {
        ctx_params.insert(super::params::BACKTRACK_GOP_KEY.to_owned(), cnt.to_string());
    }
    if let Some(mod_ex) = params.mod_ex {
        ctx_params.insert(super::params::MOD_EX_KEY.to_owned(), mod_ex);
    }
    if let Some(legacy) = params.legacy {
        ctx_params.insert(super::params::LEGACY_KEY.to_owned(), legacy);
    }

    let chunk_size = 4_096;
    let session_obs = HttpFlvSessionObs::register(&ctx.observability, stream_key, chunk_size);

    let session = HttpFlvSession::new(
        HttpFlvSessionConfig { chunk_size },
        ctx.stream_center.clone(),
        StreamProperties {
            app,
            stream_name: stream_name.to_owned(),
            stream_context: ctx_params,
        },
    )
    .with_observability(session_obs);

    let body_stream = match session.into_body_stream().await {
        Ok(resp) => resp,
        Err(err) => {
            let err = HttpServerError::from(err);
            HttpFlvSessionObs::on_request_status(match &err {
                HttpServerError::NotFound(_) => "404",
                HttpServerError::BadRequest(_) => "400",
                HttpServerError::ServiceUnavailable => "503",
                _ => "500",
            });
            return Err(err);
        }
    };
    HttpFlvSessionObs::on_request_status("200");

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "video/x-flv")
        .header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(axum::body::Body::from_stream(body_stream).into_data_stream())
        .unwrap())
}

#[cfg(test)]
mod tests {
    use super::HttpFlvPullRequest;
    use axum::extract::Query;

    #[test]
    fn httpflv_query_aliases_parse_video_only_and_audio_only() {
        let uri: axum::http::Uri = "/live_stream/v1/live/test?video-only=1&audio-only=1"
            .parse()
            .unwrap();
        let Query(params) = Query::<HttpFlvPullRequest>::try_from_uri(&uri).unwrap();
        assert_eq!(params.video_only, Some(true));
        assert_eq!(params.audio_only, Some(true));

        for qs in ["?videoOnly=true", "?video_only=1", "?video-only=false"] {
            let uri: axum::http::Uri = format!("/live_stream/v1/live/test{qs}").parse().unwrap();
            let Query(parsed) = Query::<HttpFlvPullRequest>::try_from_uri(&uri).unwrap();
            assert_eq!(
                parsed.video_only,
                Some(!qs.ends_with("false")),
                "failed for query {qs}"
            );
        }
    }
}
