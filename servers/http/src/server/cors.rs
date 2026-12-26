//! Browser admission belongs outside route capacity, authentication and delivery.
//! In particular, a WebRTC preflight must never become an ICE discovery request.
use axum::{
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use utils::net::BrowserOrigins;

use super::delivery::Protocol;

#[derive(Clone, Copy)]
enum Endpoint {
    Management,
    RelayCollection,
    RelayItem,
    RelayOperation,
    Playback,
    Ingest,
    Signaling,
    Resource,
}

impl Endpoint {
    fn for_route(path: &str) -> Self {
        match Protocol::from_route(path) {
            Some(Protocol::CmafIngest) => Self::Ingest,
            Some(_) => Self::Playback,
            None if path.starts_with("/webrtc/v1/resource/") => Self::Resource,
            None if path.starts_with("/webrtc/") => Self::Signaling,
            None if path == "/rest/v1/relays" => Self::RelayCollection,
            None if path == "/rest/v1/relays/{id}" => Self::RelayItem,
            None if matches!(
                path,
                "/rest/v1/relays/{id}/start" | "/rest/v1/relays/{id}/stop"
            ) =>
            {
                Self::RelayOperation
            }
            None => Self::Management,
        }
    }

    fn methods(self) -> &'static str {
        match self {
            Self::Management | Self::Playback => "GET, OPTIONS",
            Self::RelayCollection => "GET, POST, OPTIONS",
            Self::RelayItem => "GET, DELETE, OPTIONS",
            Self::RelayOperation => "POST, OPTIONS",
            Self::Ingest => "POST, PUT, OPTIONS",
            Self::Signaling => "POST, OPTIONS",
            Self::Resource => "GET, PATCH, DELETE, OPTIONS",
        }
    }

    fn headers(self) -> (&'static str, &'static str) {
        match self {
            Self::RelayCollection | Self::RelayItem | Self::RelayOperation => (
                "Content-Type, Authorization, If-Match",
                "ETag, WWW-Authenticate",
            ),
            Self::Management => (
                "Content-Type, Authorization, Last-Event-ID",
                "WWW-Authenticate",
            ),
            Self::Playback => (
                "Authorization, Content-Type, Range, If-None-Match, If-Modified-Since",
                "Content-Range, Accept-Ranges, ETag, WWW-Authenticate, X-Yams-Session-Id",
            ),
            Self::Ingest => (
                "Content-Type, Authorization",
                "WWW-Authenticate, X-Yams-Session-Id",
            ),
            Self::Signaling | Self::Resource => (
                "Content-Type, Authorization, If-Match",
                "Location, ETag, Link, WWW-Authenticate, WHEP-Resource-Token, X-Yams-Session-Id",
            ),
        }
    }

    fn validate_preflight(self, headers: &HeaderMap) -> bool {
        let mut methods = headers
            .get_all(header::ACCESS_CONTROL_REQUEST_METHOD)
            .iter();
        let Some(method) = methods.next() else {
            return false;
        };
        let (allowed, _) = self.headers();
        methods.next().is_none()
            && headers.contains_key(header::ORIGIN)
            && self.methods().split(", ").any(|m| method == m)
            && headers
                .get_all(header::ACCESS_CONTROL_REQUEST_HEADERS)
                .iter()
                .all(|v| {
                    v.to_str().is_ok_and(|names| {
                        names.split(',').all(|name| {
                            allowed
                                .split(", ")
                                .any(|h| h.eq_ignore_ascii_case(name.trim()))
                        })
                    })
                })
    }
}

pub(super) async fn handle(
    State(policy): State<BrowserOrigins>,
    req: Request,
    next: Next,
) -> Response {
    let Some(route) = req.extensions().get::<MatchedPath>() else {
        return next.run(req).await;
    };
    let endpoint = Endpoint::for_route(route.as_str());
    let origins = req.headers().get_all(header::ORIGIN);
    if !policy.allows_request(origins.iter().map(HeaderValue::as_bytes)) {
        // A simple request can reach a handler without any preflight.
        return (StatusCode::FORBIDDEN, [(header::VARY, "Origin")]).into_response();
    }
    let allow = match policy {
        BrowserOrigins::Any => Some(HeaderValue::from_static("*")),
        BrowserOrigins::Only(_) => req.headers().get(header::ORIGIN).cloned(),
    };
    let options = req.method() == Method::OPTIONS;
    let preflight = options
        && (req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
            || req
                .headers()
                .contains_key(header::ACCESS_CONTROL_REQUEST_HEADERS));
    let mut response = if preflight && !endpoint.validate_preflight(req.headers()) {
        StatusCode::FORBIDDEN.into_response()
    } else if preflight || (options && !matches!(endpoint, Endpoint::Signaling)) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    let headers = response.headers_mut();
    if matches!(policy, BrowserOrigins::Only(_)) {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    if options {
        headers.append(
            header::VARY,
            HeaderValue::from_static(
                "Access-Control-Request-Method, Access-Control-Request-Headers",
            ),
        );
    }
    if let Some(value) = allow {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    let (allowed, exposed) = endpoint.headers();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(endpoint.methods()),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(allowed),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(exposed),
    );
    response
}
