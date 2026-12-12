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
        HttpMethod, HttpRequest, HttpResponseHead,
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
            let client = HttpClient::<ScriptedBackend>::new(config);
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
async fn test_cross_origin_and_https_downgrade_redirect_strips_auth_headers() {
    for target in [
        "http://other.example/b",
        "http://origin.example/b",
        "https://origin.example:8443/b",
    ] {
        let config = HttpClientConfig {
            auth: Some(ClientAuth::Bearer {
                token: "super-secret".into(),
            }),
            ..Default::default()
        };
        let req = HttpRequest::new(HttpMethod::Get, "https://origin.example/a")
            .with_header("Cookie", "sid=secret")
            .with_header("Proxy-Authorization", "Basic secret")
            .with_header("X-Trace", "keep-me");
        let script = execute(
            config,
            req,
            vec![
                response(307, &[("Location", target)]),
                final_response(401, &[("WWW-Authenticate", "Basic realm=\"x\"")]),
            ],
        )
        .await
        .unwrap();
        let [(0, first), (1, second)] = script.requests.as_slice() else {
            panic!("expected two connections")
        };
        assert_eq!(script.connections[0].host, "origin.example");
        assert!(script.connections[0].is_tls);
        assert_eq!(
            script.connections[1],
            HttpEndpoint::from_url(&Url::parse(target).unwrap()).unwrap()
        );
        assert_eq!(first.target, "/a");
        assert_eq!(second.target, "/b");
        assert_eq!(header(first, "Authorization"), Some("Bearer super-secret"));
        assert!(first.has_header("Cookie"));
        for name in ["Authorization", "Cookie", "Proxy-Authorization"] {
            assert!(!second.has_header(name));
        }
        assert_eq!(header(second, "X-Trace"), Some("keep-me"));
    }
}

#[tokio::test]
async fn explicit_authorization_and_reactive_credentials_stay_on_initial_origin() {
    let req = HttpRequest::new(HttpMethod::Get, "https://origin.example/a")
        .with_header("authorization", "Bearer extra-tok");
    let script = execute(
        credentials(),
        req,
        vec![
            response(
                307,
                &[
                    ("Location", "http://origin.example/b"),
                    ("Connection", "close"),
                ],
            ),
            final_response(401, &[("WWW-Authenticate", "Basic realm=\"x\"")]),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        header(&script.requests[0].1, "Authorization"),
        Some("Bearer extra-tok")
    );
    assert!(!script.requests[1].1.has_header("Authorization"));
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
