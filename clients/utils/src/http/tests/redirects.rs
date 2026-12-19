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
        endpoint: &HttpEndpoint,
        req_head: HttpRequest,
        _tls_cfg: &ClientTlsConfig,
        _connect_timeout: Duration,
        _tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Upload<T>> {
        let early = SCRIPT.with(|script| {
            let mut script = script.borrow_mut();
            script.connections.push(endpoint.clone());
            let id = script.connections.len() - 1;
            script.requests.push((id, req_head));
            script.responses.pop_front()
        });
        Ok(ScriptedUpload {
            early: early.and_then(|(head, _)| (head.status != 100).then_some(head)),
        })
    }
}

struct ScriptedUpload {
    early: Option<HttpResponseHead>,
}

impl HttpStreamingUpload for ScriptedUpload {
    fn write_progress(&self) -> crate::http::UploadProgress {
        Default::default()
    }

    fn early_response(&self) -> Option<&HttpResponseHead> {
        self.early.as_ref()
    }

    async fn poll_continue_or_response(
        &mut self,
        _wait_timeout: Duration,
    ) -> ClientUtilsResult<Option<HttpResponseHead>> {
        Ok(self.early.clone())
    }

    async fn write_chunk(&mut self, _chunk: Bytes) -> ClientUtilsResult<Option<HttpResponseHead>> {
        Ok(self.early.clone())
    }

    async fn finish(self) -> ClientUtilsResult<(HttpResponseHead, Bytes)> {
        match self.early {
            Some(head) => Ok((head, Bytes::new())),
            None => Ok(response(200, &[])),
        }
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
async fn unusable_challenges_keep_the_source_without_retrying_or_echoing_credentials() {
    use crate::errors::AuthChallengeError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let url = Url::parse("https://host/live?sig=PRIVATE_URL").unwrap();
    for (header, cause, code) in [
        (
            r#"Digest realm="PRIVATE_REALM""#,
            AuthChallengeError::MissingNonce,
            "auth.digest_missing_nonce",
        ),
        (
            r#"Digest nonce="PRIVATE_NONCE""#,
            AuthChallengeError::MissingRealm,
            "auth.digest_missing_realm",
        ),
        (
            "Digest algorithm=PRIVATE_ALGORITHM",
            AuthChallengeError::UnsupportedAlgorithm,
            "auth.digest_algorithm",
        ),
    ] {
        for method in [HttpMethod::Get, HttpMethod::Post] {
            let script = RefCell::new(Script {
                responses: VecDeque::from([response(401, &[("WWW-Authenticate", header)])]),
                ..Default::default()
            });
            SCRIPT
                .scope(script, async {
                    let client = HttpClient::<ScriptedBackend>::new(credentials(), &url).unwrap();
                    let tap = Arc::new(Mutex::new(NoopTap));
                    let result = if method == HttpMethod::Get {
                        client
                            .execute_with_tap(&url, method, Vec::new(), Bytes::new(), tap)
                            .await
                            .map(|_| ())
                    } else {
                        client
                            .start_streaming_upload_with_tap(&url, method, Vec::new(), tap)
                            .await
                            .map(|_| ())
                    };
                    let error = result.unwrap_err();
                    assert!(matches!(error, ClientUtilsError::AuthChallenge(_)));
                    assert_eq!(find_source::<AuthChallengeError>(&error), Some(&cause));
                    let report = DiagnosticReport::capture(&error);
                    assert_eq!(report.code(), code);
                    assert_eq!(error.reason().code(), code);
                    let output = format!("{error} {error:?} {report}");
                    for expected in ["http.challenge", "status=401", "policy.rs", method.as_str()] {
                        assert!(output.contains(expected), "{output}");
                    }
                    for private in ["alice", "secret", "PRIVATE_"] {
                        assert!(!output.contains(private));
                    }
                    let script = SCRIPT.with(RefCell::take);
                    assert_eq!(script.connections.len(), 1);
                    assert_eq!(script.requests.len(), 1);
                    assert!(!script.requests[0].1.has_header("Authorization"));
                })
                .await;
        }
    }
}

#[tokio::test]
async fn unanswerable_or_already_answered_http_challenges_still_return_the_response() {
    let request = HttpRequest::new(HttpMethod::Get, "https://host/live");
    let malformed = final_response(401, &[("WWW-Authenticate", "Digest")]);
    for (config, replies) in [
        (HttpClientConfig::default(), vec![malformed.clone()]),
        (credentials(), vec![final_response(401, &[])]),
        (
            credentials(),
            vec![final_response(401, &[("WWW-Authenticate", "Other")])],
        ),
        (
            credentials(),
            vec![response(401, &[("WWW-Authenticate", "Basic")]), malformed],
        ),
    ] {
        let expected = replies.len();
        let script = execute(config, request.clone(), replies).await.unwrap();
        assert_eq!(script.requests.len(), expected);
    }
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

#[tokio::test]
async fn streaming_upload_follows_307_308_and_digest_and_rejects_cross_origin() {
    let url = Url::parse("https://origin.example/cmaf/start").unwrap();
    let script = RefCell::new(Script {
        responses: VecDeque::from([
            response(308, &[("Location", "/cmaf/v1/live/s")]),
            response(
                401,
                &[(
                    "WWW-Authenticate",
                    r#"Digest realm="r", nonce="n1", algorithm=SHA-256, qop="auth""#,
                )],
            ),
            response(100, &[]),
        ]),
        ..Default::default()
    });
    SCRIPT
        .scope(script, async {
            let client = HttpClient::<ScriptedBackend>::new(credentials(), &url).unwrap();
            let (final_url, upload) = client
                .start_streaming_upload_with_tap(
                    &url,
                    HttpMethod::Post,
                    Vec::new(),
                    Arc::new(Mutex::new(NoopTap)),
                )
                .await
                .unwrap();
            assert_eq!(final_url.as_str(), "https://origin.example/cmaf/v1/live/s");
            assert!(upload.early_response().is_none());
            let script = SCRIPT.with(RefCell::take);
            assert_eq!(script.requests.len(), 3);
            assert_eq!(script.requests[0].1.target, "/cmaf/start");
            assert_eq!(
                header(&script.requests[0].1, "Expect"),
                Some("100-continue")
            );
            assert_eq!(script.requests[1].1.target, "/cmaf/v1/live/s");
            assert!(
                header(&script.requests[2].1, "Authorization")
                    .unwrap()
                    .contains("uri=\"/cmaf/v1/live/s\"")
            );
        })
        .await;

    // Cross-origin 307 redirect during upload negotiation must be rejected before dialing.
    let bad_script = RefCell::new(Script {
        responses: VecDeque::from([response(307, &[("Location", "https://evil.example/cmaf")])]),
        ..Default::default()
    });
    SCRIPT
        .scope(bad_script, async {
            let client = HttpClient::<ScriptedBackend>::new(credentials(), &url).unwrap();
            let err = client
                .start_streaming_upload_with_tap(
                    &url,
                    HttpMethod::Post,
                    Vec::new(),
                    Arc::new(Mutex::new(NoopTap)),
                )
                .await;
            assert!(matches!(err, Err(ClientUtilsError::InvalidUrl(_))));
        })
        .await;
}
