//! Authentication is scoped to the same typed intent that the adapter consumes.
use std::{fmt, future::Future, net::SocketAddr, pin::Pin, sync::Arc, time::SystemTime};
use stream_types::{PlaybackOptions, PublicAttributes, StreamIdentifier};
use uuid::Uuid;
mod credential;
mod stun;

pub use credential::{AuthCredential, InvalidCredential};
pub use stun::{
    StunAction, StunAuthError, StunAuthFuture, StunAuthRequest, StunCredential, StunSecret,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

#[derive(Debug, Clone)]
pub struct RequestMeta {
    pub request_id: Uuid,
    pub protocol: AuthProtocol,
    pub peer_addr: Option<SocketAddr>,
    pub session_id: Option<String>,
}
impl RequestMeta {
    pub fn new(
        protocol: AuthProtocol,
        peer_addr: Option<SocketAddr>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            request_id: Uuid::now_v7(),
            protocol,
            peer_addr,
            session_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishIntent {
    pub stream: StreamIdentifier,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayIntent {
    pub stream: StreamIdentifier,
    pub options: PlaybackOptions,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribeIntent {
    pub stream: StreamIdentifier,
    pub options: PlaybackOptions,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceAction {
    Patch,
    Delete,
    SelectLayer,
    ResetLayer,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceIntent {
    pub session_id: String,
    pub action: ResourceAction,
}

#[derive(Debug, Clone, Copy)]
pub enum Action<'a> {
    Publish(&'a PublishIntent),
    Play(&'a PlayIntent),
    Describe(&'a DescribeIntent),
    Resource(&'a ResourceIntent),
}
mod sealed {
    pub trait Sealed {}
}
pub trait Intent: sealed::Sealed {
    fn action(&self) -> Action<'_>;
}
macro_rules! intent {
    ($t:ty,$action:ident) => {
        impl sealed::Sealed for $t {}
        impl Intent for $t {
            fn action(&self) -> Action<'_> {
                Action::$action(self)
            }
        }
    };
}
intent!(PublishIntent, Publish);
intent!(PlayIntent, Play);
intent!(DescribeIntent, Describe);
intent!(ResourceIntent, Resource);

/// Scope and intent are bound together in AuthorizedRequest.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Grant {
    pub subject: Option<String>,
    pub expires_at: Option<SystemTime>,
    pub attributes: PublicAttributes,
}
impl Grant {
    pub fn is_expired(&self) -> bool {
        self.expires_at
            .is_some_and(|expiry| expiry <= SystemTime::now())
    }
}
impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grant")
            .field("has_subject", &self.subject.is_some())
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Borrowed only while checking the current request. The target may contain
/// sensitive data and is never stored in RequestMeta or AuthorizedRequest.
#[derive(Clone, Copy)]
pub struct RtspRequestLine<'a> {
    pub method: &'static str,
    pub target: &'a str,
}

pub struct AuthRequest<'a> {
    pub meta: &'a RequestMeta,
    pub action: Action<'a>,
    pub credential: &'a AuthCredential,
    pub rtsp: Option<RtspRequestLine<'a>>,
}

#[derive(Debug, Clone)]
pub struct AuthorizedRequest<T> {
    meta: RequestMeta,
    payload: T,
    grant: Grant,
}
impl<T> AuthorizedRequest<T> {
    pub fn meta(&self) -> &RequestMeta {
        &self.meta
    }
    pub fn payload(&self) -> &T {
        &self.payload
    }
    pub fn grant(&self) -> &Grant {
        &self.grant
    }
    pub fn into_parts(self) -> (RequestMeta, T, Grant) {
        (self.meta, self.payload, self.grant)
    }
}

#[derive(Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("authentication required")]
    Unauthorized {
        reason: String,
        challenge: Option<String>,
    },
    #[error("forbidden")]
    Forbidden { reason: String },
}
impl fmt::Debug for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl AuthError {
    pub fn unauthorized(reason: impl Into<String>) -> Self {
        Self::Unauthorized {
            reason: reason.into(),
            challenge: Some("Bearer".into()),
        }
    }
    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self::Forbidden {
            reason: reason.into(),
        }
    }
}

pub type AuthFuture<'a> = Pin<Box<dyn Future<Output = Result<Grant, AuthError>> + Send + 'a>>;
pub type SharedAuthMiddleware = Arc<dyn AuthMiddleware>;
pub trait AuthMiddleware: Send + Sync + fmt::Debug {
    fn authenticate<'a>(&'a self, _request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async { Err(AuthError::forbidden("no media policy")) })
    }
    fn authenticate_stun<'a>(&'a self, _request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async { Err(StunAuthError::Forbidden) })
    }
}

pub async fn authorize<T: Intent>(
    auth: &SharedAuthMiddleware,
    meta: RequestMeta,
    payload: T,
    credential: &AuthCredential,
) -> Result<AuthorizedRequest<T>, AuthError> {
    authorize_request(auth, meta, payload, credential, None).await
}

pub async fn authorize_rtsp<T: Intent>(
    auth: &SharedAuthMiddleware,
    meta: RequestMeta,
    payload: T,
    credential: &AuthCredential,
    line: RtspRequestLine<'_>,
) -> Result<AuthorizedRequest<T>, AuthError> {
    authorize_request(auth, meta, payload, credential, Some(line)).await
}

async fn authorize_request<T: Intent>(
    auth: &SharedAuthMiddleware,
    meta: RequestMeta,
    payload: T,
    credential: &AuthCredential,
    rtsp: Option<RtspRequestLine<'_>>,
) -> Result<AuthorizedRequest<T>, AuthError> {
    if rtsp.is_some() != (meta.protocol == AuthProtocol::Rtsp) {
        return Err(AuthError::forbidden(
            "missing or unexpected RTSP request line",
        ));
    }
    let action = payload.action();
    let allowed = match action {
        Action::Publish(_) => matches!(
            meta.protocol,
            AuthProtocol::Whip | AuthProtocol::Rtsp | AuthProtocol::Rtmp | AuthProtocol::Moq
        ),
        Action::Play(_) => matches!(
            meta.protocol,
            AuthProtocol::Whep
                | AuthProtocol::HttpFlv
                | AuthProtocol::Rtsp
                | AuthProtocol::Rtmp
                | AuthProtocol::Moq
        ),
        Action::Describe(_) => meta.protocol == AuthProtocol::Rtsp,
        Action::Resource(_) => meta.protocol == AuthProtocol::WebRtcResource,
    };
    if !allowed {
        return Err(AuthError::forbidden("action outside protocol scope"));
    }
    let request = AuthRequest {
        meta: &meta,
        action,
        credential,
        rtsp,
    };
    let grant = auth.authenticate(&request).await?;
    if grant.is_expired() {
        return Err(AuthError::forbidden("expired grant"));
    }
    Ok(AuthorizedRequest {
        meta,
        payload,
        grant,
    })
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAuthMiddleware;
impl AuthMiddleware for NoopAuthMiddleware {
    fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async { Ok(Grant::default()) })
    }
    fn authenticate_stun<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async { Ok(None) })
    }
}
pub fn noop_auth_middleware() -> SharedAuthMiddleware {
    Arc::new(NoopAuthMiddleware)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug)]
    struct Policy;
    impl AuthMiddleware for Policy {
        fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async move {
                let Action::Play(play) = req.action else {
                    return Err(AuthError::forbidden("action"));
                };
                if play.stream.stream_name() != "allowed" {
                    return Err(AuthError::forbidden("target"));
                }
                if !matches!(req.credential,AuthCredential::Bearer(t) if t=="NEVER_LOG") {
                    return Err(AuthError::unauthorized("challenge"));
                }
                Ok(Grant {
                    attributes: PublicAttributes::new("premium".into()).unwrap(),
                    ..Default::default()
                })
            })
        }
    }
    #[tokio::test]
    async fn granted_intent_preserves_scope_and_never_keeps_credentials() {
        let auth: SharedAuthMiddleware = Arc::new(Policy);
        let meta = RequestMeta::new(AuthProtocol::Whep, None, None);
        let intent = |name: &str| PlayIntent {
            stream: StreamIdentifier::new("live".into(), name.into()).unwrap(),
            options: Default::default(),
        };
        let cred = AuthCredential::from_authorization_header("Bearer NEVER_LOG").unwrap();
        assert!(!format!("{cred:?}").contains("NEVER_LOG"));
        let granted = authorize(&auth, meta.clone(), intent("allowed"), &cred)
            .await
            .unwrap();
        assert_eq!(granted.grant().attributes.label(), Some("premium"));
        assert!(!format!("{granted:?}").contains("NEVER_LOG"));
        assert!(matches!(
            authorize(&auth, meta.clone(), intent("other"), &cred).await,
            Err(AuthError::Forbidden { .. })
        ));
        assert!(matches!(
            authorize(&auth, meta, intent("allowed"), &AuthCredential::None).await,
            Err(AuthError::Unauthorized { .. })
        ));
    }
    #[tokio::test]
    async fn invalid_scope_and_expired_grants_cannot_enter_the_service() {
        #[derive(Debug)]
        struct Expired;
        impl AuthMiddleware for Expired {
            fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
                Box::pin(async {
                    Ok(Grant {
                        expires_at: Some(SystemTime::UNIX_EPOCH),
                        ..Default::default()
                    })
                })
            }
        }
        let expired: SharedAuthMiddleware = Arc::new(Expired);
        let play = PlayIntent {
            stream: StreamIdentifier::new("live".into(), "test".into()).unwrap(),
            options: Default::default(),
        };
        for (policy, protocol) in [
            (noop_auth_middleware(), AuthProtocol::Whip),
            (noop_auth_middleware(), AuthProtocol::Stun),
            (expired, AuthProtocol::Whep),
        ] {
            let meta = RequestMeta::new(protocol, None, None);
            assert!(matches!(
                authorize(&policy, meta, play.clone(), &AuthCredential::None).await,
                Err(AuthError::Forbidden { .. })
            ));
        }
    }
}
