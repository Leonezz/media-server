use std::{
    cell::RefCell,
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    auth::ClientAuth,
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{
        HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection, HttpEndpoint,
        HttpMethod, HttpRequest, HttpResponseHead, HttpStreamingUpload,
    },
    tap::{NoopTap, WireTap},
    tls::ClientTlsConfig,
};

struct ScriptedBackend;

struct Connection {
    id: usize,
    body: Option<Bytes>,
}

#[derive(Default)]
struct Script {
    responses: VecDeque<(HttpResponseHead, Bytes)>,
    connections: Vec<HttpEndpoint>,
    requests: Vec<(usize, HttpRequest)>,
}

// Each exchange owns its script, including when tests run concurrently.
tokio::task_local! {
    static SCRIPT: RefCell<Script>;
}

impl HttpClientBackend for ScriptedBackend {
    type Connection<T: WireTap> = Connection;
    type Upload<T: WireTap> = ScriptedUpload;

    async fn connect<T: WireTap>(
        endpoint: &HttpEndpoint,
        _tls_cfg: &ClientTlsConfig,
        _connect_timeout: Duration,
        _tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Connection<T>> {
        let id = SCRIPT.with(|script| {
            let mut script = script.borrow_mut();
            script.connections.push(endpoint.clone());
            script.connections.len() - 1
        });
        Ok(Connection { id, body: None })
    }

    async fn start_streaming_upload<T: WireTap>(
        _endpoint: &HttpEndpoint,
        _req_head: HttpRequest,
        _tls_cfg: &ClientTlsConfig,
        _connect_timeout: Duration,
        _tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Upload<T>> {
        Err(ClientUtilsError::HttpProtocol(
            "ScriptedBackend does not script streaming uploads".into(),
        ))
    }
}

struct ScriptedUpload;

impl HttpStreamingUpload for ScriptedUpload {
    async fn write_chunk(&mut self, _chunk: Bytes) -> ClientUtilsResult<Option<HttpResponseHead>> {
        Err(ClientUtilsError::HttpProtocol("unsupported".into()))
    }

    async fn finish(self) -> ClientUtilsResult<(HttpResponseHead, Bytes)> {
        Err(ClientUtilsError::HttpProtocol("unsupported".into()))
    }
}

impl HttpClientConnection for Connection {
    async fn send_request(&mut self, req: HttpRequest) -> ClientUtilsResult<HttpResponseHead> {
        assert!(self.body.is_none(), "previous body was not drained");
        let (head, body) = SCRIPT.with(|script| {
            let mut script = script.borrow_mut();
            script.requests.push((self.id, req));
            script.responses.pop_front().expect("unexpected request")
        });
        self.body = Some(body);
        Ok(head)
    }

    async fn next_body_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
        Ok(self.body.take().filter(|body| !body.is_empty()))
    }
}

fn response(status: u16, headers: &[(&str, &str)]) -> (HttpResponseHead, Bytes) {
    (
        HttpResponseHead {
            version: "HTTP/1.1".into(),
            status,
            reason: String::new(),
            headers: headers.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
        },
        Bytes::new(),
    )
}

async fn execute(
    config: HttpClientConfig,
    req: HttpRequest,
    responses: Vec<(HttpResponseHead, Bytes)>,
) -> ClientUtilsResult<Script> {
    let url = Url::parse(&req.target).unwrap();
    let expected_status = responses.last().unwrap().0.status;
    let script = RefCell::new(Script {
        responses: responses.into(),
        ..Default::default()
    });
    SCRIPT
        .scope(script, async {
            let client = HttpClient::<ScriptedBackend>::new(config, &url)?;
            let (final_url, head, mut conn) = client
                .execute_with_tap(
                    &url,
                    req.method,
                    req.headers,
                    req.body,
                    Arc::new(Mutex::new(NoopTap)),
                )
                .await?;
            assert_eq!(head.status, expected_status);
            assert_eq!(conn.collect_body(1024).await?.as_ref(), b"done");
            let script = SCRIPT.with(RefCell::take);
            assert!(script.responses.is_empty());
            let (id, req) = script.requests.last().unwrap();
            let endpoint = HttpEndpoint::from_url(&final_url).unwrap();
            assert!(script.connections[*id].same_origin(&endpoint));
            assert_eq!(req.target, endpoint.path_and_query);
            Ok(script)
        })
        .await
}

fn final_response(status: u16, headers: &[(&str, &str)]) -> (HttpResponseHead, Bytes) {
    (response(status, headers).0, Bytes::from_static(b"done"))
}

fn credentials() -> HttpClientConfig {
    HttpClientConfig {
        auth: Some(ClientAuth::UsernamePassword {
            username: "alice".into(),
            password: "secret".into(),
        }),
        ..Default::default()
    }
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[tokio::test]
async fn cross_origin_and_downgrade_redirects_are_rejected_before_dialing() {
    use HttpMethod::{Delete, Get, Options, Patch, Post};
    for target in [
        "https://other.example/b",
        "//other.example/b",
        "http://origin.example/b",
        "https://origin.example:8443/b",
        "https://viewer:password@origin.example/b",
    ] {
        for method in [Get, Options, Post, Patch, Delete] {
            // No second response is provided. Contacting the redirected host would fail the test.
            let req = HttpRequest::new(method, "https://origin.example/a")
                .with_header("If-Match", "sensitive")
                .with_body("sdp");
            for config in [
                HttpClientConfig::default(),
                HttpClientConfig {
                    auth: Some(ClientAuth::Bearer {
                        token: "super-secret".into(),
                    }),
                    ..Default::default()
                },
            ] {
                let err = execute(
                    config,
                    req.clone(),
                    vec![response(307, &[("Location", target)])],
                )
                .await;
                assert!(matches!(err, Err(ClientUtilsError::InvalidUrl(_))));
            }
        }
    }
}

#[tokio::test]
async fn redirected_basic_challenge_cannot_rebind_the_origin() {
    let req = HttpRequest::new(HttpMethod::Patch, "https://origin.example/a");
    let err = execute(
        credentials(),
        req,
        vec![
            response(401, &[("WWW-Authenticate", r#"Basic realm="x""#)]),
            response(308, &[("Location", "//other.example/resource")]),
        ],
    )
    .await;
    assert!(matches!(err, Err(ClientUtilsError::InvalidUrl(_))));
}

#[tokio::test]
async fn followup_requests_and_relative_references_share_the_initial_scope() {
    let initial = Url::parse("https://origin.example/path/offer").unwrap();
    let client = HttpClient::<ScriptedBackend>::new(credentials(), &initial).unwrap();
    let effective = Url::parse("https://ORIGIN.example:443/redirected/offer").unwrap();
    let resolved = client.scope().resolve(&effective, "./resource").unwrap();
    assert_eq!(
        resolved.as_str(),
        "https://origin.example/redirected/resource"
    );
    let foreign = Url::parse("https://other.example/resource").unwrap();
    for reference in [
        "",
        "//other.example/resource",
        "http://origin.example/resource",
        "https://origin.example:444/resource",
    ] {
        assert!(client.scope().resolve(&effective, reference).is_err());
    }
    assert!(client.scope().resolve(&foreign, "/resource").is_err());
    // A new exchange must fail even before the scripted backend looks for its task-local state.
    let result = client
        .execute_with_tap(
            &foreign,
            HttpMethod::Delete,
            Vec::new(),
            Bytes::new(),
            Arc::new(Mutex::new(NoopTap)),
        )
        .await;
    assert!(matches!(result, Err(ClientUtilsError::InvalidUrl(_))));
}

#[tokio::test]
async fn reject_ambiguous_credentials_and_redirect_targets() {
    let req = HttpRequest::new(HttpMethod::Get, "https://origin.example/a");
    let manual = req.clone().with_header("Authorization", "Bearer secret");
    for (config, req) in [
        (credentials(), manual.clone()),
        (
            HttpClientConfig::default(),
            manual.with_header("authorization", "Bearer second"),
        ),
        (
            HttpClientConfig::default(),
            req.clone().with_header("Host", "other.example"),
        ),
        (
            HttpClientConfig::default(),
            req.clone()
                .with_header("X-Key", "bad\r\nAuthorization: secret"),
        ),
    ] {
        let err = execute(config, req, vec![final_response(200, &[])]).await;
        assert!(matches!(err, Err(ClientUtilsError::HttpProtocol(_))));
    }
    let err = execute(
        credentials(),
        req,
        vec![response(307, &[("Location", "/a"), ("Location", "/b")])],
    )
    .await;
    assert!(matches!(err, Err(ClientUtilsError::HttpProtocol(_))));
}

#[tokio::test]
async fn test_same_origin_redirect_after_401_reauthenticates() {
    let req = HttpRequest::new(HttpMethod::Get, "http://origin.example/start");
    let script = execute(
        credentials(),
        req.clone(),
        vec![
            response(401, &[("WWW-Authenticate", "Basic realm=\"r\"")]),
            response(307, &[("Location", "/actual")]),
            final_response(200, &[]),
        ],
    )
    .await
    .unwrap();
    let [(0, first), (0, retry), (0, redirected)] = script.requests.as_slice() else {
        panic!("expected connection reuse")
    };
    assert!(!first.has_header("Authorization"));
    assert_eq!(first.target, "/start");
    assert_eq!(retry.target, "/start");
    assert_eq!(redirected.target, "/actual");
    assert!(
        header(retry, "Authorization")
            .unwrap()
            .starts_with("Basic ")
    );
    assert_eq!(
        header(retry, "Authorization"),
        header(redirected, "Authorization")
    );

    let script = execute(
        credentials(),
        req,
        vec![
            response(
                401,
                &[(
                    "WWW-Authenticate",
                    r#"Digest realm="r", nonce="n1", algorithm=SHA-256, qop="auth""#,
                )],
            ),
            response(307, &[("Location", "/actual")]),
            response(
                401,
                &[(
                    "WWW-Authenticate",
                    r#"Digest realm="r", nonce="n2", algorithm=SHA-256, qop="auth""#,
                )],
            ),
            final_response(200, &[]),
        ],
    )
    .await
    .unwrap();
    let [(0, first), (0, retry), (0, redirected), (0, new_retry)] = script.requests.as_slice()
    else {
        panic!("expected connection reuse")
    };
    assert!(!first.has_header("Authorization"));
    assert_eq!(retry.target, "/start");
    assert!(
        header(retry, "Authorization")
            .unwrap()
            .contains("uri=\"/start\"")
    );
    assert_eq!(redirected.target, "/actual");
    assert!(!redirected.has_header("Authorization"));
    assert_eq!(new_retry.target, "/actual");
    assert!(
        header(new_retry, "Authorization")
            .unwrap()
            .contains("uri=\"/actual\"")
    );
}

#[tokio::test]
async fn redirects_rewrite_only_the_expected_methods_and_enforce_limit() {
    use HttpMethod::{Get, Post, Put};
    for (status, method, expected) in [
        (301, Post, Get),
        (302, Post, Get),
        (302, Put, Put),
        (303, Put, Get),
        (307, Post, Post),
        (308, Put, Put),
    ] {
        let req = HttpRequest::new(method, "http://origin.example/start").with_body("data");
        let script = execute(
            HttpClientConfig::default(),
            req,
            vec![
                response(status, &[("Location", "/next")]),
                final_response(200, &[]),
            ],
        )
        .await
        .unwrap();
        let next = &script.requests[1].1;
        assert_eq!(next.method, expected);
        assert_eq!(next.body, if expected == Get { "" } else { "data" });
    }
    let config = HttpClientConfig {
        max_redirects: 0,
        ..Default::default()
    };
    let req = HttpRequest::new(Get, "http://origin.example/start");
    let result = execute(config, req, vec![response(307, &[("Location", "/loop")])]).await;
    assert!(matches!(
        result,
        Err(ClientUtilsError::RedirectLimitExceeded(0))
    ));
}

#[tokio::test]
async fn retry_reconnects_after_close_or_failed_drain() {
    for redirect in [
        response(307, &[("Location", "/next"), ("Connection", "close")]),
        (
            response(307, &[("Location", "/next")]).0,
            Bytes::from(vec![0u8; 65537]),
        ),
    ] {
        let req = HttpRequest::new(HttpMethod::Get, "http://origin.example/start");
        let script = execute(
            HttpClientConfig::default(),
            req,
            vec![redirect, final_response(200, &[])],
        )
        .await
        .unwrap();
        assert_eq!(script.connections.len(), 2);
    }
}
