//! Protocol-agnostic authentication middleware shared across all media server protocols
//! (RTMP, RTSP, HTTP-FLV, WebRTC WHIP/WHEP, STUN, TURN, and resource management endpoints).

use std::{collections::HashMap, fmt::Debug, future::Future, net::SocketAddr, pin::Pin, sync::Arc};

/// Protocol originating an authentication check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthProtocol {
    Rtmp,
    Rtsp,
    HttpFlv,
    Whip,
    Whep,
    WebRtcResource,
    Moq,
    Stun,
    Turn,
    HttpRest,
    Other(String),
}

/// Action requested by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAction {
    Publish,
    Play,
    Describe,
    Manage,
    Inspect,
    Bind,
    Allocate,
}

/// Credential extracted from protocol headers, query parameters, or handshake metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AuthCredential {
    #[default]
    None,
    /// `Authorization: Bearer <token>` (RFC 6750 / RFC 9725 §4.5).
    Bearer(String),
    /// `Authorization: Basic <base64>` or explicit username/password pair.
    Basic {
        username: String,
        password: Option<String>,
    },
    /// Any other `Authorization` header value (e.g. Digest).
    RawAuthorization(String),
    /// Token passed via query parameter (e.g. `?token=...` in RTMP / HTTP-FLV / RTSP).
    QueryToken(String),
    /// STUN/TURN request attributes (`USERNAME`, `REALM`, `NONCE`) per RFC 8489 §10.
    Stun {
        username: Option<String>,
        realm: Option<String>,
        nonce: Option<String>,
    },
}

impl AuthCredential {
    /// Parse an HTTP/RTSP `Authorization` header value.
    pub fn from_authorization_header(value: &str) -> Self {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Self::None;
        }
        if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) {
            let token = rest.trim();
            if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                return Self::Bearer(token.to_string());
            }
        }
        Self::RawAuthorization(trimmed.to_string())
    }

    /// Extract a token credential from common query parameters (`token` or `auth`).
    pub fn from_query_params(params: &HashMap<String, String>) -> Self {
        if let Some(tok) = params
            .get("token")
            .or_else(|| params.get("auth"))
            .filter(|v| !v.is_empty())
        {
            return Self::QueryToken(tok.clone());
        }
        Self::None
    }

    /// Prefer `Authorization` header if present, otherwise fall back to query parameters.
    pub fn from_header_or_query(
        auth_header: Option<&str>,
        params: &HashMap<String, String>,
    ) -> Self {
        if let Some(header_val) = auth_header {
            let cred = Self::from_authorization_header(header_val);
            if cred != Self::None {
                return cred;
            }
        }
        Self::from_query_params(params)
    }
}

/// Protocol-agnostic authentication request context.
#[derive(Debug, Clone)]
pub struct AuthRequest {
    pub protocol: AuthProtocol,
    pub action: AuthAction,
    pub app: Option<String>,
    pub stream_name: Option<String>,
    pub resource_id: Option<String>,
    pub peer_addr: Option<SocketAddr>,
    pub credential: AuthCredential,
    pub query_params: HashMap<String, String>,
    pub headers: HashMap<String, String>,
}

impl AuthRequest {
    pub fn new(protocol: AuthProtocol, action: AuthAction) -> Self {
        Self {
            protocol,
            action,
            app: None,
            stream_name: None,
            resource_id: None,
            peer_addr: None,
            credential: AuthCredential::None,
            query_params: HashMap::new(),
            headers: HashMap::new(),
        }
    }

    pub fn with_stream(mut self, app: impl Into<String>, stream_name: impl Into<String>) -> Self {
        self.app = Some(app.into());
        self.stream_name = Some(stream_name.into());
        self
    }

    pub fn with_resource_id(mut self, resource_id: impl Into<String>) -> Self {
        self.resource_id = Some(resource_id.into());
        self
    }

    pub fn with_peer_addr(mut self, peer_addr: Option<SocketAddr>) -> Self {
        self.peer_addr = peer_addr;
        self
    }

    pub fn with_credential(mut self, credential: AuthCredential) -> Self {
        self.credential = credential;
        self
    }

    pub fn with_query_params(mut self, query_params: HashMap<String, String>) -> Self {
        self.query_params = query_params;
        self
    }
}

/// Outcome returned by an [`AuthMiddleware`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    /// Request is authorized to proceed.
    Allow,
    /// Client failed authentication or did not supply credentials (maps to HTTP/RTSP 401).
    Unauthorized {
        reason: String,
        /// Optional `WWW-Authenticate` challenge value (e.g. `"Bearer"`).
        challenge: Option<String>,
    },
    /// Client credentials were recognized, but access to the resource/action is denied (maps to HTTP/RTSP 403).
    Forbidden { reason: String },
}

impl AuthDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }

    pub fn unauthorized(reason: impl Into<String>) -> Self {
        Self::Unauthorized {
            reason: reason.into(),
            challenge: Some("Bearer".to_string()),
        }
    }

    /// Construct an RFC 8489 §10.2 STUN/TURN `401 Unauthorized` challenge carrying `REALM` and `NONCE`.
    pub fn stun_challenge(
        reason: impl Into<String>,
        realm: impl Into<String>,
        nonce: impl Into<String>,
    ) -> Self {
        Self::Unauthorized {
            reason: reason.into(),
            challenge: Some(format!("{}:{}", realm.into(), nonce.into())),
        }
    }

    /// Extract `(realm, nonce)` if `challenge` was formatted as `"<realm>:<nonce>"`.
    pub fn stun_realm_nonce(&self) -> Option<(&str, &str)> {
        match self {
            Self::Unauthorized {
                challenge: Some(ch),
                ..
            } => ch
                .split_once(':')
                .filter(|(r, n)| !r.is_empty() && !n.is_empty()),
            _ => None,
        }
    }

    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self::Forbidden {
            reason: reason.into(),
        }
    }
}

/// RFC 8489 §10 cryptographic credential material returned by [`AuthMiddleware::authenticate_stun`]
/// when STUN/TURN `MESSAGE-INTEGRITY` verification and response signing are required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StunSecret {
    /// RFC 8489 §10.1 short-term credential (`password` bytes).
    ShortTerm { password: Vec<u8> },
    /// RFC 8489 §10.2 long-term credential (`integrity_key = MD5(username:realm:password)`).
    LongTerm {
        realm: String,
        nonce: String,
        integrity_key: Vec<u8>,
    },
}

impl StunSecret {
    pub fn short_term(password: impl Into<Vec<u8>>) -> Self {
        Self::ShortTerm {
            password: password.into(),
        }
    }

    pub fn long_term_from_password(
        username: &str,
        realm: impl Into<String>,
        nonce: impl Into<String>,
        password: &str,
    ) -> Self {
        let realm = realm.into();
        let nonce = nonce.into();
        let input = format!("{}:{}:{}", username, realm, password);
        let integrity_key = utils::crypto::hash::md5_hash(input.as_bytes()).to_vec();
        Self::LongTerm {
            realm,
            nonce,
            integrity_key,
        }
    }
}

pub type AuthFuture<'a> = Pin<Box<dyn Future<Output = AuthDecision> + Send + 'a>>;
pub type StunAuthFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<StunSecret>, AuthDecision>> + Send + 'a>>;
pub type SharedAuthMiddleware = Arc<dyn AuthMiddleware>;

/// Generic authentication middleware trait applicable across all server protocols.
pub trait AuthMiddleware: Send + Sync + Debug {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> AuthFuture<'a>;

    /// Authenticate an incoming STUN or TURN request and optionally return the
    /// [`StunSecret`] needed to verify `MESSAGE-INTEGRITY` and sign responses.
    ///
    /// - `Ok(None)`: Request is authorized without `MESSAGE-INTEGRITY` (open STUN/TURN).
    /// - `Ok(Some(secret))`: Request must pass RFC 8489 §10.1 / §10.2 `MESSAGE-INTEGRITY`
    ///   verification using `secret`, and responses will be signed with that key.
    /// - `Err(decision)`: Reject immediately (`Unauthorized` -> STUN 401 with optional
    ///   `"realm:nonce"` challenge, `Forbidden` -> STUN/TURN 403).
    ///
    /// By default, delegates to [`Self::authenticate`] so existing middlewares (such as
    /// [`NoopAuthMiddleware`] or IP/ACL middlewares) work across STUN/TURN automatically.
    fn authenticate_stun<'a>(&'a self, request: &'a AuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async move {
            match self.authenticate(request).await {
                AuthDecision::Allow => Ok(None),
                denied => Err(denied),
            }
        })
    }
}

/// Default no-op authentication middleware that allows all requests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAuthMiddleware;

impl AuthMiddleware for NoopAuthMiddleware {
    fn authenticate<'a>(&'a self, _request: &'a AuthRequest) -> AuthFuture<'a> {
        Box::pin(async { AuthDecision::Allow })
    }
}

/// Construct a shared default [`NoopAuthMiddleware`].
pub fn noop_auth_middleware() -> SharedAuthMiddleware {
    Arc::new(NoopAuthMiddleware)
}

/// Static Bearer/query-token authentication middleware validating incoming credentials against a
/// configured set of non-empty tokens.
#[derive(Debug, Clone)]
pub struct BearerTokenAuthMiddleware {
    tokens: Vec<String>,
}

impl BearerTokenAuthMiddleware {
    pub fn new(tokens: impl IntoIterator<Item = String>) -> Self {
        let tokens = tokens
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        Self { tokens }
    }

    pub fn shared(tokens: impl IntoIterator<Item = String>) -> SharedAuthMiddleware {
        Arc::new(Self::new(tokens))
    }

    fn matches(&self, token: &str) -> bool {
        self.tokens.iter().any(|expected| expected == token)
    }
}

impl AuthMiddleware for BearerTokenAuthMiddleware {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> AuthFuture<'a> {
        let allowed = match &request.credential {
            AuthCredential::Bearer(tok) | AuthCredential::QueryToken(tok) => self.matches(tok),
            _ => false,
        };
        Box::pin(async move {
            if allowed {
                AuthDecision::Allow
            } else {
                AuthDecision::unauthorized("missing or invalid bearer token")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_bearer_credential() {
        assert_eq!(
            AuthCredential::from_authorization_header("Bearer my-secret-token"),
            AuthCredential::Bearer("my-secret-token".to_string())
        );
        assert_eq!(
            AuthCredential::from_authorization_header("bearer   tok123  "),
            AuthCredential::Bearer("tok123".to_string())
        );
        assert_eq!(
            AuthCredential::from_authorization_header("Basic dXNlcjpwYXNz"),
            AuthCredential::RawAuthorization("Basic dXNlcjpwYXNz".to_string())
        );
        assert_eq!(
            AuthCredential::from_authorization_header("   "),
            AuthCredential::None
        );
    }

    #[tokio::test]
    async fn test_noop_auth_middleware_allows() {
        let auth = noop_auth_middleware();
        let req =
            AuthRequest::new(AuthProtocol::Whip, AuthAction::Publish).with_stream("live", "test");
        assert_eq!(auth.authenticate(&req).await, AuthDecision::Allow);
    }

    #[tokio::test]
    async fn test_bearer_token_auth_middleware() {
        let auth = BearerTokenAuthMiddleware::shared(["secret-1".to_owned()]);
        let unauth = AuthRequest::new(AuthProtocol::HttpRest, AuthAction::Inspect);
        assert!(matches!(
            auth.authenticate(&unauth).await,
            AuthDecision::Unauthorized { .. }
        ));

        let wrong = AuthRequest::new(AuthProtocol::HttpRest, AuthAction::Inspect)
            .with_credential(AuthCredential::Bearer("wrong".to_owned()));
        assert!(matches!(
            auth.authenticate(&wrong).await,
            AuthDecision::Unauthorized { .. }
        ));

        let ok_bearer = AuthRequest::new(AuthProtocol::HttpRest, AuthAction::Inspect)
            .with_credential(AuthCredential::Bearer("secret-1".to_owned()));
        assert_eq!(auth.authenticate(&ok_bearer).await, AuthDecision::Allow);

        let ok_query = AuthRequest::new(AuthProtocol::HttpRest, AuthAction::Inspect)
            .with_credential(AuthCredential::QueryToken("secret-1".to_owned()));
        assert_eq!(auth.authenticate(&ok_query).await, AuthDecision::Allow);
    }
}
