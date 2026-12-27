//! Authentication is scoped to the same typed intent that the adapter consumes.
use std::{fmt, future::Future, net::SocketAddr, pin::Pin, sync::Arc};

use tokio::time::Instant;
use uuid::Uuid;

use stream_types::{
    MAX_STREAM_SEGMENT_BYTES, PlaybackOptions, PublicAttributes, StreamIdentifier, validate_segment,
};
mod admission;
mod credential;
mod policy;
#[cfg(test)]
mod tests;
pub use admission::{AdmissionService, VerifiedConnection, authorize, authorize_rtsp};
pub use policy::{
    AccessPolicy, Approval, Decision, PolicyInput, PublicPlayback, RequireIdentity, Rules,
};

mod stun;

pub use credential::{AuthCredential, InvalidCredential};
pub use stun::{
    OpenBinding, SharedStunProvider, StunAction, StunAuthError, StunAuthFuture, StunAuthRequest,
    StunCredential, StunCredentialProvider, StunDecision, StunSecret,
};

/// Opaque per-policy identity used to partition management cursors.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccessScope {
    pub partition: u64,
    pub instance_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthProtocol {
    Rtmp,
    Rtsp,
    HttpFlv,
    HttpFmp4,
    Hls,
    Dash,
    CmafIngest,
    Whip,
    Whep,
    WebRtcResource,
    Moq,
    Srt,
    Rist,
    Stun,
    Turn,
    Gb28181,
    Management,
}

/// Preserve the requested MOQT location selection through authorization.
/// Absolute bounds are inclusive (group, object) pairs. A relative start counts
/// back from the group following the publisher's current largest object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoqLocationFilter {
    None,
    NextObject,
    RelativeStart { groups: u64 },
    AbsoluteStart { start: (u64, u64) },
    AbsoluteGroupRange { start: (u64, u64), end_group: u64 },
    AbsoluteRange { start: (u64, u64), end: (u64, u64) },
}

/// A live grant does not by itself authorize historical retrieval. Fill has
/// its own location selection and is evaluated in addition to Subscribe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqOperation {
    PublishNamespace,
    /// Observe authorized YAMS namespaces without starting a source.
    SubscribeNamespace,
    /// Request per-track publication offers. Every child needs its own grant.
    SubscribeTracks,
    Publish {
        track: String,
    },
    Subscribe {
        track: String,
        filter: MoqLocationFilter,
    },
    Fetch {
        track: String,
        filter: MoqLocationFilter,
    },
    Fill {
        track: String,
        filter: MoqLocationFilter,
    },
    TrackStatus {
        track: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoqTarget {
    pub namespace: Vec<String>,
    pub operation: MoqOperation,
}

const MOQ_YAMS_PREFIX: &str = "yams";

/// A non-exact namespace interest. The empty tuple and the YAMS root
/// remain distinct policy targets even though both match every YAMS app.
/// Exact stream interests always use `PlayIntent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoqDiscoveryIntent {
    namespace: Vec<String>,
}

impl MoqDiscoveryIntent {
    pub fn try_new(namespace: Vec<String>) -> Result<Self, AuthError> {
        let valid = match namespace.as_slice() {
            [] => true,
            [root] => root == MOQ_YAMS_PREFIX,
            [root, app] => {
                root == MOQ_YAMS_PREFIX
                    && app.len() <= MAX_STREAM_SEGMENT_BYTES
                    && validate_segment(app).is_ok()
            }
            _ => false,
        };
        if !valid {
            return Err(AuthError::forbidden("invalid MoQ discovery prefix"));
        }
        Ok(Self { namespace })
    }

    pub fn namespace(&self) -> &[String] {
        &self.namespace
    }

    pub fn app(&self) -> Option<&str> {
        self.namespace.get(1).map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct RequestMeta {
    pub received_at: Instant,
    pub request_id: Uuid,
    pub protocol: AuthProtocol,
    pub peer_addr: Option<SocketAddr>,
    pub session_id: Option<String>,
    pub moq: Option<MoqTarget>,
}
impl RequestMeta {
    pub fn new(
        protocol: AuthProtocol,
        peer_addr: Option<SocketAddr>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            received_at: Instant::now(),
            request_id: Uuid::now_v7(),
            protocol,
            peer_addr,
            session_id,
            moq: None,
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
pub struct PlayMulticastIntent {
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
    RestartIce,
    Delete,
    SelectLayer,
    ResetLayer,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceIntent {
    pub session_id: String,
    pub action: ResourceAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementAction {
    ServerInfo,
    MoqEndpoint,
    Overview,
    SystemCpu,
    ListRelays,
    ReadRelay(String),
    /// Admission before reading the bounded creation body.
    CreateRelay,
    /// Second decision for the verified subject and the concrete template.
    InstantiateRelay {
        id: String,
        template: String,
    },
    StartRelay(String),
    StopRelay(String),
    DeleteRelay(String),
    ListStreams,
    ReadStream(StreamIdentifier),
    ListSessions,
    ReadSession(String),
    EventHistory,
    LiveEvents,
    Metrics,
    CpuProfile,
}
#[derive(Debug, Clone)]
pub struct DiscoverIce {
    pub stream: StreamIdentifier,
}

#[derive(Debug, Clone, Copy)]
pub enum Action<'a> {
    Publish(&'a PublishIntent),
    Play(&'a PlayIntent),
    MoqDiscovery(&'a MoqDiscoveryIntent),
    PlayMulticast(&'a PlayMulticastIntent),
    Describe(&'a DescribeIntent),
    Resource(&'a ResourceIntent),
    DiscoverIce(&'a DiscoverIce),
    Management(&'a ManagementAction),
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
intent!(MoqDiscoveryIntent, MoqDiscovery);
intent!(PlayMulticastIntent, PlayMulticast);
intent!(DescribeIntent, Describe);
intent!(ResourceIntent, Resource);
intent!(DiscoverIce, DiscoverIce);
intent!(ManagementAction, Management);

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Subject {
    Anonymous,
    /// Digest of a random per-session proof. Only a matching live WHEP
    /// resource can recognize this subject as its owner.
    WhepResource([u8; 32]),
    Authenticated {
        issuer: Arc<str>,
        id: Arc<str>,
    },
    Internal(Arc<str>),
}
impl fmt::Debug for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Anonymous => "Anonymous",
            Self::WhepResource(_) => "WhepResource(..)",
            Self::Authenticated { .. } => "Authenticated(..)",
            Self::Internal(_) => "Internal(..)",
        })
    }
}
impl Subject {
    pub fn same_owner(&self, other: &Self) -> bool {
        !matches!(self, Self::Anonymous) && self == other
    }
}
#[derive(Clone, Debug)]
pub struct Identity {
    pub subject: Subject,
    pub expires_at: Option<Instant>,
}
impl Identity {
    pub fn authenticated(issuer: impl Into<Arc<str>>, id: impl Into<Arc<str>>) -> Self {
        Self {
            subject: Subject::Authenticated {
                issuer: issuer.into(),
                id: id.into(),
            },
            expires_at: None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Grant {
    pub subject: Subject,
    pub expires_at: Option<Instant>,
    pub attributes: PublicAttributes,
    instance_id: Option<String>,
}
impl Grant {
    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|d| d <= Instant::now())
    }
    pub fn access_scope(&self) -> AccessScope {
        use std::{
            hash::{BuildHasher, RandomState},
            sync::LazyLock,
        };
        static HASH: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        AccessScope {
            partition: HASH.hash_one((&self.subject, &self.instance_id, self.attributes.label())),
            instance_id: self.instance_id.clone(),
        }
    }
    pub async fn expired(&self) {
        match self.expires_at {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending().await,
        }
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
    pub credential: &'a AuthCredential,
    pub rtsp: Option<RtspRequestLine<'a>>,
}
#[derive(Clone)]
pub struct AuthorizedRequest<T> {
    meta: RequestMeta,
    payload: T,
    grant: Grant,
    policy: Arc<dyn AccessPolicy>,
}
impl<T: fmt::Debug> fmt::Debug for AuthorizedRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizedRequest")
            .field("meta", &self.meta)
            .field("payload", &self.payload)
            .field("grant", &self.grant)
            .finish_non_exhaustive()
    }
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

/// Kept separate from policy denials so protocols can distinguish an outage
/// from a credential challenge without interpreting provider text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthUnavailable {
    #[error("authorization provider unavailable")]
    Provider,
    #[error("authorization capacity exhausted")]
    Capacity {
        close: bool,
        #[source]
        source: Arc<tokio::sync::TryAcquireError>,
    },
    #[error("authentication deadline exceeded")]
    Timeout {
        timeout_ms: u64,
        #[source]
        source: Arc<tokio::time::error::Elapsed>,
    },
}

#[derive(Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("authentication required")]
    Unauthorized {
        reason: String,
        challenge: Challenge,
    },
    #[error("forbidden")]
    Forbidden { reason: String },
    #[error("authorization temporarily unavailable")]
    Unavailable {
        #[source]
        source: AuthUnavailable,
        at: yams_diagnostics::SourceLocation,
    },
}
impl fmt::Debug for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl yams_diagnostics::Diagnostic for AuthError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        Some(self.reason())
    }
}

impl AuthError {
    pub fn reason(&self) -> yams_diagnostics::Reason {
        match self {
            Self::Unauthorized { .. } => yams_diagnostics::reason!("auth.unauthorized"),
            Self::Forbidden { .. } => yams_diagnostics::reason!("auth.forbidden"),
            Self::Unavailable { source, at } => {
                let reason = yams_diagnostics::reason!("auth.unavailable").with_origin(*at);
                match source {
                    AuthUnavailable::Provider => reason.field("cause", "provider"),
                    AuthUnavailable::Capacity { close, .. } => {
                        reason.field("cause", "capacity").field("close", *close)
                    }
                    AuthUnavailable::Timeout { timeout_ms, .. } => reason
                        .field("cause", "timeout")
                        .field("timeout_ms", *timeout_ms),
                }
            }
        }
    }

    #[track_caller]
    pub fn unavailable() -> Self {
        Self::outage(AuthUnavailable::Provider)
    }

    #[track_caller]
    fn outage(source: AuthUnavailable) -> Self {
        Self::Unavailable {
            source,
            at: yams_diagnostics::SourceLocation::caller(),
        }
    }

    pub fn unauthorized(reason: impl Into<String>) -> Self {
        Self::Unauthorized {
            reason: reason.into(),
            challenge: Challenge::Bearer,
        }
    }
    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self::Forbidden {
            reason: reason.into(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Challenge {
    Bearer,
    DigestSha256 { realm: String, nonce: String },
}
impl fmt::Display for Challenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer => f.write_str("Bearer"),
            Self::DigestSha256 { realm, nonce } => {
                let quote = |s: &str| s.replace(['"', char::from(92)], "_");
                write!(
                    f,
                    r#"Digest realm="{}", nonce="{}", algorithm=SHA-256, qop="auth""#,
                    quote(realm),
                    quote(nonce)
                )
            }
        }
    }
}

pub type AuthFuture<'a> = Pin<Box<dyn Future<Output = Result<Identity, AuthError>> + Send + 'a>>;
pub trait Authenticator: Send + Sync + fmt::Debug {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a>;
}
